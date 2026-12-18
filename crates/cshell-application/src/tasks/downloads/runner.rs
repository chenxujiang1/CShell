use super::*;
use std::time::Duration;

#[derive(Clone, Debug)]
pub struct BatchDownloadRunner {
    repository: Arc<dyn DownloadRepository>,
    executor: Arc<dyn DownloadExecutor>,
    budget: TaskResourceBudget,
    clock: Arc<dyn TaskClock>,
}
enum Fault {
    Transfer(DownloadReason),
    Storage(TaskRepositoryError),
}
impl From<DownloadReason> for Fault {
    fn from(value: DownloadReason) -> Self {
        Self::Transfer(value)
    }
}
impl From<TaskRepositoryError> for Fault {
    fn from(value: TaskRepositoryError) -> Self {
        Self::Storage(value)
    }
}
impl BatchDownloadRunner {
    pub fn new(
        repository: Arc<dyn DownloadRepository>,
        executor: Arc<dyn DownloadExecutor>,
        budget: TaskResourceBudget,
        clock: Arc<dyn TaskClock>,
    ) -> Self {
        Self {
            repository,
            executor,
            budget,
            clock,
        }
    }
    async fn load(
        &self,
        id: TaskRunId,
    ) -> Result<(BatchDownloadSnapshot, Vec<DownloadTarget>), TaskRepositoryError> {
        self.repository
            .load_download(id)
            .await?
            .ok_or(TaskRepositoryError::Missing)
    }
    async fn checkpoint(
        &self,
        snapshot: &BatchDownloadSnapshot,
        row: &mut DownloadTarget,
        change: impl FnOnce(&mut DownloadTarget),
    ) -> Result<(), TaskRepositoryError> {
        let mut next = row.clone();
        change(&mut next);
        next.revision = row
            .revision
            .checked_add(1)
            .ok_or(TaskRepositoryError::Corrupt)?;
        next.updated_at_ms = self
            .clock
            .now_ms()
            .map_err(|_| TaskRepositoryError::Unavailable)?;
        row.validate_next(&next, snapshot)
            .map_err(|_| TaskRepositoryError::Corrupt)?;
        self.repository.commit_download_target(row, &next).await?;
        *row = next;
        Ok(())
    }
    pub async fn recover(&self, id: TaskRunId) -> Result<(), TaskRepositoryError> {
        let _owner = self
            .budget
            .claim_run(id)
            .map_err(|_| TaskRepositoryError::Conflict)?;
        let (snapshot, mut rows) = self.load(id).await?;
        for row in &mut rows {
            if row.phase.active() {
                self.checkpoint(&snapshot, row, |next| {
                    next.phase = DownloadPhase::Unknown;
                    next.reason = Some(DownloadReason::Restarted);
                })
                .await?;
            }
        }
        Ok(())
    }
    pub async fn cancel_pending(&self, id: TaskRunId) -> Result<(), TaskRepositoryError> {
        let _owner = self
            .budget
            .claim_run(id)
            .map_err(|_| TaskRepositoryError::Conflict)?;
        let (snapshot, mut rows) = self.load(id).await?;
        for row in &mut rows {
            if row.phase == DownloadPhase::Pending {
                self.checkpoint(&snapshot, row, |next| {
                    next.phase = DownloadPhase::Cancelled;
                    next.reason = Some(DownloadReason::Cancelled);
                })
                .await?;
            }
        }
        Ok(())
    }
    pub async fn run(
        &self,
        id: TaskRunId,
        confirmed: bool,
        cancel: TaskCancellation,
    ) -> Result<(), TaskRepositoryError> {
        if !confirmed {
            return Err(TaskRepositoryError::Conflict);
        }
        let _owner = self
            .budget
            .claim_run(id)
            .map_err(|_| TaskRepositoryError::Conflict)?;
        let (snapshot, rows) = self.load(id).await?;
        let snapshot = Arc::new(snapshot);
        let queued_at = tokio::time::Instant::now();
        let mut pending = rows
            .into_iter()
            .filter(|row| row.phase == DownloadPhase::Pending);
        let mut jobs = tokio::task::JoinSet::new();
        loop {
            while jobs.len() < usize::from(snapshot.definition.concurrency) {
                let Some(row) = pending.next() else {
                    break;
                };
                let runner = self.clone();
                let snapshot = snapshot.clone();
                let cancel = cancel.clone();
                jobs.spawn(async move {
                    runner
                        .target(&snapshot, row, false, cancel, queued_at)
                        .await
                });
            }
            let Some(result) = jobs.join_next().await else {
                break;
            };
            let error = match result {
                Ok(Ok(())) => None,
                Ok(Err(error)) => Some(error),
                Err(_) => Some(TaskRepositoryError::Unavailable),
            };
            if let Some(error) = error {
                cancel.cancel(TaskStopReason::TransportLost);
                while jobs.join_next().await.is_some() {}
                return Err(error);
            }
        }
        Ok(())
    }
    pub async fn resume(
        &self,
        id: TaskRunId,
        host: HostId,
        revision: u64,
        confirmed: bool,
        cancel: TaskCancellation,
    ) -> Result<(), TaskRepositoryError> {
        if !confirmed {
            return Err(TaskRepositoryError::Conflict);
        }
        let _owner = self
            .budget
            .claim_run(id)
            .map_err(|_| TaskRepositoryError::Conflict)?;
        let (snapshot, rows) = self.load(id).await?;
        let row = rows
            .into_iter()
            .find(|row| row.host_id == host)
            .ok_or(TaskRepositoryError::Missing)?;
        if row.revision != revision || !row.can_resume() {
            return Err(TaskRepositoryError::Conflict);
        }
        self.target(&snapshot, row, true, cancel, tokio::time::Instant::now())
            .await
    }
    async fn target(
        &self,
        snapshot: &BatchDownloadSnapshot,
        mut row: DownloadTarget,
        resume: bool,
        cancel: TaskCancellation,
        queued_at: tokio::time::Instant,
    ) -> Result<(), TaskRepositoryError> {
        let lease = loop {
            let reason = if cancel.reason().is_some() {
                Some(DownloadReason::Cancelled)
            } else if queued_at.elapsed()
                >= Duration::from_millis(snapshot.definition.queue_timeout_ms)
            {
                Some(DownloadReason::Timeout)
            } else {
                None
            };
            if let Some(reason) = reason {
                return self.fail(snapshot, &mut row, reason).await;
            }
            if let Some(lease) = self
                .budget
                .try_acquire_frozen(
                    snapshot.id,
                    &snapshot.targets,
                    snapshot.definition.concurrency,
                    row.host_id,
                )
                .map_err(|_| TaskRepositoryError::Corrupt)?
            {
                break lease;
            }
            tokio::select! { _ = self.budget.changed() => {}, _ = tokio::time::sleep(Duration::from_millis(50)) => {}, _ = cancel.cancelled() => {} }
        };
        let connected = tokio::select! { biased;
            _ = cancel.cancelled() => Err(DownloadReason::Cancelled),
            result = tokio::time::timeout(Duration::from_millis(snapshot.definition.connect_timeout_ms), self.executor.connect(snapshot, row.host_id, cancel.clone())) => result.unwrap_or(Err(DownloadReason::Timeout)),
        };
        let mut remote = match connected {
            Ok(remote) => remote,
            Err(reason) => return self.fail(snapshot, &mut row, reason).await,
        };
        let mut local = match self.executor.local(snapshot, row.host_id).await {
            Ok(local) => local,
            Err(reason) => {
                let _closed = tokio::time::timeout(Duration::from_secs(3), remote.close()).await;
                return self.fail(snapshot, &mut row, reason).await;
            }
        };
        let outcome = tokio::select! { biased;
            _ = cancel.cancelled() => Err(Fault::Transfer(DownloadReason::Cancelled)),
            result = tokio::time::timeout(Duration::from_millis(snapshot.definition.transfer_timeout_ms), self.transfer(snapshot, &mut row, resume, remote.as_mut(), local.as_mut())) => result.unwrap_or(Err(Fault::Transfer(DownloadReason::Timeout))),
        };
        let _closed = tokio::time::timeout(Duration::from_secs(3), async {
            local.close().await;
            remote.close().await;
        })
        .await;
        drop(local);
        drop(remote);
        drop(lease);
        match outcome {
            Ok(()) => Ok(()),
            Err(Fault::Storage(error)) => Err(error),
            Err(Fault::Transfer(reason)) => self.fail(snapshot, &mut row, reason).await,
        }
    }
    async fn fail(
        &self,
        snapshot: &BatchDownloadSnapshot,
        row: &mut DownloadTarget,
        reason: DownloadReason,
    ) -> Result<(), TaskRepositoryError> {
        let mut retried = false;
        loop {
            if row.phase == DownloadPhase::Succeeded {
                return Ok(());
            }
            let result = self
                .checkpoint(snapshot, row, |next| {
                    next.reason = Some(reason);
                    next.phase = if next.committed {
                        next.intent = DownloadIntent::Cleanup;
                        DownloadPhase::CleanupRequired
                    } else if next.phase == DownloadPhase::Unknown
                        || next.phase.active()
                            && matches!(
                                reason,
                                DownloadReason::Cancelled
                                    | DownloadReason::Timeout
                                    | DownloadReason::Transport
                                    | DownloadReason::LocalIo
                            )
                    {
                        DownloadPhase::Unknown
                    } else if next.phase == DownloadPhase::Pending
                        && reason == DownloadReason::Cancelled
                    {
                        DownloadPhase::Cancelled
                    } else {
                        DownloadPhase::Failed
                    };
                })
                .await;
            match result {
                Ok(()) => return Ok(()),
                Err(TaskRepositoryError::Conflict) if !retried => {
                    // Cancellation or timeout may have dropped `transfer()` after
                    // an in-flight `checkpoint()` committed the next revision.
                    let (_, rows) = self.load(snapshot.id).await?;
                    let latest = rows
                        .into_iter()
                        .find(|candidate| candidate.host_id == row.host_id)
                        .ok_or(TaskRepositoryError::Missing)?;
                    if latest.revision <= row.revision {
                        return Err(TaskRepositoryError::Conflict);
                    }
                    *row = latest;
                    retried = true;
                }
                Err(error) => return Err(error),
            }
        }
    }
    async fn transfer(
        &self,
        snapshot: &BatchDownloadSnapshot,
        row: &mut DownloadTarget,
        resume: bool,
        remote: &mut dyn DownloadRemote,
        local: &mut dyn DownloadLocal,
    ) -> Result<(), Fault> {
        if !resume {
            self.checkpoint(snapshot, row, |next| {
                next.phase = DownloadPhase::Inspecting;
                next.intent = DownloadIntent::Inspect;
            })
            .await?;
        }
        let content = remote
            .inspect(
                &snapshot.definition.remote_source,
                snapshot.definition.maximum_bytes,
            )
            .await?;
        let mut hash = Sha256::new();
        let mut offset = 0;
        if resume {
            if row.content != Some(content) {
                return Err(DownloadReason::SourceChanged.into());
            }
            let size = local.reopen().await?;
            if size < row.bytes || size > content.size {
                return Err(DownloadReason::Checksum.into());
            }
            while offset < size {
                let limit = UPLOAD_CHUNK_BYTES.min((size - offset) as usize);
                let bytes = remote.read(offset, limit).await?;
                if bytes.is_empty()
                    || bytes.len() > limit
                    || local.read(offset, bytes.len()).await? != bytes
                {
                    return Err(DownloadReason::Checksum.into());
                }
                hash.update(&bytes);
                offset += bytes.len() as u64;
            }
            local.flush().await?;
            self.checkpoint(snapshot, row, |next| {
                next.phase = DownloadPhase::Writing;
                next.intent = DownloadIntent::Write;
                next.bytes = offset;
                next.reason = None;
            })
            .await?;
        } else {
            let planned = local
                .plan_publication(snapshot.definition.publication_policy, content)
                .await?;
            self.checkpoint(snapshot, row, |next| {
                next.phase = DownloadPhase::Creating;
                next.intent = DownloadIntent::Create;
                next.content = Some(content);
                next.publication = planned;
            })
            .await?;
            local.create().await?;
            self.checkpoint(snapshot, row, |next| {
                next.phase = DownloadPhase::Writing;
                next.intent = DownloadIntent::Write;
                next.temporary_owned = true;
            })
            .await?;
        }
        while offset < content.size {
            let limit = UPLOAD_CHUNK_BYTES.min((content.size - offset) as usize);
            let bytes = remote.read(offset, limit).await?;
            if bytes.is_empty() || bytes.len() > limit {
                return Err(DownloadReason::SourceChanged.into());
            }
            local.write(offset, &bytes).await?;
            hash.update(&bytes);
            offset += bytes.len() as u64;
            if offset.saturating_sub(row.bytes) >= 1024 * 1024 {
                local.flush().await?;
                self.checkpoint(snapshot, row, |next| {
                    next.bytes = offset;
                })
                .await?;
            }
        }
        if !remote.read(offset, 1).await?.is_empty()
            || <[u8; 32]>::from(hash.finalize()) != content.sha256
        {
            return Err(DownloadReason::SourceChanged.into());
        }
        local.flush().await?;
        self.checkpoint(snapshot, row, |next| {
            next.phase = DownloadPhase::Verifying;
            next.intent = DownloadIntent::Verify;
            next.bytes = offset;
        })
        .await?;
        if local.verify(snapshot.definition.maximum_bytes).await? != content {
            return Err(DownloadReason::Checksum.into());
        }
        if remote.recheck().await? != content {
            return Err(DownloadReason::SourceChanged.into());
        }
        self.checkpoint(snapshot, row, |next| {
            next.phase = DownloadPhase::PublishIntent;
            next.intent = DownloadIntent::Publish;
            next.verified = true;
        })
        .await?;
        let publication = local
            .publish_planned(
                snapshot.definition.publication_policy,
                row.publication,
                content,
            )
            .await?;
        self.checkpoint(snapshot, row, |next| {
            next.phase = DownloadPhase::Committed;
            next.committed = true;
            next.publication = publication;
        })
        .await?;
        self.checkpoint(snapshot, row, |next| {
            next.phase = DownloadPhase::CleanupRequired;
            next.intent = DownloadIntent::Cleanup;
        })
        .await?;
        local.cleanup().await?;
        self.checkpoint(snapshot, row, |next| {
            next.phase = DownloadPhase::Succeeded;
            next.temporary_cleaned = true;
            next.reason = None;
        })
        .await?;
        Ok(())
    }
    /// Inspect only local artifacts, bound to the stored row under a run owner.
    pub async fn probe(
        &self,
        id: TaskRunId,
        host: HostId,
        revision: u64,
        cancel: TaskCancellation,
    ) -> Result<DownloadProbe, TaskRepositoryError> {
        let _owner = self
            .budget
            .claim_run(id)
            .map_err(|_| TaskRepositoryError::Conflict)?;
        let (snapshot, rows) = self.load(id).await?;
        let row = rows
            .iter()
            .find(|row| row.host_id == host)
            .ok_or(TaskRepositoryError::Missing)?;
        if row.revision != revision {
            return Err(TaskRepositoryError::Conflict);
        }
        let mut local = self
            .executor
            .local(&snapshot, host)
            .await
            .map_err(|_| TaskRepositoryError::Unavailable)?;
        let result = tokio::select! { biased;
            _ = cancel.cancelled() => Err(TaskRepositoryError::Unavailable),
            result = tokio::time::timeout(Duration::from_millis(snapshot.definition.transfer_timeout_ms), local.probe(snapshot.definition.maximum_bytes)) => result.map_err(|_| TaskRepositoryError::Unavailable).and_then(|value| value.map_err(|_| TaskRepositoryError::Unavailable)),
        };
        let _closed = tokio::time::timeout(Duration::from_secs(3), local.close()).await;
        result
    }
    pub async fn resolve(
        &self,
        id: TaskRunId,
        host: HostId,
        revision: u64,
        confirmed: bool,
        adopt: bool,
        cancel: TaskCancellation,
    ) -> Result<(), TaskRepositoryError> {
        if !confirmed {
            return Err(TaskRepositoryError::Conflict);
        }
        let _owner = self
            .budget
            .claim_run(id)
            .map_err(|_| TaskRepositoryError::Conflict)?;
        let (snapshot, rows) = self.load(id).await?;
        let mut row = rows
            .into_iter()
            .find(|row| row.host_id == host)
            .ok_or(TaskRepositoryError::Missing)?;
        if row.revision != revision
            || if adopt {
                !row.can_adopt()
            } else {
                !row.can_cleanup()
            }
        {
            return Err(TaskRepositoryError::Conflict);
        }
        let mut local = self
            .executor
            .local(&snapshot, host)
            .await
            .map_err(|_| TaskRepositoryError::Unavailable)?;
        let result = tokio::select! { biased;
            _ = cancel.cancelled() => Err(TaskRepositoryError::Unavailable),
            result = tokio::time::timeout(Duration::from_millis(snapshot.definition.transfer_timeout_ms), self.resolve_local(&snapshot, &mut row, adopt, local.as_mut())) => result.unwrap_or(Err(TaskRepositoryError::Unavailable)),
        };
        let _closed = tokio::time::timeout(Duration::from_secs(3), local.close()).await;
        result
    }
    async fn resolve_local(
        &self,
        snapshot: &BatchDownloadSnapshot,
        row: &mut DownloadTarget,
        adopt: bool,
        local: &mut dyn DownloadLocal,
    ) -> Result<(), TaskRepositoryError> {
        if adopt {
            let probe = local
                .probe(snapshot.definition.maximum_bytes)
                .await
                .map_err(|_| TaskRepositoryError::Unavailable)?;
            if probe.destination != row.content {
                return Err(TaskRepositoryError::Conflict);
            }
            let publication = local
                .recover_publication(
                    snapshot.definition.publication_policy,
                    row.publication,
                    row.content.ok_or(TaskRepositoryError::Corrupt)?,
                )
                .await
                .map_err(|_| TaskRepositoryError::Conflict)?;
            self.checkpoint(snapshot, row, |next| {
                next.phase = DownloadPhase::Committed;
                next.committed = true;
                next.adopted = true;
                next.publication = publication;
                next.reason = None;
            })
            .await?;
        }
        if row.phase != DownloadPhase::CleanupRequired {
            self.checkpoint(snapshot, row, |next| {
                if !next.committed {
                    next.cleanup_origin = Some(match next.phase {
                        DownloadPhase::Failed => CleanupPriorPhase::Failed,
                        DownloadPhase::Cancelled => CleanupPriorPhase::Cancelled,
                        _ => CleanupPriorPhase::Unknown,
                    });
                    next.cleanup_cancelled = None;
                }
                next.cleanup_error = None;
                next.phase = DownloadPhase::CleanupRequired;
                next.intent = DownloadIntent::Cleanup;
            })
            .await?;
        }
        if local.cleanup().await.is_err() {
            let needs_reason = row.committed && row.reason != Some(DownloadReason::Cleanup);
            if row.cleanup_error != Some(DownloadReason::Cleanup) || needs_reason {
                self.checkpoint(snapshot, row, |next| {
                    next.cleanup_error = Some(DownloadReason::Cleanup);
                    if next.committed {
                        next.reason = Some(DownloadReason::Cleanup);
                    }
                })
                .await?;
            }
            return Err(TaskRepositoryError::Unavailable);
        }
        self.checkpoint(snapshot, row, |next| {
            next.phase = next.cleaned_phase();
            next.cleanup_origin = None;
            next.cleanup_cancelled = None;
            next.cleanup_error = None;
            next.temporary_cleaned = true;
            if next.committed {
                next.reason = None;
            }
        })
        .await
    }
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::field_reassign_with_default
)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[derive(Debug)]
    struct Repository {
        snapshot: BatchDownloadSnapshot,
        rows: Mutex<Vec<DownloadTarget>>,
    }
    #[async_trait]
    impl DownloadRepository for Repository {
        async fn create_download(
            &self,
            _: &BatchDownloadSnapshot,
        ) -> Result<(), TaskRepositoryError> {
            Err(TaskRepositoryError::Conflict)
        }
        async fn load_download(
            &self,
            id: TaskRunId,
        ) -> Result<Option<(BatchDownloadSnapshot, Vec<DownloadTarget>)>, TaskRepositoryError>
        {
            Ok((id == self.snapshot.id)
                .then(|| (self.snapshot.clone(), self.rows.lock().unwrap().clone())))
        }
        async fn commit_download_target(
            &self,
            expected: &DownloadTarget,
            next: &DownloadTarget,
        ) -> Result<(), TaskRepositoryError> {
            expected
                .validate_next(next, &self.snapshot)
                .map_err(|_| TaskRepositoryError::Corrupt)?;
            let mut rows = self.rows.lock().unwrap();
            let row = rows
                .iter_mut()
                .find(|row| row.host_id == expected.host_id)
                .ok_or(TaskRepositoryError::Missing)?;
            if row != expected {
                return Err(TaskRepositoryError::Conflict);
            }
            *row = next.clone();
            Ok(())
        }
        async fn list_downloads(
            &self,
            _: Option<TaskRunId>,
            _: usize,
        ) -> Result<Vec<DownloadRunSummary>, TaskRepositoryError> {
            Ok(Vec::new())
        }
    }

    #[derive(Debug)]
    struct NoopExecutor;
    #[async_trait]
    impl DownloadExecutor for NoopExecutor {
        async fn connect(
            &self,
            _: &BatchDownloadSnapshot,
            _: HostId,
            _: TaskCancellation,
        ) -> Result<Box<dyn DownloadRemote>, DownloadReason> {
            Err(DownloadReason::Connection)
        }
        async fn local(
            &self,
            _: &BatchDownloadSnapshot,
            _: HostId,
        ) -> Result<Box<dyn DownloadLocal>, DownloadReason> {
            Err(DownloadReason::LocalIo)
        }
    }

    #[derive(Debug)]
    struct CleanupLocal {
        destination: DownloadContent,
        fail_cleanup: bool,
    }
    #[async_trait]
    impl DownloadLocal for CleanupLocal {
        async fn create(&mut self) -> Result<(), DownloadReason> {
            Err(DownloadReason::LocalIo)
        }
        async fn reopen(&mut self) -> Result<u64, DownloadReason> {
            Err(DownloadReason::LocalIo)
        }
        async fn read(&mut self, _: u64, _: usize) -> Result<Vec<u8>, DownloadReason> {
            Err(DownloadReason::LocalIo)
        }
        async fn write(&mut self, _: u64, _: &[u8]) -> Result<(), DownloadReason> {
            Err(DownloadReason::LocalIo)
        }
        async fn flush(&mut self) -> Result<(), DownloadReason> {
            Ok(())
        }
        async fn verify(&mut self, _: u64) -> Result<DownloadContent, DownloadReason> {
            Err(DownloadReason::Checksum)
        }
        async fn publish(&mut self) -> Result<(), DownloadReason> {
            Err(DownloadReason::LocalIo)
        }
        async fn cleanup(&mut self) -> Result<(), DownloadReason> {
            if self.fail_cleanup {
                Err(DownloadReason::Cleanup)
            } else {
                Ok(())
            }
        }
        async fn probe(&mut self, _: u64) -> Result<DownloadProbe, DownloadReason> {
            Ok(DownloadProbe {
                temporary: None,
                destination: Some(self.destination),
            })
        }
        async fn close(&mut self) {}
    }

    fn fixture() -> (Arc<Repository>, BatchDownloadRunner) {
        let targets = crate::tasks::tests::fixture(1).unwrap().targets().clone();
        let clock = Arc::new(SystemTaskClock::new().unwrap());
        let snapshot = BatchDownloadSnapshot::new(
            BatchDownloadDefinition {
                publication_policy: None,
                name: "download cleanup".into(),
                remote_source: "/srv/download".into(),
                local_directory: std::env::temp_dir()
                    .join("cshell-download-dest")
                    .to_str()
                    .unwrap()
                    .into(),
                local_name: "download.bin".into(),
                maximum_bytes: 1024,
                concurrency: 1,
                queue_timeout_ms: 5_000,
                connect_timeout_ms: 5_000,
                transfer_timeout_ms: 5_000,
            },
            targets,
            clock.now_ms().unwrap(),
        )
        .unwrap();
        let rows = snapshot
            .targets
            .targets()
            .iter()
            .map(|host| DownloadTarget::initial(&snapshot, host.id))
            .collect();
        let repository = Arc::new(Repository {
            snapshot,
            rows: Mutex::new(rows),
        });
        let runner = BatchDownloadRunner::new(
            repository.clone(),
            Arc::new(NoopExecutor),
            TaskResourceBudget::new(TaskResourceLimits::default()).unwrap(),
            clock,
        );
        (repository, runner)
    }

    #[tokio::test]
    async fn download_checksum_failure_reason_survives_first_and_retried_cleanup() {
        let content = DownloadContent {
            size: 16,
            sha256: Sha256::digest(b"0123456789abcdef").into(),
        };
        for fail_first in [false, true] {
            let (repository, runner) = fixture();
            let snapshot = &repository.snapshot;
            let mut row = {
                let mut rows = repository.rows.lock().unwrap();
                let row = &mut rows[0];
                row.content = Some(content);
                row.bytes = 16;
                row.temporary_owned = true;
                row.phase = DownloadPhase::Failed;
                row.intent = DownloadIntent::Verify;
                row.reason = Some(DownloadReason::Checksum);
                row.clone()
            };
            let mut local = CleanupLocal {
                destination: content,
                fail_cleanup: fail_first,
            };
            if fail_first {
                assert_eq!(
                    runner
                        .resolve_local(snapshot, &mut row, false, &mut local)
                        .await,
                    Err(TaskRepositoryError::Unavailable)
                );
                assert_eq!(row.phase, DownloadPhase::CleanupRequired);
                assert_eq!(row.reason, Some(DownloadReason::Checksum));
                assert_eq!(row.cleanup_error, Some(DownloadReason::Cleanup));
                assert_eq!(row.cleanup_origin, Some(CleanupPriorPhase::Failed));
                assert_eq!(row.cleanup_cancelled, None);
                let saved = crate::tasks::encode_download_target(&row, snapshot).unwrap();
                row = crate::tasks::decode_download_target(&saved, snapshot).unwrap();
                assert_eq!(row.cleanup_error, Some(DownloadReason::Cleanup));
                assert_eq!(row.cleanup_origin, Some(CleanupPriorPhase::Failed));
                local.fail_cleanup = false;
            }
            runner
                .resolve_local(snapshot, &mut row, false, &mut local)
                .await
                .unwrap();
            assert_eq!(row.phase, DownloadPhase::Failed);
            assert!(row.temporary_cleaned);
            assert_eq!(row.reason, Some(DownloadReason::Checksum));
            assert_eq!(row.cleanup_origin, None);
            assert_eq!(row.cleanup_cancelled, None);
            assert_eq!(row.cleanup_error, None);
        }
    }

    #[tokio::test]
    async fn download_adoption_clears_reason_only_when_committed_and_cleaned() {
        let content = DownloadContent {
            size: 16,
            sha256: Sha256::digest(b"0123456789abcdef").into(),
        };
        let (repository, runner) = fixture();
        let snapshot = &repository.snapshot;
        let mut row = {
            let mut rows = repository.rows.lock().unwrap();
            let row = &mut rows[0];
            row.content = Some(content);
            row.bytes = 16;
            row.temporary_owned = true;
            row.verified = true;
            row.phase = DownloadPhase::Unknown;
            row.intent = DownloadIntent::Publish;
            row.reason = Some(DownloadReason::Restarted);
            row.clone()
        };
        let mut local = CleanupLocal {
            destination: content,
            fail_cleanup: true,
        };
        assert_eq!(
            runner
                .resolve_local(snapshot, &mut row, true, &mut local)
                .await,
            Err(TaskRepositoryError::Unavailable)
        );
        assert_eq!(row.phase, DownloadPhase::CleanupRequired);
        assert!(row.committed && row.adopted);
        assert_eq!(row.cleanup_error, Some(DownloadReason::Cleanup));
        assert_eq!(row.reason, Some(DownloadReason::Cleanup));

        local.fail_cleanup = false;
        runner
            .resolve_local(snapshot, &mut row, false, &mut local)
            .await
            .unwrap();
        assert_eq!(row.phase, DownloadPhase::Succeeded);
        assert!(row.temporary_cleaned);
        assert_eq!(row.reason, None);
        assert_eq!(row.cleanup_error, None);
    }

    #[tokio::test]
    async fn legacy_download_cleanup_preserves_evidence_and_keeps_ambiguous_records_unknown() {
        let content = DownloadContent {
            size: 16,
            sha256: Sha256::digest(b"0123456789abcdef").into(),
        };
        let cases = [
            // Legacy cancellation marker preserves Cancelled.
            (
                false,
                Some(true),
                Some(DownloadReason::Cancelled),
                DownloadPhase::Cancelled,
            ),
            // Ambiguous legacy `Some(false)` or `None` cannot distinguish Failed from Unknown.
            (
                false,
                Some(false),
                Some(DownloadReason::Checksum),
                DownloadPhase::Unknown,
            ),
            (
                false,
                Some(false),
                Some(DownloadReason::SourceChanged),
                DownloadPhase::Unknown,
            ),
            (
                false,
                None,
                Some(DownloadReason::Checksum),
                DownloadPhase::Unknown,
            ),
            (
                true,
                None,
                Some(DownloadReason::Checksum),
                DownloadPhase::Unknown,
            ),
            (
                false,
                None,
                Some(DownloadReason::SourceChanged),
                DownloadPhase::Unknown,
            ),
            (
                false,
                None,
                Some(DownloadReason::Transport),
                DownloadPhase::Unknown,
            ),
            (
                false,
                None,
                Some(DownloadReason::Timeout),
                DownloadPhase::Unknown,
            ),
            (
                false,
                None,
                Some(DownloadReason::Cancelled),
                DownloadPhase::Unknown,
            ),
            (
                false,
                None,
                Some(DownloadReason::LocalIo),
                DownloadPhase::Unknown,
            ),
            (
                false,
                None,
                Some(DownloadReason::Cleanup),
                DownloadPhase::Unknown,
            ),
            (
                false,
                None,
                Some(DownloadReason::Restarted),
                DownloadPhase::Unknown,
            ),
            (false, None, None, DownloadPhase::Unknown),
        ];
        for (verified, legacy_cancelled, reason, expected_phase) in cases {
            let (repository, runner) = fixture();
            let snapshot = &repository.snapshot;
            let mut row = {
                let mut rows = repository.rows.lock().unwrap();
                let row = &mut rows[0];
                row.content = Some(content);
                row.bytes = 16;
                row.temporary_owned = true;
                row.verified = verified;
                row.phase = DownloadPhase::CleanupRequired;
                row.intent = DownloadIntent::Cleanup;
                row.cleanup_origin = None;
                row.cleanup_cancelled = legacy_cancelled;
                row.reason = reason;
                row.clone()
            };
            let mut local = CleanupLocal {
                destination: content,
                fail_cleanup: false,
            };
            runner
                .resolve_local(snapshot, &mut row, false, &mut local)
                .await
                .unwrap();
            assert_eq!(
                row.phase, expected_phase,
                "verified={verified}, legacy_cancelled={legacy_cancelled:?}, reason={reason:?}"
            );
            assert!(row.temporary_cleaned);
            assert_eq!(row.cleanup_origin, None);
            assert_eq!(row.cleanup_cancelled, None);
            assert_eq!(row.reason, reason);
            assert!(!row.can_resume());
            assert!(!row.can_cleanup());
            assert!(!row.can_adopt());

            if expected_phase == DownloadPhase::Unknown {
                let mut to_writing = row.clone();
                to_writing.revision += 1;
                to_writing.phase = DownloadPhase::Writing;
                to_writing.intent = DownloadIntent::Write;
                assert_eq!(
                    row.validate_next(&to_writing, snapshot),
                    Err(if verified {
                        TaskError::Invalid
                    } else {
                        TaskError::Transition
                    })
                );
                let mut to_cleanup = row.clone();
                to_cleanup.revision += 1;
                to_cleanup.phase = DownloadPhase::CleanupRequired;
                assert_eq!(
                    row.validate_next(&to_cleanup, snapshot),
                    Err(TaskError::Transition)
                );
            }
        }
    }

    #[derive(Debug)]
    struct ChangedRemote(DownloadContent);
    #[async_trait]
    impl DownloadRemote for ChangedRemote {
        async fn inspect(&mut self, _: &str, _: u64) -> Result<DownloadContent, DownloadReason> {
            Ok(self.0)
        }
        async fn recheck(&mut self) -> Result<DownloadContent, DownloadReason> {
            Ok(self.0)
        }
        async fn read(&mut self, _: u64, _: usize) -> Result<Vec<u8>, DownloadReason> {
            Err(DownloadReason::Transport)
        }
        async fn close(&mut self) {}
    }

    #[derive(Debug)]
    struct SourceChangedExecutor {
        remote_content: DownloadContent,
        fail_cleanup: std::sync::atomic::AtomicBool,
    }
    #[async_trait]
    impl DownloadExecutor for SourceChangedExecutor {
        async fn connect(
            &self,
            _: &BatchDownloadSnapshot,
            _: HostId,
            _: TaskCancellation,
        ) -> Result<Box<dyn DownloadRemote>, DownloadReason> {
            Ok(Box::new(ChangedRemote(self.remote_content)))
        }
        async fn local(
            &self,
            _: &BatchDownloadSnapshot,
            _: HostId,
        ) -> Result<Box<dyn DownloadLocal>, DownloadReason> {
            Ok(Box::new(CleanupLocal {
                destination: self.remote_content,
                fail_cleanup: self.fail_cleanup.load(std::sync::atomic::Ordering::Acquire),
            }))
        }
    }

    #[tokio::test]
    async fn unknown_download_after_resume_source_changed_stays_unknown_through_cleanup_and_blocks_mixed_retry()
     {
        let original = DownloadContent {
            size: 16,
            sha256: Sha256::digest(b"0123456789abcdef").into(),
        };
        let mutated = DownloadContent {
            size: 16,
            sha256: Sha256::digest(b"fedcba9876543210").into(),
        };
        for mode in [
            "direct",
            "interrupted_new",
            "interrupted_legacy_none",
            "interrupted_legacy_false",
        ] {
            let targets = crate::tasks::tests::fixture(1).unwrap().targets().clone();
            let host = targets.targets()[0].id;
            let clock = Arc::new(SystemTaskClock::new().unwrap());
            let snapshot = BatchDownloadSnapshot::new(
                BatchDownloadDefinition {
                    publication_policy: None,
                    name: "download-source-changed".into(),
                    remote_source: "/srv/download".into(),
                    local_directory: std::env::temp_dir()
                        .join("cshell-download-changed")
                        .to_string_lossy()
                        .into_owned(),
                    local_name: "download.bin".into(),
                    maximum_bytes: 1024,
                    concurrency: 1,
                    queue_timeout_ms: 5_000,
                    connect_timeout_ms: 5_000,
                    transfer_timeout_ms: 5_000,
                },
                targets.clone(),
                clock.now_ms().unwrap(),
            )
            .unwrap();
            let mut initial = DownloadTarget::initial(&snapshot, host);
            initial.revision = 2;
            initial.phase = DownloadPhase::Unknown;
            initial.intent = DownloadIntent::Write;
            initial.content = Some(original);
            initial.bytes = 4;
            initial.temporary_owned = true;
            initial.reason = Some(DownloadReason::Transport);
            let repository = Arc::new(Repository {
                snapshot: snapshot.clone(),
                rows: Mutex::new(vec![initial.clone()]),
            });
            let executor = Arc::new(SourceChangedExecutor {
                remote_content: mutated,
                fail_cleanup: std::sync::atomic::AtomicBool::new(mode != "direct"),
            });
            let runner = BatchDownloadRunner::new(
                repository.clone(),
                executor.clone(),
                TaskResourceBudget::new(TaskResourceLimits::default()).unwrap(),
                clock,
            );

            // Real resume detects remote SourceChanged before re-entering Writing; phase stays Unknown.
            runner
                .resume(
                    snapshot.id,
                    host,
                    initial.revision,
                    true,
                    TaskCancellation::detached(),
                )
                .await
                .unwrap();
            let after_resume = repository.rows.lock().unwrap()[0].clone();
            assert_eq!(after_resume.phase, DownloadPhase::Unknown, "mode={mode}");
            assert_eq!(
                after_resume.reason,
                Some(DownloadReason::SourceChanged),
                "mode={mode}"
            );

            if mode == "direct" {
                runner
                    .resolve(
                        snapshot.id,
                        host,
                        after_resume.revision,
                        true,
                        false,
                        TaskCancellation::detached(),
                    )
                    .await
                    .unwrap();
            } else {
                assert_eq!(
                    runner
                        .resolve(
                            snapshot.id,
                            host,
                            after_resume.revision,
                            true,
                            false,
                            TaskCancellation::detached(),
                        )
                        .await,
                    Err(TaskRepositoryError::Unavailable)
                );
                let mut interrupted = repository.rows.lock().unwrap()[0].clone();
                assert_eq!(interrupted.phase, DownloadPhase::CleanupRequired);
                assert_eq!(interrupted.cleanup_origin, Some(CleanupPriorPhase::Unknown));
                assert_eq!(interrupted.cleanup_cancelled, None);
                if mode == "interrupted_legacy_none" {
                    interrupted.cleanup_origin = None;
                    interrupted.cleanup_cancelled = None;
                    repository.rows.lock().unwrap()[0] = interrupted.clone();
                } else if mode == "interrupted_legacy_false" {
                    interrupted.cleanup_origin = None;
                    interrupted.cleanup_cancelled = Some(false);
                    repository.rows.lock().unwrap()[0] = interrupted.clone();
                }
                executor
                    .fail_cleanup
                    .store(false, std::sync::atomic::Ordering::Release);
                runner
                    .resolve(
                        snapshot.id,
                        host,
                        interrupted.revision,
                        true,
                        false,
                        TaskCancellation::detached(),
                    )
                    .await
                    .unwrap();
            }

            let cleaned = repository.rows.lock().unwrap()[0].clone();
            assert_eq!(cleaned.phase, DownloadPhase::Unknown, "mode={mode}");
            assert!(cleaned.temporary_cleaned, "mode={mode}");
            assert_eq!(
                cleaned.reason,
                Some(DownloadReason::SourceChanged),
                "mode={mode}"
            );
            assert_eq!(cleaned.cleanup_origin, None, "mode={mode}");
            assert_eq!(cleaned.cleanup_cancelled, None, "mode={mode}");

            // Embedded into a mixed task, cleaned Unknown download stays UncertainFile and blocks retry.
            let mixed_snapshot = MixedTaskSnapshot::new(
                MixedTaskDefinition {
                    name: "mixed-download-unknown".into(),
                    steps: vec![MixedTaskAction::Download {
                        definition: snapshot.definition.clone(),
                    }],
                    policy: MixedTaskPolicy {
                        concurrency: 1,
                        queue_timeout_ms: 5_000,
                        total_timeout_ms: 5_000,
                        rollout: None,
                    },
                },
                targets,
                "operator".into(),
                snapshot.created_at_ms,
            )
            .unwrap();
            let mut mixed_row = MixedTargetRun::initial(&mixed_snapshot, host).unwrap();
            mixed_row.revision = 3;
            mixed_row.state = MixedTaskState::Unknown;
            mixed_row.reason = Some(MixedStopReason::ChildUnknown);
            mixed_row.updated_at_ms = cleaned.updated_at_ms;
            mixed_row.steps[0].state = MixedTaskState::Unknown;
            if let MixedReceipt::Download { row } = &mut mixed_row.steps[0].receipt {
                let mut embedded = cleaned.clone();
                embedded.run_id = row.run_id;
                *row = embedded;
            }
            mixed_row.validate(&mixed_snapshot).unwrap();
            assert_eq!(
                mixed_retry_block(&mixed_snapshot, &mixed_row),
                Some(MixedRetryBlock::UncertainFile),
                "mode={mode}"
            );
            let confirm = MixedRetryConfirmation {
                format: "cshell.mixed-retry".into(),
                version: 1,
                run_id: mixed_snapshot.id(),
                snapshot_sha256: *mixed_snapshot.fingerprint(),
                targets: vec![MixedTargetRevision {
                    host_id: host,
                    revision: mixed_row.revision,
                }],
                confirm_unknown: false,
                confirm_file_replay: true,
            };
            assert_eq!(
                MixedTaskSnapshot::retry(
                    &mixed_snapshot,
                    &[mixed_row],
                    &confirm,
                    "operator".into(),
                    cleaned.updated_at_ms + 1,
                ),
                Err(TaskError::UnsafeRetry),
                "mode={mode}"
            );
        }
    }

    #[tokio::test]
    async fn fail_reloads_latest_revision_after_cancelled_checkpoint_conflict() {
        let (repository, runner) = fixture();
        let snapshot = repository.snapshot.clone();
        let stale_row = repository.rows.lock().unwrap()[0].clone();

        // Simulate a concurrent checkpoint committed inside transfer() right before
        // tokio::select! cancelled transfer(), leaving the caller with a stale row.
        let mut advanced = stale_row.clone();
        advanced.revision += 1;
        advanced.phase = DownloadPhase::Inspecting;
        advanced.intent = DownloadIntent::Inspect;
        repository
            .commit_download_target(&stale_row, &advanced)
            .await
            .unwrap();

        let mut caller_row = stale_row.clone();
        runner
            .fail(&snapshot, &mut caller_row, DownloadReason::Cancelled)
            .await
            .unwrap();
        let stored = repository.rows.lock().unwrap()[0].clone();
        assert_eq!(stored.phase, DownloadPhase::Unknown);
        assert_eq!(stored.reason, Some(DownloadReason::Cancelled));
        assert_eq!(stored.revision, advanced.revision + 1);
    }
}
