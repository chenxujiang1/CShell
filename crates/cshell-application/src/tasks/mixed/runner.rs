use super::*;
use std::time::Duration;
mod rollout;

#[derive(Clone, Debug)]
pub struct MixedTaskExecutors {
    pub command: Arc<dyn TaskExecutor>,
    pub upload: Arc<dyn UploadExecutor>,
    pub download: Arc<dyn DownloadExecutor>,
}
#[derive(Clone, Debug)]
pub struct MixedTaskRunner {
    repository: Arc<dyn MixedTaskRepository>,
    executors: MixedTaskExecutors,
    budget: TaskResourceBudget,
    clock: Arc<dyn TaskClock>,
}
impl MixedTaskRunner {
    #[allow(
        clippy::too_many_arguments,
        reason = "Explicit identity, revision and authority inputs are kept separate at this boundary"
    )]
    pub async fn repair(
        &self,
        id: TaskRunId,
        host: HostId,
        step: usize,
        revision: u64,
        operation: MixedFileOperation,
        confirmed: bool,
        cancel: TaskCancellation,
    ) -> Result<Option<MixedFileProbe>, TaskRepositoryError> {
        if revision == 0 || operation != MixedFileOperation::Probe && !confirmed {
            return Err(TaskRepositoryError::Conflict);
        }
        let _owner = self
            .budget
            .claim_run(id)
            .map_err(|_| TaskRepositoryError::Conflict)?;
        let (snapshot, row) = self
            .repository
            .load_mixed_target(id, host)
            .await?
            .ok_or(TaskRepositoryError::Missing)?;
        if row.revision != revision || !row.file_repair_allowed(step, operation) {
            return Err(TaskRepositoryError::Conflict);
        }
        let child = snapshot
            .child(host, step)
            .map_err(|_| TaskRepositoryError::Corrupt)?;
        let child_revision = row.steps[step]
            .receipt
            .file_revision()
            .ok_or(TaskRepositoryError::Conflict)?;
        if operation != MixedFileOperation::Probe {
            self.commit(
                &snapshot,
                &row,
                MixedTargetAction::BeginFileRepair { step, operation },
            )
            .await?;
        }
        let repository = Arc::new(children::ChildRepository {
            repository: self.repository.clone(),
            snapshot: snapshot.clone(),
            host,
            step,
            clock: self.clock.clone(),
            readonly: operation == MixedFileOperation::Probe,
        });
        let result: Result<_, TaskRepositoryError> = async {
            let probe = match child {
                MixedChildSnapshot::Upload(child) => {
                    let runner = BatchUploadRunner::new(
                        repository,
                        self.executors.upload.clone(),
                        self.budget.clone(),
                        self.clock.clone(),
                    );
                    match operation {
                        MixedFileOperation::Probe => {
                            let probe = runner
                                .probe_controlled(child.id, host, child_revision, cancel)
                                .await
                                .map_err(upload_failure)?;
                            Some(MixedFileProbe {
                                temporary: probe.temporary,
                                destination: probe.destination,
                            })
                        }
                        MixedFileOperation::Resume => {
                            runner
                                .resume(child.id, host, child_revision, true, cancel)
                                .await
                                .map_err(upload_failure)?;
                            None
                        }
                        MixedFileOperation::Cleanup | MixedFileOperation::Adopt => {
                            runner
                                .resolve_controlled(
                                    child.id,
                                    host,
                                    child_revision,
                                    true,
                                    operation == MixedFileOperation::Adopt,
                                    cancel,
                                )
                                .await
                                .map_err(upload_failure)?;
                            None
                        }
                    }
                }
                MixedChildSnapshot::Download(child) => {
                    let runner = BatchDownloadRunner::new(
                        repository,
                        self.executors.download.clone(),
                        self.budget.clone(),
                        self.clock.clone(),
                    );
                    match operation {
                        MixedFileOperation::Probe => {
                            let probe =
                                runner.probe(child.id, host, child_revision, cancel).await?;
                            Some(MixedFileProbe {
                                temporary: probe.temporary.map(upload_content),
                                destination: probe.destination.map(upload_content),
                            })
                        }
                        MixedFileOperation::Resume => {
                            runner
                                .resume(child.id, host, child_revision, true, cancel)
                                .await?;
                            None
                        }
                        MixedFileOperation::Cleanup | MixedFileOperation::Adopt => {
                            runner
                                .resolve(
                                    child.id,
                                    host,
                                    child_revision,
                                    true,
                                    operation == MixedFileOperation::Adopt,
                                    cancel,
                                )
                                .await?;
                            None
                        }
                    }
                }
                _ => return Err(TaskRepositoryError::Conflict),
            };
            Ok(probe)
        }
        .await;
        if operation != MixedFileOperation::Probe {
            let row = self.load(&snapshot, host).await?;
            let terminal_stop = if snapshot.definition().policy.rollout.is_some() {
                let carrier_host = snapshot.targets().targets()[0].id;
                let carrier = if carrier_host == host {
                    row.clone()
                } else {
                    self.load(&snapshot, carrier_host).await?
                };
                carrier
                    .rollout
                    .as_ref()
                    .and_then(MixedRolloutProgress::terminal_stop_reason)
            } else {
                None
            };
            self.commit(
                &snapshot,
                &row,
                MixedTargetAction::FinishFileRepair(terminal_stop),
            )
            .await?;
        }
        result
    }
    pub fn new(
        repository: Arc<dyn MixedTaskRepository>,
        executors: MixedTaskExecutors,
        budget: TaskResourceBudget,
        clock: Arc<dyn TaskClock>,
    ) -> Self {
        Self {
            repository,
            executors,
            budget,
            clock,
        }
    }
    async fn commit(
        &self,
        snapshot: &MixedTaskSnapshot,
        row: &MixedTargetRun,
        action: MixedTargetAction,
    ) -> Result<MixedTargetRun, TaskRepositoryError> {
        let patch = row
            .prepare(
                snapshot,
                action,
                self.clock
                    .now_ms()
                    .map_err(|_| TaskRepositoryError::Unavailable)?,
            )
            .map_err(|_| TaskRepositoryError::Corrupt)?;
        let revision = tokio::time::timeout(
            Duration::from_secs(5),
            self.repository.commit_mixed_target(&patch),
        )
        .await
        .map_err(|_| TaskRepositoryError::Unavailable)??;
        if revision != patch.after().revision {
            return Err(TaskRepositoryError::Unavailable);
        }
        Ok(patch.after().clone())
    }
    async fn load(
        &self,
        snapshot: &MixedTaskSnapshot,
        host: HostId,
    ) -> Result<MixedTargetRun, TaskRepositoryError> {
        let (saved, row) = self
            .repository
            .load_mixed_target(snapshot.id(), host)
            .await?
            .ok_or(TaskRepositoryError::Missing)?;
        if saved.fingerprint() != snapshot.fingerprint() {
            return Err(TaskRepositoryError::Corrupt);
        }
        Ok(row)
    }
    pub async fn recover(&self, id: TaskRunId) -> Result<(), TaskRepositoryError> {
        let _owner = self
            .budget
            .claim_run(id)
            .map_err(|_| TaskRepositoryError::Conflict)?;
        let (snapshot, rows) = self
            .repository
            .load_mixed_task(id)
            .await?
            .ok_or(TaskRepositoryError::Missing)?;
        let terminal_stop = rows
            .iter()
            .find_map(|row| row.rollout.as_ref())
            .and_then(MixedRolloutProgress::terminal_stop_reason);
        for row in &rows {
            if row.state == MixedTaskState::Running {
                self.commit(&snapshot, row, MixedTargetAction::Recover(terminal_stop))
                    .await?;
            } else if row.state == MixedTaskState::Pending
                && let Some(reason) = terminal_stop
            {
                self.commit(&snapshot, row, MixedTargetAction::Stop(reason))
                    .await?;
            }
        }
        if let Some(carrier) = rows.first()
            && carrier
                .rollout
                .as_ref()
                .is_some_and(|progress| progress.stage == MixedRolloutStage::Running)
        {
            self.rollout_action(
                &snapshot,
                MixedRolloutAction::Stop(MixedRolloutStop::Restarted),
                None,
            )
            .await?;
        }
        Ok(())
    }
    pub async fn cancel_pending(&self, id: TaskRunId) -> Result<(), TaskRepositoryError> {
        let _owner = self
            .budget
            .claim_run(id)
            .map_err(|_| TaskRepositoryError::Conflict)?;
        let (snapshot, mut rows) = self
            .repository
            .load_mixed_task(id)
            .await?
            .ok_or(TaskRepositoryError::Missing)?;
        let terminal_stop = rows
            .iter()
            .find_map(|row| row.rollout.as_ref())
            .and_then(MixedRolloutProgress::terminal_stop_reason);
        let stop_reason = terminal_stop.unwrap_or(MixedStopReason::UserCancelled);
        let had_pending = rows.iter().any(|row| row.state == MixedTaskState::Pending);
        if terminal_stop.is_none()
            && rows
                .iter()
                .find_map(|row| row.rollout.as_ref())
                .is_some_and(|progress| {
                    had_pending
                        || !matches!(
                            progress.stage,
                            MixedRolloutStage::Finished | MixedRolloutStage::Stopped
                        )
                })
        {
            // Persist the parent rollout cancellation intent before closing Pending
            // targets so recovery after a partial write never restores restartability.
            let carrier = self
                .commit_rollout_action(
                    &snapshot,
                    MixedRolloutAction::Stop(MixedRolloutStop::UserCancelled),
                    None,
                )
                .await?;
            if let Some(slot) = rows.iter_mut().find(|row| row.host_id == carrier.host_id) {
                *slot = carrier;
            }
        }
        for row in &rows {
            if row.state == MixedTaskState::Pending {
                self.commit(&snapshot, row, MixedTargetAction::Stop(stop_reason))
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
        let (snapshot, rows) = self
            .repository
            .load_mixed_task(id)
            .await?
            .ok_or(TaskRepositoryError::Missing)?;
        if rows.iter().any(|row| row.state == MixedTaskState::Running) {
            return Err(TaskRepositoryError::Conflict);
        }
        if snapshot.definition().policy.rollout.is_some() {
            return self.run_rollout(snapshot, rows, cancel).await;
        }
        let queued_at = tokio::time::Instant::now();
        let mut pending = rows
            .into_iter()
            .filter(|row| row.state == MixedTaskState::Pending);
        let mut jobs = tokio::task::JoinSet::new();
        let deadline = tokio::time::sleep(Duration::from_millis(
            snapshot.definition().policy.total_timeout_ms,
        ));
        tokio::pin!(deadline);
        loop {
            while jobs.len() < usize::from(snapshot.definition().policy.concurrency) {
                let Some(row) = pending.next() else {
                    break;
                };
                let runner = self.clone();
                let snapshot = snapshot.clone();
                let cancel = cancel.clone();
                jobs.spawn(async move { runner.target(snapshot, row, cancel, queued_at).await });
            }
            if jobs.is_empty() {
                break;
            }
            let result = tokio::select! { biased;
                _ = &mut deadline, if cancel.reason().is_none() => { cancel.cancel(TaskStopReason::TotalTimeout); continue; }
                result = jobs.join_next() => result,
            };
            let error = match result {
                Some(Ok(Ok(()))) => None,
                Some(Ok(Err(error))) => Some(error),
                Some(Err(_)) => Some(TaskRepositoryError::Unavailable),
                None => break,
            };
            if let Some(error) = error {
                cancel.cancel(TaskStopReason::OutputFailure);
                while jobs.join_next().await.is_some() {}
                return Err(error);
            }
        }
        Ok(())
    }
    async fn target(
        &self,
        snapshot: MixedTaskSnapshot,
        mut row: MixedTargetRun,
        cancel: TaskCancellation,
        queued_at: tokio::time::Instant,
    ) -> Result<(), TaskRepositoryError> {
        if let Some(reason) = cancel.reason() {
            self.commit(
                &snapshot,
                &row,
                MixedTargetAction::Stop(stop_reason(reason)),
            )
            .await?;
            return Ok(());
        }
        if queued_at.elapsed()
            >= Duration::from_millis(snapshot.definition().policy.queue_timeout_ms)
        {
            self.commit(
                &snapshot,
                &row,
                MixedTargetAction::Stop(MixedStopReason::QueueTimeout),
            )
            .await?;
            return Ok(());
        }
        row = self
            .commit(&snapshot, &row, MixedTargetAction::Start)
            .await?;
        loop {
            if let Some(reason) = cancel.reason() {
                self.commit(
                    &snapshot,
                    &row,
                    MixedTargetAction::Stop(stop_reason(reason)),
                )
                .await?;
                return Ok(());
            }
            row = self
                .commit(&snapshot, &row, MixedTargetAction::EnterStep)
                .await?;
            let child = snapshot
                .child(row.host_id, row.next_step)
                .map_err(|_| TaskRepositoryError::Corrupt)?;
            let repository = Arc::new(children::ChildRepository {
                readonly: false,
                repository: self.repository.clone(),
                snapshot: snapshot.clone(),
                host: row.host_id,
                step: row.next_step,
                clock: self.clock.clone(),
            });
            // Leaf runners acquire their own shared budget. No outer connection lease
            // is held while a file child waits, avoiding recursive budget acquisition.
            match child {
                MixedChildSnapshot::Command(child) => {
                    let scheduler = TaskScheduler::new(
                        repository,
                        self.executors.command.clone(),
                        self.budget.clone(),
                        self.clock.clone(),
                    );
                    let (control, signals) = task_run_controls();
                    let execution = scheduler.run(child.id(), signals);
                    tokio::pin!(execution);
                    let result = tokio::select! { biased;
                        reason = cancel.cancelled() => { control.cancel_for(reason); execution.await }
                        result = &mut execution => result,
                    };
                    result.map_err(|error| match error {
                        TaskSchedulerError::Storage(error) => error,
                        _ => TaskRepositoryError::Unavailable,
                    })?;
                }
                MixedChildSnapshot::Upload(child) => {
                    BatchUploadRunner::new(
                        repository,
                        self.executors.upload.clone(),
                        self.budget.clone(),
                        self.clock.clone(),
                    )
                    .run(child.id, true, cancel.clone())
                    .await
                    .map_err(|error| match error {
                        UploadRepositoryError::Conflict => TaskRepositoryError::Conflict,
                        UploadRepositoryError::Missing => TaskRepositoryError::Missing,
                        UploadRepositoryError::Corrupt => TaskRepositoryError::Corrupt,
                        UploadRepositoryError::Unavailable => TaskRepositoryError::Unavailable,
                    })?;
                }
                MixedChildSnapshot::Download(child) => {
                    BatchDownloadRunner::new(
                        repository,
                        self.executors.download.clone(),
                        self.budget.clone(),
                        self.clock.clone(),
                    )
                    .run(child.id, true, cancel.clone())
                    .await?;
                }
            }
            row = self.load(&snapshot, row.host_id).await?;
            row = self
                .commit(
                    &snapshot,
                    &row,
                    MixedTargetAction::CompleteStep(cancel.reason().map(stop_reason)),
                )
                .await?;
            if row.state != MixedTaskState::Running {
                return Ok(());
            }
        }
    }
}
fn upload_failure(error: UploadRepositoryError) -> TaskRepositoryError {
    match error {
        UploadRepositoryError::Conflict => TaskRepositoryError::Conflict,
        UploadRepositoryError::Missing => TaskRepositoryError::Missing,
        UploadRepositoryError::Unavailable => TaskRepositoryError::Unavailable,
        UploadRepositoryError::Corrupt => TaskRepositoryError::Corrupt,
    }
}
fn upload_content(content: DownloadContent) -> UploadContent {
    UploadContent {
        size: content.size,
        sha256: content.sha256,
    }
}
fn stop_reason(reason: TaskStopReason) -> MixedStopReason {
    match reason {
        TaskStopReason::TotalTimeout => MixedStopReason::TotalTimeout,
        TaskStopReason::FailureThreshold => MixedStopReason::FailureThreshold,
        TaskStopReason::OutputFailure | TaskStopReason::TransportLost => {
            MixedStopReason::StorageFailure
        }
        _ => MixedStopReason::UserCancelled,
    }
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::field_reassign_with_default
)]
mod rollout_repair_tests {
    use super::*;
    use std::sync::{
        Mutex,
        atomic::{AtomicU64, Ordering},
    };

    #[derive(Debug)]
    struct FixedClock(AtomicU64);
    impl TaskClock for FixedClock {
        fn now_ms(&self) -> Result<u64, TaskError> {
            Ok(self.0.load(Ordering::Acquire))
        }
    }

    #[derive(Debug)]
    struct MemoryMixedRepo {
        snapshot: MixedTaskSnapshot,
        rows: Mutex<Vec<MixedTargetRun>>,
    }
    #[async_trait]
    impl MixedTaskRepository for MemoryMixedRepo {
        async fn list_mixed_tasks(
            &self,
            _: Option<TaskRunId>,
            _: usize,
        ) -> Result<Vec<MixedRunSummary>, TaskRepositoryError> {
            Ok(Vec::new())
        }
        async fn load_mixed_page(
            &self,
            id: TaskRunId,
            _: Option<HostId>,
            limit: usize,
        ) -> Result<Option<MixedPageData>, TaskRepositoryError> {
            if id != self.snapshot.id() {
                return Ok(None);
            }
            let rows = self.rows.lock().unwrap().clone();
            let mut counts = [0_u64; 7];
            let mut pending = Vec::new();
            for row in &rows {
                counts[row.state.code() as usize] += 1;
                if row.state == MixedTaskState::Pending {
                    pending.push(MixedTargetRevision {
                        host_id: row.host_id,
                        revision: row.revision,
                    });
                }
            }
            Ok(Some(MixedPageData {
                snapshot: self.snapshot.clone(),
                rows,
                counts,
                pending,
                after: None,
                next: None,
                limit,
            }))
        }
        async fn create_mixed_task(
            &self,
            _: &MixedTaskSnapshot,
        ) -> Result<(), TaskRepositoryError> {
            Err(TaskRepositoryError::Conflict)
        }
        async fn load_mixed_task(
            &self,
            id: TaskRunId,
        ) -> Result<Option<(MixedTaskSnapshot, Vec<MixedTargetRun>)>, TaskRepositoryError> {
            Ok((id == self.snapshot.id())
                .then(|| (self.snapshot.clone(), self.rows.lock().unwrap().clone())))
        }
        async fn load_mixed_target(
            &self,
            id: TaskRunId,
            host: HostId,
        ) -> Result<Option<(MixedTaskSnapshot, MixedTargetRun)>, TaskRepositoryError> {
            if id != self.snapshot.id() {
                return Ok(None);
            }
            Ok(self
                .rows
                .lock()
                .unwrap()
                .iter()
                .find(|row| row.host_id == host)
                .cloned()
                .map(|row| (self.snapshot.clone(), row)))
        }
        async fn commit_mixed_target(
            &self,
            patch: &MixedTargetPatch,
        ) -> Result<u64, TaskRepositoryError> {
            let mut rows = self.rows.lock().unwrap();
            let row = rows
                .iter_mut()
                .find(|row| row.host_id == patch.before.host_id)
                .ok_or(TaskRepositoryError::Missing)?;
            if *row != patch.before {
                return Err(TaskRepositoryError::Conflict);
            }
            *row = patch.after.clone();
            Ok(row.revision)
        }
    }

    #[derive(Debug)]
    struct MockCommandConnection {
        exit_code: u32,
    }
    #[async_trait]
    impl TaskConnection for MockCommandConnection {
        async fn execute(
            &mut self,
            _: usize,
            _: &str,
            _: TaskCancellation,
        ) -> Result<u32, TaskStopReason> {
            Ok(self.exit_code)
        }
        async fn close(&mut self) {}
    }

    #[derive(Debug)]
    struct MockCommandExecutor {
        hosts: Mutex<Vec<HostId>>,
        fail_hosts: Vec<HostId>,
    }
    #[async_trait]
    impl TaskExecutor for MockCommandExecutor {
        async fn connect(
            &self,
            _: TaskSnapshot,
            host: HostId,
            _: TaskCancellation,
        ) -> Result<Box<dyn TaskConnection>, TaskStopReason> {
            self.hosts.lock().unwrap().push(host);
            Ok(Box::new(MockCommandConnection {
                exit_code: u32::from(self.fail_hosts.contains(&host)),
            }))
        }
    }

    #[derive(Debug)]
    struct EmptyUploadSource;
    #[async_trait]
    impl UploadSource for EmptyUploadSource {
        async fn read(&mut self, _: u64, _: usize) -> Result<Vec<u8>, UploadReason> {
            Ok(Vec::new())
        }
    }

    #[derive(Debug)]
    struct MockUploadRemote {
        fail_publish: bool,
        content: UploadContent,
    }
    #[async_trait]
    impl UploadRemote for MockUploadRemote {
        async fn preflight(&mut self, _: &str, _: &str) -> Result<(), UploadReason> {
            Ok(())
        }
        async fn create(&mut self, _: &str) -> Result<(), UploadReason> {
            Ok(())
        }
        async fn reopen(&mut self, _: &str) -> Result<u64, UploadReason> {
            Ok(0)
        }
        async fn read(&mut self, _: &str, _: u64, _: usize) -> Result<Vec<u8>, UploadReason> {
            Ok(Vec::new())
        }
        async fn write(&mut self, _: u64, _: &[u8]) -> Result<(), UploadReason> {
            Ok(())
        }
        async fn verify(&mut self, _: &str) -> Result<UploadContent, UploadReason> {
            Ok(self.content)
        }
        async fn publish(&mut self, _: &str, _: &str) -> Result<(), UploadReason> {
            if self.fail_publish {
                Err(UploadReason::Transport)
            } else {
                Ok(())
            }
        }
        async fn cleanup(&mut self, _: &str) -> Result<(), UploadReason> {
            Ok(())
        }
        async fn probe(&mut self, _: &str, _: &str) -> Result<UploadProbe, UploadReason> {
            Ok(UploadProbe {
                temporary: None,
                destination: Some(self.content),
            })
        }
        async fn close(&mut self) {}
    }

    #[derive(Debug)]
    struct MockUploadExecutor {
        uncertain_host: HostId,
        uploads_started: Mutex<Vec<HostId>>,
        content: UploadContent,
    }
    #[async_trait]
    impl UploadExecutor for MockUploadExecutor {
        async fn source(
            &self,
            _: &BatchUploadSnapshot,
        ) -> Result<Box<dyn UploadSource>, UploadReason> {
            Ok(Box::new(EmptyUploadSource))
        }
        async fn connect(
            &self,
            _: &BatchUploadSnapshot,
            host: HostId,
            _: TaskCancellation,
        ) -> Result<Box<dyn UploadRemote>, UploadReason> {
            self.uploads_started.lock().unwrap().push(host);
            Ok(Box::new(MockUploadRemote {
                fail_publish: host == self.uncertain_host,
                content: self.content,
            }))
        }
    }

    #[derive(Debug)]
    struct UnusedDownloadExecutor;
    #[async_trait]
    impl DownloadExecutor for UnusedDownloadExecutor {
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

    #[tokio::test]
    async fn repaired_file_step_in_finished_rollout_resumes_only_remaining_command_after_reconfirmation()
     {
        let base = crate::tasks::tests::fixture(2).unwrap();
        let host0 = base.targets().targets()[0].id;
        let host1 = base.targets().targets()[1].id;
        let mut command = base.definition().clone();
        command.policy.concurrency = 1;
        let content = UploadContent {
            size: 0,
            sha256: Sha256::digest([]).into(),
        };
        let policy = MixedRolloutPolicy {
            batch_size: 1,
            canary_count: 0,
            batch_delay_ms: 5_000,
            failure_limit: None,
            ..Default::default()
        };
        let snapshot = MixedTaskSnapshot::new(
            MixedTaskDefinition {
                name: "rollout-repair-e2e".into(),
                steps: vec![
                    MixedTaskAction::Upload {
                        definition: BatchUploadDefinition {
                            publication_policy: None,
                            name: "upload".into(),
                            local_source: std::env::temp_dir()
                                .join("cshell-rollout-upload")
                                .to_string_lossy()
                                .into_owned(),
                            remote_destination: "/srv/app".into(),
                            size: content.size,
                            sha256: content.sha256,
                            concurrency: 1,
                            queue_timeout_ms: 5_000,
                            connect_timeout_ms: 5_000,
                            transfer_timeout_ms: 5_000,
                        },
                    },
                    MixedTaskAction::Command {
                        definition: command,
                    },
                ],
                policy: MixedTaskPolicy {
                    concurrency: 1,
                    queue_timeout_ms: 5_000,
                    total_timeout_ms: 60_000,
                    rollout: Some(policy.clone()),
                },
            },
            base.targets().clone(),
            "operator".into(),
            1_000,
        )
        .unwrap();
        let initial_rows: Vec<_> = snapshot
            .targets()
            .targets()
            .iter()
            .map(|host| MixedTargetRun::initial(&snapshot, host.id).unwrap())
            .collect();
        let repository = Arc::new(MemoryMixedRepo {
            snapshot: snapshot.clone(),
            rows: Mutex::new(initial_rows),
        });
        let commands = Arc::new(MockCommandExecutor {
            hosts: Mutex::new(Vec::new()),
            fail_hosts: Vec::new(),
        });
        let uploads = Arc::new(MockUploadExecutor {
            uncertain_host: host0,
            uploads_started: Mutex::new(Vec::new()),
            content,
        });
        // Start with batch_delay_ms = 0 during run 1? No: keep batch_delay_ms = 5_000,
        // and advance the deterministic clock past batch 0's delay once batch 0 finishes.
        let clock = Arc::new(FixedClock(AtomicU64::new(1_000)));
        let runner = MixedTaskRunner::new(
            repository.clone(),
            MixedTaskExecutors {
                command: commands.clone(),
                upload: uploads.clone(),
                download: Arc::new(UnusedDownloadExecutor),
            },
            TaskResourceBudget::new(TaskResourceLimits::default()).unwrap(),
            clock.clone(),
        );

        // Advance clock past batch 0's 5s delay so run 1 doesn't sleep 5s in test.
        let clock_bumper = clock.clone();
        let repo_probe = repository.clone();
        let bumper = tokio::spawn(async move {
            for _ in 0..200 {
                if repo_probe
                    .rows
                    .lock()
                    .unwrap()
                    .first()
                    .and_then(|row| row.rollout.as_ref())
                    .is_some_and(|progress| progress.next_batch >= 1)
                {
                    clock_bumper.0.store(7_000, Ordering::Release);
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        });
        runner
            .run(snapshot.id(), true, TaskCancellation::detached())
            .await
            .unwrap();
        bumper.await.unwrap();

        let rows = repository.rows.lock().unwrap().clone();
        let carrier_rollout = rows[0].rollout.clone().unwrap();
        assert_eq!(carrier_rollout.stage, MixedRolloutStage::Finished);
        assert_eq!(carrier_rollout.deadline_ms, Some(61_000));
        assert_eq!(rows[0].state, MixedTaskState::Unknown);
        assert_eq!(rows[0].next_step, 0);
        assert_eq!(rows[1].state, MixedTaskState::Succeeded);
        assert_eq!(*commands.hosts.lock().unwrap(), vec![host1]);

        // Repair host0's upload via Adopt. Must NOT automatically execute step 1 command.
        clock.0.store(13_000, Ordering::Release);
        runner
            .repair(
                snapshot.id(),
                host0,
                0,
                rows[0].revision,
                MixedFileOperation::Adopt,
                true,
                TaskCancellation::detached(),
            )
            .await
            .unwrap();
        let after_repair = repository.rows.lock().unwrap().clone();
        assert_eq!(after_repair[0].state, MixedTaskState::Pending);
        assert_eq!(after_repair[0].next_step, 1);
        assert_eq!(after_repair[0].steps[0].state, MixedTaskState::Succeeded);
        assert_eq!(after_repair[0].steps[1].state, MixedTaskState::Pending);
        assert_eq!(*commands.hosts.lock().unwrap(), vec![host1]);

        // Build a fresh confirmation bound to both Pending rows and carrier rollout revision.
        let page = MixedStatusPage::from_data(
            repository
                .load_mixed_page(snapshot.id(), None, 16)
                .await
                .unwrap()
                .unwrap(),
            false,
        )
        .unwrap();
        let rollout_doc = MixedRolloutDocument {
            format: "cshell.mixed-rollout".into(),
            version: 1,
            run_id: snapshot.id(),
            snapshot_sha256: *snapshot.fingerprint(),
            carrier_host: host0,
            carrier_revision: after_repair[0].revision,
            target_count: 2,
            policy,
            progress: after_repair[0].rollout.clone().unwrap(),
            updated_at_ms: after_repair[0].updated_at_ms,
            active: false,
        };
        let confirmation = page.confirmation_bound(Some(&rollout_doc)).unwrap();
        assert_eq!(confirmation.pending.len(), 1);
        assert_eq!(confirmation.pending[0].host_id, host0);

        // Re-confirm before deadline: must run ONLY host0's remaining command step
        // and finish promptly without waiting 5s for the empty trailing batch 1.
        let uploads_before = uploads.uploads_started.lock().unwrap().len();
        let started = std::time::Instant::now();
        runner
            .run(snapshot.id(), true, TaskCancellation::detached())
            .await
            .unwrap();
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "empty trailing batch should not wait 5s batch_delay_ms: {:?}",
            started.elapsed()
        );
        let final_rows = repository.rows.lock().unwrap().clone();
        assert_eq!(final_rows[0].state, MixedTaskState::Succeeded);
        assert_eq!(final_rows[1].state, MixedTaskState::Succeeded);
        let final_rollout = final_rows[0].rollout.as_ref().unwrap();
        assert_eq!(final_rollout.stage, MixedRolloutStage::Finished);
        assert_eq!(final_rollout.deadline_ms, Some(61_000));
        assert_eq!(*commands.hosts.lock().unwrap(), vec![host1, host0]);
        assert_eq!(
            uploads.uploads_started.lock().unwrap().len(),
            uploads_before,
            "completed upload step must not be re-executed"
        );
    }

    #[tokio::test]
    async fn canary_and_failure_threshold_close_pending_targets_and_allow_capture_and_retry() {
        for (canary_count, failure_limit, count, expected_stop, expected_target_reason) in [
            (
                1,
                None,
                2,
                MixedRolloutStop::CanaryFailed,
                MixedStopReason::CanaryFailed,
            ),
            (
                1,
                None,
                1,
                MixedRolloutStop::CanaryFailed,
                MixedStopReason::CanaryFailed,
            ),
            (
                0,
                Some(1),
                2,
                MixedRolloutStop::FailureThreshold,
                MixedStopReason::FailureThreshold,
            ),
        ] {
            let base = crate::tasks::tests::fixture(count).unwrap();
            let host0 = base.targets().targets()[0].id;
            let mut command = base.definition().clone();
            command.policy.concurrency = 1;
            command.steps[0].idempotent = false;
            let snapshot = MixedTaskSnapshot::new(
                MixedTaskDefinition {
                    name: "rollout-stop".into(),
                    steps: vec![MixedTaskAction::Command {
                        definition: command,
                    }],
                    policy: MixedTaskPolicy {
                        concurrency: 1,
                        queue_timeout_ms: 5_000,
                        total_timeout_ms: 60_000,
                        rollout: Some(MixedRolloutPolicy {
                            batch_size: 1,
                            canary_count,
                            failure_limit,
                            ..Default::default()
                        }),
                    },
                },
                base.targets().clone(),
                "operator".into(),
                1_000,
            )
            .unwrap();
            let initial_rows: Vec<_> = snapshot
                .targets()
                .targets()
                .iter()
                .map(|host| MixedTargetRun::initial(&snapshot, host.id).unwrap())
                .collect();
            let repository = Arc::new(MemoryMixedRepo {
                snapshot: snapshot.clone(),
                rows: Mutex::new(initial_rows),
            });
            let commands = Arc::new(MockCommandExecutor {
                hosts: Mutex::new(Vec::new()),
                fail_hosts: vec![host0],
            });
            let uploads = Arc::new(MockUploadExecutor {
                uncertain_host: HostId::new(),
                uploads_started: Mutex::new(Vec::new()),
                content: UploadContent {
                    size: 0,
                    sha256: Sha256::digest([]).into(),
                },
            });
            let clock = Arc::new(FixedClock(AtomicU64::new(1_000)));
            let runner = MixedTaskRunner::new(
                repository.clone(),
                MixedTaskExecutors {
                    command: commands.clone(),
                    upload: uploads,
                    download: Arc::new(UnusedDownloadExecutor),
                },
                TaskResourceBudget::new(TaskResourceLimits::default()).unwrap(),
                clock,
            );
            runner
                .run(snapshot.id(), true, TaskCancellation::detached())
                .await
                .unwrap();

            let rows = repository.rows.lock().unwrap().clone();
            let rollout = rows[0].rollout.as_ref().unwrap();
            assert_eq!(rollout.stage, MixedRolloutStage::Stopped);
            assert_eq!(rollout.reason, Some(expected_stop));
            assert_eq!(rows[0].state, MixedTaskState::Failed);
            assert_eq!(*commands.hosts.lock().unwrap(), vec![host0]);
            assert!(
                rows.iter().all(|row| !matches!(
                    row.state,
                    MixedTaskState::Pending | MixedTaskState::Running
                )),
                "no Pending/Running targets may remain after stop"
            );
            // In-place restart must be rejected.
            assert_eq!(
                preflight_mixed_rollout_start(&snapshot, &rows, 1_100),
                Err(TaskRepositoryError::Conflict)
            );
            // Result capture must succeed immediately.
            let captured =
                MixedResultDocument::from_rows(snapshot.clone(), rows.clone(), 1_200).unwrap();
            assert_eq!(captured.targets.len(), count);
            // Started non-idempotent host0 remains blocked from retry.
            assert_eq!(
                mixed_retry_block(&snapshot, &rows[0]),
                Some(MixedRetryBlock::CommandNotIdempotent)
            );
            if count > 1 {
                assert_eq!(rows[1].state, MixedTaskState::Cancelled);
                assert_eq!(rows[1].reason, Some(expected_target_reason));
                assert_eq!(mixed_retry_block(&snapshot, &rows[1]), None);
                let retry_confirmation = MixedRetryConfirmation {
                    format: "cshell.mixed-retry".into(),
                    version: 1,
                    run_id: snapshot.id(),
                    snapshot_sha256: *snapshot.fingerprint(),
                    targets: vec![MixedTargetRevision {
                        host_id: rows[1].host_id,
                        revision: rows[1].revision,
                    }],
                    confirm_unknown: false,
                    confirm_file_replay: false,
                };
                let retried = MixedTaskSnapshot::retry(
                    &snapshot,
                    &rows,
                    &retry_confirmation,
                    "operator".into(),
                    1_200,
                )
                .unwrap();
                assert_eq!(retried.targets().targets().len(), 1);
                assert_eq!(retried.targets().targets()[0].id, rows[1].host_id);
            }
        }
    }

    #[tokio::test]
    async fn single_batch_repaired_rollout_does_not_wait_batch_delay_or_timeout() {
        for inject_legacy_delay in [false, true] {
            let base = crate::tasks::tests::fixture(1).unwrap();
            let host0 = base.targets().targets()[0].id;
            let mut command = base.definition().clone();
            command.policy.concurrency = 1;
            let content = UploadContent {
                size: 0,
                sha256: Sha256::digest([]).into(),
            };
            let policy = MixedRolloutPolicy {
                batch_size: 1,
                canary_count: 0,
                batch_delay_ms: 30_000,
                failure_limit: None,
                ..Default::default()
            };
            let snapshot = MixedTaskSnapshot::new(
                MixedTaskDefinition {
                    name: "single-batch-repair".into(),
                    steps: vec![
                        MixedTaskAction::Upload {
                            definition: BatchUploadDefinition {
                                publication_policy: None,
                                name: "upload".into(),
                                local_source: std::env::temp_dir()
                                    .join("cshell-single-batch-upload")
                                    .to_string_lossy()
                                    .into_owned(),
                                remote_destination: "/srv/app".into(),
                                size: content.size,
                                sha256: content.sha256,
                                concurrency: 1,
                                queue_timeout_ms: 5_000,
                                connect_timeout_ms: 5_000,
                                transfer_timeout_ms: 5_000,
                            },
                        },
                        MixedTaskAction::Command {
                            definition: command,
                        },
                    ],
                    policy: MixedTaskPolicy {
                        concurrency: 1,
                        queue_timeout_ms: 5_000,
                        total_timeout_ms: 5_000,
                        rollout: Some(policy),
                    },
                },
                base.targets().clone(),
                "operator".into(),
                1_000,
            )
            .unwrap();
            let initial_rows = vec![MixedTargetRun::initial(&snapshot, host0).unwrap()];
            let repository = Arc::new(MemoryMixedRepo {
                snapshot: snapshot.clone(),
                rows: Mutex::new(initial_rows),
            });
            let commands = Arc::new(MockCommandExecutor {
                hosts: Mutex::new(Vec::new()),
                fail_hosts: Vec::new(),
            });
            let uploads = Arc::new(MockUploadExecutor {
                uncertain_host: host0,
                uploads_started: Mutex::new(Vec::new()),
                content,
            });
            let clock = Arc::new(FixedClock(AtomicU64::new(1_000)));
            let runner = MixedTaskRunner::new(
                repository.clone(),
                MixedTaskExecutors {
                    command: commands.clone(),
                    upload: uploads,
                    download: Arc::new(UnusedDownloadExecutor),
                },
                TaskResourceBudget::new(TaskResourceLimits::default()).unwrap(),
                clock.clone(),
            );
            runner
                .run(snapshot.id(), true, TaskCancellation::detached())
                .await
                .unwrap();

            let rows = repository.rows.lock().unwrap().clone();
            let rollout = rows[0].rollout.as_ref().unwrap();
            assert_eq!(rollout.stage, MixedRolloutStage::Finished);
            assert_eq!(rollout.not_before_ms, 0);
            assert_eq!(rollout.deadline_ms, Some(6_000));

            if inject_legacy_delay {
                let mut rows = repository.rows.lock().unwrap();
                rows[0].rollout.as_mut().unwrap().not_before_ms = 31_000;
            }

            let repair_rev = repository.rows.lock().unwrap()[0].revision;
            clock.0.store(2_000, Ordering::Release);
            runner
                .repair(
                    snapshot.id(),
                    host0,
                    0,
                    repair_rev,
                    MixedFileOperation::Adopt,
                    true,
                    TaskCancellation::detached(),
                )
                .await
                .unwrap();

            let started = std::time::Instant::now();
            runner
                .run(snapshot.id(), true, TaskCancellation::detached())
                .await
                .unwrap();
            assert!(
                started.elapsed() < Duration::from_secs(2),
                "single-batch repaired rollout waited for stale batch_delay_ms: {:?}",
                started.elapsed()
            );
            let final_rows = repository.rows.lock().unwrap().clone();
            assert_eq!(final_rows[0].state, MixedTaskState::Succeeded);
            assert_eq!(
                final_rows[0].rollout.as_ref().unwrap().deadline_ms,
                Some(6_000)
            );
            assert_eq!(final_rows[0].rollout.as_ref().unwrap().not_before_ms, 0);
            assert_eq!(*commands.hosts.lock().unwrap(), vec![host0]);
        }
    }

    #[tokio::test]
    async fn stopped_rollout_file_repair_recovery_and_cancel_preserve_stop_reason_and_allow_export()
    {
        let content = UploadContent {
            size: 0,
            sha256: Sha256::digest([]).into(),
        };
        let stop_cases = [
            (
                MixedRolloutStop::CanaryFailed,
                MixedStopReason::CanaryFailed,
                MixedTaskState::Cancelled,
            ),
            (
                MixedRolloutStop::FailureThreshold,
                MixedStopReason::FailureThreshold,
                MixedTaskState::Cancelled,
            ),
            (
                MixedRolloutStop::TotalTimeout,
                MixedStopReason::TotalTimeout,
                MixedTaskState::TimedOut,
            ),
            (
                MixedRolloutStop::UserCancelled,
                MixedStopReason::UserCancelled,
                MixedTaskState::Cancelled,
            ),
        ];

        for (rollout_stop, expected_reason, expected_state) in stop_cases {
            for (final_step, repair_non_carrier) in [(false, false), (false, true), (true, false)] {
                let base = crate::tasks::tests::fixture(2).unwrap();
                let host0 = base.targets().targets()[0].id;
                let host1 = base.targets().targets()[1].id;
                let repair_host = if repair_non_carrier { host1 } else { host0 };
                let repair_index = usize::from(repair_non_carrier);
                let mut command = base.definition().clone();
                command.policy.concurrency = 1;
                let upload_action = MixedTaskAction::Upload {
                    definition: BatchUploadDefinition {
                        publication_policy: None,
                        name: "upload".into(),
                        local_source: std::env::temp_dir()
                            .join("cshell-stopped-rollout-repair")
                            .to_string_lossy()
                            .into_owned(),
                        remote_destination: "/srv/app".into(),
                        size: content.size,
                        sha256: content.sha256,
                        concurrency: 1,
                        queue_timeout_ms: 5_000,
                        connect_timeout_ms: 5_000,
                        transfer_timeout_ms: 5_000,
                    },
                };
                let steps = if final_step {
                    vec![upload_action]
                } else {
                    vec![
                        upload_action,
                        MixedTaskAction::Command {
                            definition: command,
                        },
                    ]
                };
                let policy = MixedRolloutPolicy {
                    batch_size: 1,
                    canary_count: 1,
                    failure_limit: Some(1),
                    ..Default::default()
                };
                let snapshot = MixedTaskSnapshot::new(
                    MixedTaskDefinition {
                        name: "stopped-rollout-repair".into(),
                        steps,
                        policy: MixedTaskPolicy {
                            concurrency: 1,
                            queue_timeout_ms: 5_000,
                            total_timeout_ms: 10_000,
                            rollout: Some(policy.clone()),
                        },
                    },
                    base.targets().clone(),
                    "operator".into(),
                    1_000,
                )
                .unwrap();
                let mut rows = vec![
                    MixedTargetRun::initial(&snapshot, host0).unwrap(),
                    MixedTargetRun::initial(&snapshot, host1).unwrap(),
                ];
                // Place rollout in the terminal Stopped state on carrier host0.
                let started = rows[0]
                    .rollout
                    .as_ref()
                    .unwrap()
                    .prepare(
                        &policy,
                        2,
                        10_000,
                        MixedRolloutAction::Start { batch: 0 },
                        1_000,
                    )
                    .unwrap();
                let stopped = started
                    .prepare(
                        &policy,
                        2,
                        10_000,
                        MixedRolloutAction::Stop(rollout_stop),
                        1_100,
                    )
                    .unwrap();
                rows[0].rollout = Some(stopped);
                rows[0].updated_at_ms = 1_100;

                // Place the target to be repaired in Unknown upload PublishIntent (adoptable).
                rows[repair_index].revision = 2;
                rows[repair_index].state = MixedTaskState::Unknown;
                rows[repair_index].reason = Some(MixedStopReason::ChildUnknown);
                rows[repair_index].updated_at_ms = 1_100;
                rows[repair_index].steps[0].state = MixedTaskState::Unknown;
                if let MixedReceipt::Upload { row } = &mut rows[repair_index].steps[0].receipt {
                    row.revision = 5;
                    row.phase = UploadPhase::Unknown;
                    row.intent = UploadIntent::Publish;
                    row.temporary_owned = true;
                    row.verified = true;
                    row.reason = Some(UploadReason::Transport);
                    row.updated_at_ms = 1_100;
                }
                // Close the other host with the same terminal stop reason.
                let other = 1 - repair_index;
                rows[other].revision = 2;
                rows[other].state = expected_state;
                rows[other].reason = Some(expected_reason);
                rows[other].updated_at_ms = 1_100;

                rows[0].validate(&snapshot).unwrap();
                rows[1].validate(&snapshot).unwrap();

                let repository = Arc::new(MemoryMixedRepo {
                    snapshot: snapshot.clone(),
                    rows: Mutex::new(rows),
                });
                let commands = Arc::new(MockCommandExecutor {
                    hosts: Mutex::new(Vec::new()),
                    fail_hosts: Vec::new(),
                });
                let uploads = Arc::new(MockUploadExecutor {
                    uncertain_host: repair_host,
                    uploads_started: Mutex::new(Vec::new()),
                    content,
                });
                let clock = Arc::new(FixedClock(AtomicU64::new(1_200)));
                let runner = MixedTaskRunner::new(
                    repository.clone(),
                    MixedTaskExecutors {
                        command: commands.clone(),
                        upload: uploads,
                        download: Arc::new(UnusedDownloadExecutor),
                    },
                    TaskResourceBudget::new(TaskResourceLimits::default()).unwrap(),
                    clock.clone(),
                );

                // 1) Normal file repair finishes atomically without creating Pending under stopped rollout.
                let repair_rev = repository.rows.lock().unwrap()[repair_index].revision;
                runner
                    .repair(
                        snapshot.id(),
                        repair_host,
                        0,
                        repair_rev,
                        MixedFileOperation::Adopt,
                        true,
                        TaskCancellation::detached(),
                    )
                    .await
                    .unwrap();

                let after = repository.rows.lock().unwrap().clone();
                assert_eq!(
                    after[0].rollout.as_ref().unwrap().stage,
                    MixedRolloutStage::Stopped
                );
                assert_eq!(
                    after[0].rollout.as_ref().unwrap().reason,
                    Some(rollout_stop)
                );
                assert!(commands.hosts.lock().unwrap().is_empty());
                assert_eq!(
                    after[repair_index].steps[0].state,
                    MixedTaskState::Succeeded
                );
                if final_step {
                    assert_eq!(after[repair_index].state, MixedTaskState::Succeeded);
                    assert_eq!(after[repair_index].reason, None);
                } else {
                    assert_eq!(after[repair_index].state, expected_state);
                    assert_eq!(after[repair_index].reason, Some(expected_reason));
                    assert_eq!(after[repair_index].next_step, 1);
                    assert_eq!(after[repair_index].steps[1].state, MixedTaskState::Pending);
                }
                // Immediate result capture must succeed without manual cancel.
                let captured =
                    MixedResultDocument::from_rows(snapshot.clone(), after.clone(), 1_300).unwrap();
                assert_eq!(captured.targets.len(), 2);
                // In-place restart remains rejected.
                assert_eq!(
                    runner
                        .run(snapshot.id(), true, TaskCancellation::detached())
                        .await,
                    Err(TaskRepositoryError::Conflict)
                );
                // Non-final repaired target is eligible for reviewed retry into a new run (requires confirm_file_replay).
                if !final_step {
                    assert_eq!(mixed_retry_block(&snapshot, &after[repair_index]), None);
                    let confirm_without_replay = MixedRetryConfirmation {
                        format: "cshell.mixed-retry".into(),
                        version: 1,
                        run_id: snapshot.id(),
                        snapshot_sha256: *snapshot.fingerprint(),
                        targets: vec![MixedTargetRevision {
                            host_id: repair_host,
                            revision: after[repair_index].revision,
                        }],
                        confirm_unknown: false,
                        confirm_file_replay: false,
                    };
                    assert_eq!(
                        MixedTaskSnapshot::retry(
                            &snapshot,
                            &after,
                            &confirm_without_replay,
                            "operator".into(),
                            1_300,
                        ),
                        Err(TaskError::UnsafeRetry)
                    );
                    let mut confirm_with_replay = confirm_without_replay;
                    confirm_with_replay.confirm_file_replay = true;
                    let retried = MixedTaskSnapshot::retry(
                        &snapshot,
                        &after,
                        &confirm_with_replay,
                        "operator".into(),
                        1_300,
                    )
                    .unwrap();
                    assert_eq!(retried.targets().targets().len(), 1);
                    assert_eq!(retried.targets().targets()[0].id, repair_host);
                }

                // 2) Restart recovery when child upload succeeded before FinishFileRepair committed.
                {
                    let mut rows = repository.rows.lock().unwrap();
                    let row = &mut rows[repair_index];
                    row.revision += 1;
                    row.state = MixedTaskState::Running;
                    row.next_step = 0;
                    row.reason = None;
                    row.steps[0].state = MixedTaskState::Running;
                    row.updated_at_ms = 1_400;
                }
                clock.0.store(1_500, Ordering::Release);
                runner.recover(snapshot.id()).await.unwrap();
                let recovered = repository.rows.lock().unwrap().clone();
                assert_eq!(
                    recovered[0].rollout.as_ref().unwrap().reason,
                    Some(rollout_stop)
                );
                if final_step {
                    assert_eq!(recovered[repair_index].state, MixedTaskState::Succeeded);
                    assert_eq!(recovered[repair_index].reason, None);
                } else {
                    assert_eq!(recovered[repair_index].state, expected_state);
                    assert_eq!(recovered[repair_index].reason, Some(expected_reason));
                }
                MixedResultDocument::from_rows(snapshot.clone(), recovered, 1_600).unwrap();

                // 3) cancel_pending on a legacy leftover Pending row preserves parent terminal stop reason.
                if !final_step {
                    {
                        let mut rows = repository.rows.lock().unwrap();
                        let row = &mut rows[repair_index];
                        row.revision += 1;
                        row.state = MixedTaskState::Pending;
                        row.reason = None;
                        row.updated_at_ms = 1_700;
                    }
                    clock.0.store(1_800, Ordering::Release);
                    runner.cancel_pending(snapshot.id()).await.unwrap();
                    let cancelled = repository.rows.lock().unwrap().clone();
                    assert_eq!(
                        cancelled[0].rollout.as_ref().unwrap().reason,
                        Some(rollout_stop)
                    );
                    assert_eq!(cancelled[repair_index].state, expected_state);
                    assert_eq!(cancelled[repair_index].reason, Some(expected_reason));
                    MixedResultDocument::from_rows(snapshot.clone(), cancelled, 1_900).unwrap();
                }
            }
        }
    }

    #[derive(Debug)]
    struct DelayedLoadMixedRepo {
        inner: Arc<MemoryMixedRepo>,
        load_delay: Duration,
        load_calls: std::sync::atomic::AtomicUsize,
    }

    #[async_trait]
    impl MixedTaskRepository for DelayedLoadMixedRepo {
        async fn create_mixed_task(
            &self,
            snapshot: &MixedTaskSnapshot,
        ) -> Result<(), TaskRepositoryError> {
            self.inner.create_mixed_task(snapshot).await
        }
        async fn list_mixed_tasks(
            &self,
            after: Option<TaskRunId>,
            limit: usize,
        ) -> Result<Vec<MixedRunSummary>, TaskRepositoryError> {
            self.inner.list_mixed_tasks(after, limit).await
        }
        async fn load_mixed_task(
            &self,
            id: TaskRunId,
        ) -> Result<Option<(MixedTaskSnapshot, Vec<MixedTargetRun>)>, TaskRepositoryError> {
            // Call 0 is `runner.run` before rollout Start sets `deadline_ms`;
            // Call 1 is the batch loop `load_mixed_task` inside `run_rollout`.
            if self.load_calls.fetch_add(1, Ordering::AcqRel) == 1 {
                tokio::time::sleep(self.load_delay).await;
            }
            self.inner.load_mixed_task(id).await
        }
        async fn load_mixed_page(
            &self,
            id: TaskRunId,
            after: Option<HostId>,
            limit: usize,
        ) -> Result<Option<MixedPageData>, TaskRepositoryError> {
            self.inner.load_mixed_page(id, after, limit).await
        }
        async fn load_mixed_target(
            &self,
            id: TaskRunId,
            host: HostId,
        ) -> Result<Option<(MixedTaskSnapshot, MixedTargetRun)>, TaskRepositoryError> {
            self.inner.load_mixed_target(id, host).await
        }
        async fn commit_mixed_target(
            &self,
            patch: &MixedTargetPatch,
        ) -> Result<u64, TaskRepositoryError> {
            self.inner.commit_mixed_target(patch).await
        }
    }

    #[derive(Debug)]
    struct CancelObservingCommandConnection {
        executed_count: Arc<std::sync::atomic::AtomicUsize>,
        completed_count: Arc<std::sync::atomic::AtomicUsize>,
        closed_count: Arc<std::sync::atomic::AtomicUsize>,
    }

    #[async_trait]
    impl TaskConnection for CancelObservingCommandConnection {
        async fn execute(
            &mut self,
            _: usize,
            _: &str,
            cancel: TaskCancellation,
        ) -> Result<u32, TaskStopReason> {
            self.executed_count.fetch_add(1, Ordering::AcqRel);
            tokio::select! {
                reason = cancel.cancelled() => Err(reason),
                _ = tokio::time::sleep(Duration::from_secs(2)) => {
                    self.completed_count.fetch_add(1, Ordering::AcqRel);
                    Ok(0)
                }
            }
        }
        async fn close(&mut self) {
            self.closed_count.fetch_add(1, Ordering::AcqRel);
        }
    }

    #[derive(Debug)]
    struct CancelObservingCommandExecutor {
        executed_count: Arc<std::sync::atomic::AtomicUsize>,
        completed_count: Arc<std::sync::atomic::AtomicUsize>,
        closed_count: Arc<std::sync::atomic::AtomicUsize>,
    }

    #[async_trait]
    impl TaskExecutor for CancelObservingCommandExecutor {
        async fn connect(
            &self,
            _: TaskSnapshot,
            _: HostId,
            _: TaskCancellation,
        ) -> Result<Box<dyn TaskConnection>, TaskStopReason> {
            Ok(Box::new(CancelObservingCommandConnection {
                executed_count: Arc::clone(&self.executed_count),
                completed_count: Arc::clone(&self.completed_count),
                closed_count: Arc::clone(&self.closed_count),
            }))
        }
    }

    #[tokio::test]
    async fn rollout_total_timeout_accounts_for_repository_load_latency() {
        let base = crate::tasks::tests::fixture(1).unwrap();
        let host0 = base.targets().targets()[0].id;
        let mut command = base.definition().clone();
        command.policy.concurrency = 1;
        command.policy.queue_timeout_ms = 5_000;
        command.policy.connect_timeout_ms = 5_000;
        command.policy.step_timeout_ms = 5_000;
        command.policy.total_timeout_ms = 5_000;

        let clock = Arc::new(SystemTaskClock::new().unwrap());
        let created = clock.now_ms().unwrap();
        let policy = MixedRolloutPolicy {
            batch_size: 1,
            canary_count: 0,
            ..Default::default()
        };
        let snapshot = MixedTaskSnapshot::new(
            MixedTaskDefinition {
                name: "delayed-load-timeout".into(),
                steps: vec![MixedTaskAction::Command {
                    definition: command,
                }],
                policy: MixedTaskPolicy {
                    concurrency: 1,
                    queue_timeout_ms: 5_000,
                    total_timeout_ms: 400,
                    rollout: Some(policy),
                },
            },
            base.targets().clone(),
            "operator".into(),
            created,
        )
        .unwrap();
        let inner = Arc::new(MemoryMixedRepo {
            snapshot: snapshot.clone(),
            rows: Mutex::new(vec![MixedTargetRun::initial(&snapshot, host0).unwrap()]),
        });
        let repository = Arc::new(DelayedLoadMixedRepo {
            inner: inner.clone(),
            load_delay: Duration::from_millis(220),
            load_calls: std::sync::atomic::AtomicUsize::new(0),
        });
        let executed_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let completed_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let closed_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let runner = MixedTaskRunner::new(
            repository,
            MixedTaskExecutors {
                command: Arc::new(CancelObservingCommandExecutor {
                    executed_count: executed_count.clone(),
                    completed_count: completed_count.clone(),
                    closed_count: closed_count.clone(),
                }),
                upload: Arc::new(MockUploadExecutor {
                    uncertain_host: host0,
                    uploads_started: Mutex::new(Vec::new()),
                    content: UploadContent {
                        size: 0,
                        sha256: Sha256::digest([]).into(),
                    },
                }),
                download: Arc::new(UnusedDownloadExecutor),
            },
            TaskResourceBudget::new(TaskResourceLimits::default()).unwrap(),
            clock,
        );

        let started = std::time::Instant::now();
        runner
            .run(snapshot.id(), true, TaskCancellation::detached())
            .await
            .unwrap();
        let elapsed = started.elapsed();

        assert_eq!(
            executed_count.load(Ordering::Acquire),
            1,
            "command step must start running during remaining rollout budget"
        );
        assert_eq!(
            completed_count.load(Ordering::Acquire),
            0,
            "running command must be cancelled before completing its 2s sleep"
        );
        assert_eq!(
            closed_count.load(Ordering::Acquire),
            1,
            "cancelled worker must close its command connection"
        );
        // Without recomputing remaining time after the 220ms load, the 400ms timer would fire at ~620ms.
        assert!(
            elapsed < Duration::from_millis(550),
            "rollout timer added repository load latency onto total_timeout_ms: {elapsed:?}"
        );
        let rows = inner.rows.lock().unwrap().clone();
        assert_eq!(
            rows[0].rollout.as_ref().unwrap().reason,
            Some(MixedRolloutStop::TotalTimeout)
        );
    }

    #[tokio::test]
    async fn rollout_total_timeout_stops_immediately_when_repository_load_exceeds_deadline() {
        let base = crate::tasks::tests::fixture(1).unwrap();
        let host0 = base.targets().targets()[0].id;
        let mut command = base.definition().clone();
        command.policy.concurrency = 1;
        command.policy.queue_timeout_ms = 5_000;
        command.policy.connect_timeout_ms = 5_000;
        command.policy.step_timeout_ms = 5_000;
        command.policy.total_timeout_ms = 5_000;

        let clock = Arc::new(SystemTaskClock::new().unwrap());
        let created = clock.now_ms().unwrap();
        let policy = MixedRolloutPolicy {
            batch_size: 1,
            canary_count: 0,
            batch_delay_ms: 5_000,
            ..Default::default()
        };
        let snapshot = MixedTaskSnapshot::new(
            MixedTaskDefinition {
                name: "delayed-load-expired".into(),
                steps: vec![MixedTaskAction::Command {
                    definition: command,
                }],
                policy: MixedTaskPolicy {
                    concurrency: 1,
                    queue_timeout_ms: 5_000,
                    total_timeout_ms: 100,
                    rollout: Some(policy),
                },
            },
            base.targets().clone(),
            "operator".into(),
            created,
        )
        .unwrap();
        let inner = Arc::new(MemoryMixedRepo {
            snapshot: snapshot.clone(),
            rows: Mutex::new(vec![MixedTargetRun::initial(&snapshot, host0).unwrap()]),
        });
        let repository = Arc::new(DelayedLoadMixedRepo {
            inner: inner.clone(),
            load_delay: Duration::from_millis(180),
            load_calls: std::sync::atomic::AtomicUsize::new(0),
        });
        let executed_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let completed_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let closed_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let runner = MixedTaskRunner::new(
            repository,
            MixedTaskExecutors {
                command: Arc::new(CancelObservingCommandExecutor {
                    executed_count: executed_count.clone(),
                    completed_count: completed_count.clone(),
                    closed_count: closed_count.clone(),
                }),
                upload: Arc::new(MockUploadExecutor {
                    uncertain_host: host0,
                    uploads_started: Mutex::new(Vec::new()),
                    content: UploadContent {
                        size: 0,
                        sha256: Sha256::digest([]).into(),
                    },
                }),
                download: Arc::new(UnusedDownloadExecutor),
            },
            TaskResourceBudget::new(TaskResourceLimits::default()).unwrap(),
            clock,
        );

        let started = std::time::Instant::now();
        runner
            .run(snapshot.id(), true, TaskCancellation::detached())
            .await
            .unwrap();
        let elapsed = started.elapsed();

        assert_eq!(
            executed_count.load(Ordering::Acquire),
            0,
            "targets must not be dispatched after repository load exceeds rollout deadline"
        );
        assert!(
            elapsed < Duration::from_millis(350),
            "expired rollout must stop immediately without sleeping: {elapsed:?}"
        );
        let rows = inner.rows.lock().unwrap().clone();
        assert_eq!(rows[0].state, MixedTaskState::TimedOut);
        assert_eq!(rows[0].reason, Some(MixedStopReason::TotalTimeout));
        assert_eq!(
            rows[0].rollout.as_ref().unwrap().reason,
            Some(MixedRolloutStop::TotalTimeout)
        );
    }

    #[derive(Debug)]
    struct MidBatchDelayedLoadRepo {
        inner: Arc<MemoryMixedRepo>,
        load_delay: Duration,
        fast_finished: Arc<std::sync::atomic::AtomicBool>,
        slow_finished: Arc<std::sync::atomic::AtomicBool>,
        mid_batch_loads: Arc<std::sync::atomic::AtomicUsize>,
    }

    #[async_trait]
    impl MixedTaskRepository for MidBatchDelayedLoadRepo {
        async fn create_mixed_task(
            &self,
            snapshot: &MixedTaskSnapshot,
        ) -> Result<(), TaskRepositoryError> {
            self.inner.create_mixed_task(snapshot).await
        }
        async fn list_mixed_tasks(
            &self,
            after: Option<TaskRunId>,
            limit: usize,
        ) -> Result<Vec<MixedRunSummary>, TaskRepositoryError> {
            self.inner.list_mixed_tasks(after, limit).await
        }
        async fn load_mixed_task(
            &self,
            id: TaskRunId,
        ) -> Result<Option<(MixedTaskSnapshot, Vec<MixedTargetRun>)>, TaskRepositoryError> {
            if self.fast_finished.load(Ordering::Acquire)
                && !self.slow_finished.load(Ordering::Acquire)
            {
                self.mid_batch_loads.fetch_add(1, Ordering::AcqRel);
                tokio::time::sleep(self.load_delay).await;
            }
            self.inner.load_mixed_task(id).await
        }
        async fn load_mixed_page(
            &self,
            id: TaskRunId,
            after: Option<HostId>,
            limit: usize,
        ) -> Result<Option<MixedPageData>, TaskRepositoryError> {
            self.inner.load_mixed_page(id, after, limit).await
        }
        async fn load_mixed_target(
            &self,
            id: TaskRunId,
            host: HostId,
        ) -> Result<Option<(MixedTaskSnapshot, MixedTargetRun)>, TaskRepositoryError> {
            self.inner.load_mixed_target(id, host).await
        }
        async fn commit_mixed_target(
            &self,
            patch: &MixedTargetPatch,
        ) -> Result<u64, TaskRepositoryError> {
            self.inner.commit_mixed_target(patch).await
        }
    }

    #[derive(Debug)]
    struct FastSlowCommandConnection {
        is_fast: bool,
        fast_finished: Arc<std::sync::atomic::AtomicBool>,
        slow_finished: Arc<std::sync::atomic::AtomicBool>,
        slow_completed: Arc<std::sync::atomic::AtomicUsize>,
    }

    #[async_trait]
    impl TaskConnection for FastSlowCommandConnection {
        async fn execute(
            &mut self,
            _: usize,
            _: &str,
            cancel: TaskCancellation,
        ) -> Result<u32, TaskStopReason> {
            if self.is_fast {
                tokio::time::sleep(Duration::from_millis(40)).await;
                self.fast_finished.store(true, Ordering::Release);
                Ok(0)
            } else {
                let result = tokio::select! {
                    reason = cancel.cancelled() => Err(reason),
                    _ = tokio::time::sleep(Duration::from_millis(600)) => {
                        self.slow_completed.fetch_add(1, Ordering::AcqRel);
                        Ok(0)
                    }
                };
                self.slow_finished.store(true, Ordering::Release);
                result
            }
        }
        async fn close(&mut self) {
            if !self.is_fast {
                self.slow_finished.store(true, Ordering::Release);
            }
        }
    }

    #[derive(Debug)]
    struct FastSlowCommandExecutor {
        fast_host: HostId,
        fast_finished: Arc<std::sync::atomic::AtomicBool>,
        slow_finished: Arc<std::sync::atomic::AtomicBool>,
        slow_completed: Arc<std::sync::atomic::AtomicUsize>,
    }

    #[async_trait]
    impl TaskExecutor for FastSlowCommandExecutor {
        async fn connect(
            &self,
            _: TaskSnapshot,
            host: HostId,
            _: TaskCancellation,
        ) -> Result<Box<dyn TaskConnection>, TaskStopReason> {
            Ok(Box::new(FastSlowCommandConnection {
                is_fast: host == self.fast_host,
                fast_finished: Arc::clone(&self.fast_finished),
                slow_finished: Arc::clone(&self.slow_finished),
                slow_completed: Arc::clone(&self.slow_completed),
            }))
        }
    }

    #[tokio::test]
    async fn rollout_total_timeout_cancels_inflight_sibling_during_mid_batch_repository_load() {
        for failure_limit in [None, Some(2)] {
            let base = crate::tasks::tests::fixture(2).unwrap();
            let host0 = base.targets().targets()[0].id;
            let host1 = base.targets().targets()[1].id;
            let mut command = base.definition().clone();
            command.policy.concurrency = 1;
            command.policy.queue_timeout_ms = 5_000;
            command.policy.connect_timeout_ms = 5_000;
            command.policy.step_timeout_ms = 5_000;
            command.policy.total_timeout_ms = 5_000;

            let clock = Arc::new(SystemTaskClock::new().unwrap());
            let created = clock.now_ms().unwrap();
            let policy = MixedRolloutPolicy {
                batch_size: 2,
                canary_count: 0,
                failure_limit,
                ..Default::default()
            };
            let snapshot = MixedTaskSnapshot::new(
                MixedTaskDefinition {
                    name: "mid-batch-load-timeout".into(),
                    steps: vec![MixedTaskAction::Command {
                        definition: command,
                    }],
                    policy: MixedTaskPolicy {
                        concurrency: 2,
                        queue_timeout_ms: 5_000,
                        total_timeout_ms: 250,
                        rollout: Some(policy),
                    },
                },
                base.targets().clone(),
                "operator".into(),
                created,
            )
            .unwrap();
            let inner = Arc::new(MemoryMixedRepo {
                snapshot: snapshot.clone(),
                rows: Mutex::new(vec![
                    MixedTargetRun::initial(&snapshot, host0).unwrap(),
                    MixedTargetRun::initial(&snapshot, host1).unwrap(),
                ]),
            });
            let fast_finished = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let slow_finished = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let slow_completed = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let mid_batch_loads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let repository = Arc::new(MidBatchDelayedLoadRepo {
                inner: inner.clone(),
                load_delay: Duration::from_millis(800),
                fast_finished: fast_finished.clone(),
                slow_finished: slow_finished.clone(),
                mid_batch_loads: mid_batch_loads.clone(),
            });
            let runner = MixedTaskRunner::new(
                repository,
                MixedTaskExecutors {
                    command: Arc::new(FastSlowCommandExecutor {
                        fast_host: host0,
                        fast_finished: fast_finished.clone(),
                        slow_finished: slow_finished.clone(),
                        slow_completed: slow_completed.clone(),
                    }),
                    upload: Arc::new(MockUploadExecutor {
                        uncertain_host: host0,
                        uploads_started: Mutex::new(Vec::new()),
                        content: UploadContent {
                            size: 0,
                            sha256: Sha256::digest([]).into(),
                        },
                    }),
                    download: Arc::new(UnusedDownloadExecutor),
                },
                TaskResourceBudget::new(TaskResourceLimits::default()).unwrap(),
                clock,
            );

            let started = std::time::Instant::now();
            runner
                .run(snapshot.id(), true, TaskCancellation::detached())
                .await
                .unwrap();
            let elapsed = started.elapsed();

            assert_eq!(
                slow_completed.load(Ordering::Acquire),
                0,
                "slow sibling must be cancelled before completing (failure_limit={failure_limit:?})"
            );
            assert!(
                elapsed < Duration::from_millis(500),
                "total timeout stalled behind mid-batch load (failure_limit={failure_limit:?}): {elapsed:?}"
            );
            if failure_limit.is_none() {
                assert_eq!(
                    mid_batch_loads.load(Ordering::Acquire),
                    0,
                    "mid-batch load must be skipped when failure_limit is unset"
                );
            } else {
                assert_eq!(
                    mid_batch_loads.load(Ordering::Acquire),
                    1,
                    "mid-batch load should run once when failure_limit is enabled"
                );
            }
            let rows = inner.rows.lock().unwrap().clone();
            assert_eq!(rows[0].state, MixedTaskState::Succeeded);
            assert_eq!(
                rows[0].rollout.as_ref().unwrap().reason,
                Some(MixedRolloutStop::TotalTimeout)
            );
        }
    }

    #[derive(Debug)]
    struct FailOnTargetStopRepo {
        inner: Arc<MemoryMixedRepo>,
        target_stops: std::sync::atomic::AtomicUsize,
        fail_on_stop: Mutex<Option<usize>>,
    }

    #[async_trait]
    impl MixedTaskRepository for FailOnTargetStopRepo {
        async fn create_mixed_task(
            &self,
            snapshot: &MixedTaskSnapshot,
        ) -> Result<(), TaskRepositoryError> {
            self.inner.create_mixed_task(snapshot).await
        }
        async fn list_mixed_tasks(
            &self,
            after: Option<TaskRunId>,
            limit: usize,
        ) -> Result<Vec<MixedRunSummary>, TaskRepositoryError> {
            self.inner.list_mixed_tasks(after, limit).await
        }
        async fn load_mixed_task(
            &self,
            id: TaskRunId,
        ) -> Result<Option<(MixedTaskSnapshot, Vec<MixedTargetRun>)>, TaskRepositoryError> {
            self.inner.load_mixed_task(id).await
        }
        async fn load_mixed_page(
            &self,
            id: TaskRunId,
            after: Option<HostId>,
            limit: usize,
        ) -> Result<Option<MixedPageData>, TaskRepositoryError> {
            self.inner.load_mixed_page(id, after, limit).await
        }
        async fn load_mixed_target(
            &self,
            id: TaskRunId,
            host: HostId,
        ) -> Result<Option<(MixedTaskSnapshot, MixedTargetRun)>, TaskRepositoryError> {
            self.inner.load_mixed_target(id, host).await
        }
        async fn commit_mixed_target(
            &self,
            patch: &MixedTargetPatch,
        ) -> Result<u64, TaskRepositoryError> {
            if patch.before().state == MixedTaskState::Pending
                && patch.after().state == MixedTaskState::Cancelled
            {
                let stop_index = self.target_stops.fetch_add(1, Ordering::AcqRel);
                if *self.fail_on_stop.lock().unwrap() == Some(stop_index) {
                    return Err(TaskRepositoryError::Unavailable);
                }
            }
            self.inner.commit_mixed_target(patch).await
        }
    }

    #[tokio::test]
    async fn interrupted_cancellation_preserves_parent_stop_and_blocks_restart_after_recovery() {
        #[derive(Clone, Copy, Debug)]
        enum CancelScenario {
            ActiveRun,
            IdleReady,
            IdleRestarted,
        }

        for scenario in [
            CancelScenario::ActiveRun,
            CancelScenario::IdleReady,
            CancelScenario::IdleRestarted,
        ] {
            let base = crate::tasks::tests::fixture(2).unwrap();
            let host0 = base.targets().targets()[0].id;
            let host1 = base.targets().targets()[1].id;
            let mut command = base.definition().clone();
            command.policy.concurrency = 1;
            let clock = Arc::new(SystemTaskClock::new().unwrap());
            let created = clock.now_ms().unwrap();
            let snapshot = MixedTaskSnapshot::new(
                MixedTaskDefinition {
                    name: format!("r9-cancel-{scenario:?}"),
                    steps: vec![MixedTaskAction::Command {
                        definition: command,
                    }],
                    policy: MixedTaskPolicy {
                        concurrency: 1,
                        queue_timeout_ms: 5_000,
                        total_timeout_ms: 60_000,
                        rollout: Some(MixedRolloutPolicy {
                            batch_size: 2,
                            canary_count: 0,
                            ..Default::default()
                        }),
                    },
                },
                base.targets().clone(),
                "operator".into(),
                created,
            )
            .unwrap();
            let inner = Arc::new(MemoryMixedRepo {
                snapshot: snapshot.clone(),
                rows: Mutex::new(vec![
                    MixedTargetRun::initial(&snapshot, host0).unwrap(),
                    MixedTargetRun::initial(&snapshot, host1).unwrap(),
                ]),
            });
            let repository = Arc::new(FailOnTargetStopRepo {
                inner: inner.clone(),
                target_stops: std::sync::atomic::AtomicUsize::new(0),
                fail_on_stop: Mutex::new(Some(1)),
            });
            let executed_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let completed_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let closed_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let runner = MixedTaskRunner::new(
                repository.clone(),
                MixedTaskExecutors {
                    command: Arc::new(CancelObservingCommandExecutor {
                        executed_count: executed_count.clone(),
                        completed_count: completed_count.clone(),
                        closed_count: closed_count.clone(),
                    }),
                    upload: Arc::new(MockUploadExecutor {
                        uncertain_host: host0,
                        uploads_started: Mutex::new(Vec::new()),
                        content: UploadContent {
                            size: 0,
                            sha256: Sha256::digest([]).into(),
                        },
                    }),
                    download: Arc::new(UnusedDownloadExecutor),
                },
                TaskResourceBudget::new(TaskResourceLimits::default()).unwrap(),
                clock.clone(),
            );

            let outcome = match scenario {
                CancelScenario::ActiveRun => {
                    let cancel = TaskCancellation::detached();
                    cancel.cancel(TaskStopReason::UserCancelled);
                    runner.run(snapshot.id(), true, cancel).await
                }
                CancelScenario::IdleReady => runner.cancel_pending(snapshot.id()).await,
                CancelScenario::IdleRestarted => {
                    runner
                        .rollout_action(&snapshot, MixedRolloutAction::Start { batch: 0 }, None)
                        .await
                        .unwrap();
                    runner.recover(snapshot.id()).await.unwrap();
                    assert_eq!(
                        inner.rows.lock().unwrap()[0]
                            .rollout
                            .as_ref()
                            .unwrap()
                            .reason,
                        Some(MixedRolloutStop::Restarted)
                    );
                    runner.cancel_pending(snapshot.id()).await
                }
            };
            assert_eq!(
                outcome,
                Err(TaskRepositoryError::Unavailable),
                "second target stop must fail under fault injection ({scenario:?})"
            );

            // Recovery after the interrupted cancellation must preserve UserCancelled,
            // close the remaining Pending target, and forbid any subsequent start.
            *repository.fail_on_stop.lock().unwrap() = None;
            runner.recover(snapshot.id()).await.unwrap();
            let rows = inner.rows.lock().unwrap().clone();
            let progress = rows[0].rollout.as_ref().unwrap();
            assert_eq!(progress.stage, MixedRolloutStage::Stopped);
            assert_eq!(progress.reason, Some(MixedRolloutStop::UserCancelled));
            for row in &rows {
                assert_eq!(row.state, MixedTaskState::Cancelled);
                assert_eq!(row.reason, Some(MixedStopReason::UserCancelled));
            }
            let now = clock.now_ms().unwrap();
            assert_eq!(
                preflight_mixed_rollout_start(&snapshot, &rows, now),
                Err(TaskRepositoryError::Conflict)
            );
            assert_eq!(
                runner
                    .run(snapshot.id(), true, TaskCancellation::detached())
                    .await,
                Err(TaskRepositoryError::Conflict)
            );
            assert_eq!(executed_count.load(Ordering::Acquire), 0);
            MixedResultDocument::from_rows(snapshot, rows, now).unwrap();
        }
    }

    #[derive(Debug)]
    struct PostBatchCancelMixedRepo {
        inner: Arc<MemoryMixedRepo>,
        cancel: TaskCancellation,
        trigger: PostBatchCancelPoint,
        fired: std::sync::atomic::AtomicBool,
    }

    #[derive(Clone, Copy, Debug)]
    enum PostBatchCancelPoint {
        DuringPostBatchLoad,
        DuringAdvanceCommit,
    }

    #[async_trait]
    impl MixedTaskRepository for PostBatchCancelMixedRepo {
        async fn create_mixed_task(
            &self,
            snapshot: &MixedTaskSnapshot,
        ) -> Result<(), TaskRepositoryError> {
            self.inner.create_mixed_task(snapshot).await
        }
        async fn list_mixed_tasks(
            &self,
            after: Option<TaskRunId>,
            limit: usize,
        ) -> Result<Vec<MixedRunSummary>, TaskRepositoryError> {
            self.inner.list_mixed_tasks(after, limit).await
        }
        async fn load_mixed_task(
            &self,
            id: TaskRunId,
        ) -> Result<Option<(MixedTaskSnapshot, Vec<MixedTargetRun>)>, TaskRepositoryError> {
            let loaded = self.inner.load_mixed_task(id).await?;
            if matches!(self.trigger, PostBatchCancelPoint::DuringPostBatchLoad)
                && let Some((_, rows)) = &loaded
                && rows
                    .first()
                    .is_some_and(|row| row.state == MixedTaskState::Succeeded)
                && !self.fired.swap(true, Ordering::AcqRel)
            {
                self.cancel.cancel(TaskStopReason::UserCancelled);
            }
            Ok(loaded)
        }
        async fn load_mixed_page(
            &self,
            id: TaskRunId,
            after: Option<HostId>,
            limit: usize,
        ) -> Result<Option<MixedPageData>, TaskRepositoryError> {
            self.inner.load_mixed_page(id, after, limit).await
        }
        async fn load_mixed_target(
            &self,
            id: TaskRunId,
            host: HostId,
        ) -> Result<Option<(MixedTaskSnapshot, MixedTargetRun)>, TaskRepositoryError> {
            self.inner.load_mixed_target(id, host).await
        }
        async fn commit_mixed_target(
            &self,
            patch: &MixedTargetPatch,
        ) -> Result<u64, TaskRepositoryError> {
            let revision = self.inner.commit_mixed_target(patch).await?;
            if matches!(self.trigger, PostBatchCancelPoint::DuringAdvanceCommit)
                && patch
                    .after()
                    .rollout
                    .as_ref()
                    .is_some_and(|p| p.stage == MixedRolloutStage::Paused)
                && !self.fired.swap(true, Ordering::AcqRel)
            {
                self.cancel.cancel(TaskStopReason::UserCancelled);
            }
            Ok(revision)
        }
    }

    #[tokio::test]
    async fn late_user_cancel_during_post_batch_load_or_advance_stops_rollout_instead_of_pausing() {
        for trigger in [
            PostBatchCancelPoint::DuringPostBatchLoad,
            PostBatchCancelPoint::DuringAdvanceCommit,
        ] {
            let base = crate::tasks::tests::fixture(2).unwrap();
            let host0 = base.targets().targets()[0].id;
            let host1 = base.targets().targets()[1].id;
            let mut command = base.definition().clone();
            command.policy.concurrency = 1;
            let clock = Arc::new(FixedClock(AtomicU64::new(1_000)));
            let snapshot = MixedTaskSnapshot::new(
                MixedTaskDefinition {
                    name: format!("late-cancel-{trigger:?}"),
                    steps: vec![MixedTaskAction::Command {
                        definition: command,
                    }],
                    policy: MixedTaskPolicy {
                        concurrency: 1,
                        queue_timeout_ms: 5_000,
                        total_timeout_ms: 60_000,
                        rollout: Some(MixedRolloutPolicy {
                            batch_size: 1,
                            canary_count: 1,
                            approve_after_canary: true,
                            ..Default::default()
                        }),
                    },
                },
                base.targets().clone(),
                "operator".into(),
                1_000,
            )
            .unwrap();
            let inner = Arc::new(MemoryMixedRepo {
                snapshot: snapshot.clone(),
                rows: Mutex::new(vec![
                    MixedTargetRun::initial(&snapshot, host0).unwrap(),
                    MixedTargetRun::initial(&snapshot, host1).unwrap(),
                ]),
            });
            let cancel = TaskCancellation::detached();
            let repository = Arc::new(PostBatchCancelMixedRepo {
                inner: inner.clone(),
                cancel: cancel.clone(),
                trigger,
                fired: std::sync::atomic::AtomicBool::new(false),
            });
            let commands = Arc::new(MockCommandExecutor {
                hosts: Mutex::new(Vec::new()),
                fail_hosts: Vec::new(),
            });
            let runner = MixedTaskRunner::new(
                repository.clone(),
                MixedTaskExecutors {
                    command: commands.clone(),
                    upload: Arc::new(MockUploadExecutor {
                        uncertain_host: host0,
                        uploads_started: Mutex::new(Vec::new()),
                        content: UploadContent {
                            size: 0,
                            sha256: Sha256::digest([]).into(),
                        },
                    }),
                    download: Arc::new(UnusedDownloadExecutor),
                },
                TaskResourceBudget::new(TaskResourceLimits::default()).unwrap(),
                clock,
            );

            runner.run(snapshot.id(), true, cancel).await.unwrap();
            assert!(repository.fired.load(Ordering::Acquire));
            let rows = inner.rows.lock().unwrap().clone();
            let progress = rows[0].rollout.as_ref().unwrap();
            assert_eq!(
                progress.stage,
                MixedRolloutStage::Stopped,
                "rollout must stop instead of entering Paused ({trigger:?})"
            );
            assert_eq!(progress.reason, Some(MixedRolloutStop::UserCancelled));
            assert_eq!(rows[0].state, MixedTaskState::Succeeded);
            assert_eq!(rows[1].state, MixedTaskState::Cancelled);
            assert_eq!(rows[1].reason, Some(MixedStopReason::UserCancelled));
            assert_eq!(*commands.hosts.lock().unwrap(), vec![host0]);
            assert_eq!(
                preflight_mixed_rollout_start(&snapshot, &rows, 1_500),
                Err(TaskRepositoryError::Conflict)
            );
            MixedResultDocument::from_rows(snapshot, rows, 1_500).unwrap();
        }
    }

    #[tokio::test]
    async fn interrupted_cancel_pending_after_finished_rollout_repair_persists_parent_stop() {
        let base = crate::tasks::tests::fixture(2).unwrap();
        let host0 = base.targets().targets()[0].id;
        let host1 = base.targets().targets()[1].id;
        let content = UploadContent {
            size: 0,
            sha256: Sha256::digest([]).into(),
        };
        let upload = BatchUploadDefinition {
            publication_policy: None,
            name: "upload".into(),
            local_source: std::env::temp_dir()
                .join("cshell-finished-repair-cancel")
                .to_string_lossy()
                .into_owned(),
            remote_destination: "/srv/app.bin".into(),
            size: content.size,
            sha256: content.sha256,
            concurrency: 1,
            queue_timeout_ms: 5_000,
            connect_timeout_ms: 5_000,
            transfer_timeout_ms: 5_000,
        };
        let mut command = base.definition().clone();
        command.policy.concurrency = 1;
        let policy = MixedRolloutPolicy {
            batch_size: 2,
            canary_count: 0,
            ..Default::default()
        };
        let snapshot = MixedTaskSnapshot::new(
            MixedTaskDefinition {
                name: "finished-repair-interrupted-cancel".into(),
                steps: vec![
                    MixedTaskAction::Upload { definition: upload },
                    MixedTaskAction::Command {
                        definition: command,
                    },
                ],
                policy: MixedTaskPolicy {
                    concurrency: 2,
                    queue_timeout_ms: 5_000,
                    total_timeout_ms: 60_000,
                    rollout: Some(policy.clone()),
                },
            },
            base.targets().clone(),
            "operator".into(),
            1_000,
        )
        .unwrap();
        let mut rows = vec![
            MixedTargetRun::initial(&snapshot, host0).unwrap(),
            MixedTargetRun::initial(&snapshot, host1).unwrap(),
        ];
        // Both targets ended Unknown on step 0 and the single-batch rollout reached Finished.
        let started = rows[0]
            .rollout
            .as_ref()
            .unwrap()
            .prepare(
                &policy,
                2,
                60_000,
                MixedRolloutAction::Start { batch: 0 },
                1_000,
            )
            .unwrap();
        let finished_progress = started
            .prepare(
                &policy,
                2,
                60_000,
                MixedRolloutAction::Advance { batch: 0 },
                1_100,
            )
            .unwrap();
        assert_eq!(finished_progress.stage, MixedRolloutStage::Finished);
        for row in &mut rows {
            row.revision = 2;
            row.state = MixedTaskState::Unknown;
            row.next_step = 0;
            row.reason = Some(MixedStopReason::ChildUnknown);
            row.updated_at_ms = 1_100;
            row.steps[0].state = MixedTaskState::Unknown;
            if let MixedReceipt::Upload { row: upload_row } = &mut row.steps[0].receipt {
                upload_row.revision = 5;
                upload_row.phase = UploadPhase::Unknown;
                upload_row.intent = UploadIntent::Publish;
                upload_row.temporary_owned = true;
                upload_row.verified = true;
                upload_row.reason = Some(UploadReason::Transport);
                upload_row.updated_at_ms = 1_100;
            }
        }
        rows[0].rollout = Some(finished_progress);
        rows[0].validate(&snapshot).unwrap();
        rows[1].validate(&snapshot).unwrap();

        let inner = Arc::new(MemoryMixedRepo {
            snapshot: snapshot.clone(),
            rows: Mutex::new(rows),
        });
        let repository = Arc::new(FailOnTargetStopRepo {
            inner: inner.clone(),
            target_stops: std::sync::atomic::AtomicUsize::new(0),
            fail_on_stop: Mutex::new(None),
        });
        let commands = Arc::new(MockCommandExecutor {
            hosts: Mutex::new(Vec::new()),
            fail_hosts: Vec::new(),
        });
        let clock = Arc::new(FixedClock(AtomicU64::new(1_200)));
        let runner = MixedTaskRunner::new(
            repository.clone(),
            MixedTaskExecutors {
                command: commands.clone(),
                upload: Arc::new(MockUploadExecutor {
                    uncertain_host: host0,
                    uploads_started: Mutex::new(Vec::new()),
                    content,
                }),
                download: Arc::new(UnusedDownloadExecutor),
            },
            TaskResourceBudget::new(TaskResourceLimits::default()).unwrap(),
            clock.clone(),
        );

        // Repair both targets so both return to Pending (next_step = 1) while rollout is Finished.
        for host in [host0, host1] {
            let rev = inner
                .rows
                .lock()
                .unwrap()
                .iter()
                .find(|r| r.host_id == host)
                .unwrap()
                .revision;
            runner
                .repair(
                    snapshot.id(),
                    host,
                    0,
                    rev,
                    MixedFileOperation::Adopt,
                    true,
                    TaskCancellation::detached(),
                )
                .await
                .unwrap();
        }
        {
            let after_repair = inner.rows.lock().unwrap().clone();
            assert_eq!(
                after_repair[0].rollout.as_ref().unwrap().stage,
                MixedRolloutStage::Finished
            );
            assert_eq!(after_repair[0].state, MixedTaskState::Pending);
            assert_eq!(after_repair[1].state, MixedTaskState::Pending);
        }

        // Fail the second target cancellation to simulate interruption mid-cancel_pending.
        *repository.fail_on_stop.lock().unwrap() = Some(1);
        clock.0.store(1_300, Ordering::Release);
        assert_eq!(
            runner.cancel_pending(snapshot.id()).await,
            Err(TaskRepositoryError::Unavailable)
        );

        // Recovery must see persisted parent Stopped(UserCancelled), close host1, and block restart.
        *repository.fail_on_stop.lock().unwrap() = None;
        clock.0.store(1_400, Ordering::Release);
        runner.recover(snapshot.id()).await.unwrap();
        let rows = inner.rows.lock().unwrap().clone();
        let progress = rows[0].rollout.as_ref().unwrap();
        assert_eq!(progress.stage, MixedRolloutStage::Stopped);
        assert_eq!(progress.reason, Some(MixedRolloutStop::UserCancelled));
        for row in &rows {
            assert_eq!(row.state, MixedTaskState::Cancelled);
            assert_eq!(row.reason, Some(MixedStopReason::UserCancelled));
        }
        assert_eq!(
            preflight_mixed_rollout_start(&snapshot, &rows, 1_500),
            Err(TaskRepositoryError::Conflict)
        );
        assert_eq!(
            runner
                .run(snapshot.id(), true, TaskCancellation::detached())
                .await,
            Err(TaskRepositoryError::Conflict)
        );
        assert!(commands.hosts.lock().unwrap().is_empty());
        MixedResultDocument::from_rows(snapshot, rows, 1_500).unwrap();
    }
}
