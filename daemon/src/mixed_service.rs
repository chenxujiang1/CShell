//! Internal mixed-task service; client IPC/UI exposure is a separate integration.
use crate::{
    ProfileIpcService, download_executor::SshDownloadExecutor, upload_executor::SshUploadExecutor,
};
use cshell_application::*;
use cshell_domain::{HostId, TaskRunId};
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
};
#[derive(Debug)]
struct Repository(Arc<ProfileIpcService>);
#[async_trait::async_trait]
impl MixedTaskRepository for Repository {
    async fn list_mixed_tasks(
        &self,
        after: Option<TaskRunId>,
        limit: usize,
    ) -> Result<Vec<MixedRunSummary>, TaskRepositoryError> {
        self.0
            .service
            .repository()
            .list_mixed_tasks(after, limit)
            .await
    }
    async fn load_mixed_page(
        &self,
        id: TaskRunId,
        after: Option<HostId>,
        limit: usize,
    ) -> Result<Option<MixedPageData>, TaskRepositoryError> {
        self.0
            .service
            .repository()
            .load_mixed_page(id, after, limit)
            .await
    }
    async fn create_mixed_task(
        &self,
        snapshot: &MixedTaskSnapshot,
    ) -> Result<(), TaskRepositoryError> {
        self.0
            .service
            .repository()
            .create_mixed_task(snapshot)
            .await
    }
    async fn load_mixed_task(
        &self,
        id: TaskRunId,
    ) -> Result<Option<(MixedTaskSnapshot, Vec<MixedTargetRun>)>, TaskRepositoryError> {
        self.0.service.repository().load_mixed_task(id).await
    }
    async fn load_mixed_target(
        &self,
        id: TaskRunId,
        host: HostId,
    ) -> Result<Option<(MixedTaskSnapshot, MixedTargetRun)>, TaskRepositoryError> {
        self.0
            .service
            .repository()
            .load_mixed_target(id, host)
            .await
    }
    async fn commit_mixed_target(
        &self,
        patch: &MixedTargetPatch,
    ) -> Result<u64, TaskRepositoryError> {
        self.0.service.repository().commit_mixed_target(patch).await
    }
}
#[derive(Clone, Debug)]
pub struct MixedTaskService(Arc<Inner>);
#[derive(Debug, thiserror::Error)]
pub enum MixedRetryError {
    #[error(transparent)]
    Storage(#[from] TaskRepositoryError),
    #[error(transparent)]
    Plan(#[from] TaskError),
}
#[derive(Debug)]
struct Inner {
    repository: Arc<dyn MixedTaskRepository>,
    runner: MixedTaskRunner,
    active: Mutex<BTreeMap<TaskRunId, TaskCancellation>>,
    operations: tokio::sync::Mutex<()>,
    repairs: Mutex<BTreeMap<TaskRunId, MixedRepairJob>>,
}
struct ActiveRun {
    inner: Arc<Inner>,
    id: TaskRunId,
}

impl Drop for ActiveRun {
    fn drop(&mut self) {
        let mut active = self
            .inner
            .active
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut repairs = self
            .inner
            .repairs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(job) = repairs.get_mut(&self.id)
            && job.status == FileRecoveryStatus::Running
        {
            job.status = FileRecoveryStatus::Failed;
            job.error = Some(MixedRepairError::Unavailable);
        }
        active.remove(&self.id);
    }
}

impl MixedTaskService {
    pub async fn repair_document(
        &self,
        id: TaskRunId,
    ) -> Result<MixedRepairDocument, TaskRepositoryError> {
        if self
            .0
            .repository
            .load_mixed_page(id, None, 1)
            .await?
            .is_none()
        {
            return Err(TaskRepositoryError::Missing);
        }
        let active = self
            .0
            .active
            .lock()
            .map_err(|_| TaskRepositoryError::Unavailable)?;
        let repairs = self
            .0
            .repairs
            .lock()
            .map_err(|_| TaskRepositoryError::Unavailable)?;
        let document = MixedRepairDocument {
            format: "cshell.mixed-file-repair".into(),
            version: 1,
            run_id: id,
            active: active.contains_key(&id),
            job: repairs.get(&id).cloned(),
        };
        document
            .validate()
            .map_err(|_| TaskRepositoryError::Corrupt)?;
        Ok(document)
    }
    pub async fn repair(
        &self,
        id: TaskRunId,
        host: HostId,
        step: usize,
        revision: u64,
        operation: MixedFileOperation,
        confirmed: bool,
    ) -> Result<(), TaskRepositoryError> {
        if revision == 0 || operation != MixedFileOperation::Probe && !confirmed {
            return Err(TaskRepositoryError::Conflict);
        }
        let _operation = self.0.operations.lock().await;
        let (snapshot, rows) = self.inspect(id).await?;
        let row = rows
            .iter()
            .find(|row| row.host_id == host)
            .ok_or(TaskRepositoryError::Missing)?;
        if row.revision != revision || !row.file_repair_allowed(step, operation) {
            return Err(TaskRepositoryError::Conflict);
        }
        if operation == MixedFileOperation::Adopt {
            let job = self
                .0
                .repairs
                .lock()
                .map_err(|_| TaskRepositoryError::Unavailable)?
                .get(&id)
                .cloned();
            let document = MixedRepairDocument {
                format: "cshell.mixed-file-repair".into(),
                version: 1,
                run_id: id,
                active: false,
                job,
            };
            if !document.matching_destination(&snapshot, row, step) {
                return Err(TaskRepositoryError::Conflict);
            }
        }
        let mut active = self
            .0
            .active
            .lock()
            .map_err(|_| TaskRepositoryError::Unavailable)?;
        if active.contains_key(&id) || active.len() >= 64 {
            return Err(TaskRepositoryError::Conflict);
        }
        let mut repairs = self
            .0
            .repairs
            .lock()
            .map_err(|_| TaskRepositoryError::Unavailable)?;
        if repairs.len() >= 64 && !repairs.contains_key(&id) {
            let old = repairs
                .iter()
                .find(|(run, job)| {
                    !active.contains_key(*run) && job.status != FileRecoveryStatus::Running
                })
                .map(|(run, _)| *run);
            if let Some(old) = old {
                repairs.remove(&old);
            } else {
                return Err(TaskRepositoryError::Conflict);
            }
        }
        let child = snapshot
            .child(host, step)
            .map_err(|_| TaskRepositoryError::Corrupt)?;
        let child_revision = row.steps[step]
            .receipt
            .file_revision()
            .ok_or(TaskRepositoryError::Conflict)?;
        let cancel = TaskCancellation::detached();
        active.insert(id, cancel.clone());
        repairs.insert(
            id,
            MixedRepairJob {
                host_id: host,
                step,
                parent_revision: revision,
                child_id: child.id(),
                child_revision,
                operation,
                status: FileRecoveryStatus::Running,
                probe: None,
                result_revision: None,
                error: None,
            },
        );
        let worker = ActiveRun {
            inner: self.0.clone(),
            id,
        };
        tokio::spawn(async move {
            let _guard = worker;
            let inner = &_guard.inner;
            let result = inner
                .runner
                .repair(id, host, step, revision, operation, true, cancel.clone())
                .await;
            let result_revision = inner
                .repository
                .load_mixed_target(id, host)
                .await
                .ok()
                .flatten()
                .map(|(_, row)| row.revision);
            if let Ok(mut repairs) = inner.repairs.lock()
                && let Some(job) = repairs.get_mut(&id)
            {
                job.result_revision = result_revision;
                match result {
                    Ok(probe) if result_revision.is_some() => {
                        job.status = FileRecoveryStatus::Completed;
                        job.probe = probe;
                    }
                    result => {
                        job.status = FileRecoveryStatus::Failed;
                        job.error = Some(if cancel.reason().is_some() {
                            MixedRepairError::Cancelled
                        } else {
                            match result {
                                Err(
                                    TaskRepositoryError::Conflict | TaskRepositoryError::Missing,
                                ) => MixedRepairError::Conflict,
                                Err(TaskRepositoryError::Corrupt) => MixedRepairError::Corrupt,
                                _ => MixedRepairError::Unavailable,
                            }
                        });
                    }
                }
            }
        });
        Ok(())
    }
    pub async fn list(
        &self,
        after: Option<TaskRunId>,
        limit: usize,
    ) -> Result<Vec<MixedRunSummary>, TaskRepositoryError> {
        self.0.repository.list_mixed_tasks(after, limit).await
    }
    pub async fn page(
        &self,
        id: TaskRunId,
        after: Option<HostId>,
        limit: usize,
    ) -> Result<MixedStatusPage, TaskRepositoryError> {
        let _operation = self.0.operations.lock().await;
        let mut data = self
            .0
            .repository
            .load_mixed_page(id, after, limit)
            .await?
            .ok_or(TaskRepositoryError::Missing)?;
        let orphan_control =
            if !self.is_active(id)? && data.snapshot.definition().policy.rollout.is_some() {
                self.0
                    .repository
                    .load_mixed_target(id, data.snapshot.targets().targets()[0].id)
                    .await?
                    .is_some_and(|(_, row)| {
                        row.rollout
                            .as_ref()
                            .is_some_and(|progress| progress.stage == MixedRolloutStage::Running)
                    })
            } else {
                false
            };
        if !self.is_active(id)?
            && (data.counts[MixedTaskState::Running.code() as usize] > 0 || orphan_control)
        {
            self.0.runner.recover(id).await?;
            data = self
                .0
                .repository
                .load_mixed_page(id, after, limit)
                .await?
                .ok_or(TaskRepositoryError::Missing)?;
        }
        MixedStatusPage::from_data(data, self.is_active(id)?)
            .map_err(|_| TaskRepositoryError::Corrupt)
    }
    pub async fn target(
        &self,
        id: TaskRunId,
        host: HostId,
    ) -> Result<(MixedTaskSnapshot, MixedTargetRun), TaskRepositoryError> {
        self.0
            .repository
            .load_mixed_target(id, host)
            .await?
            .ok_or(TaskRepositoryError::Missing)
    }
    pub fn new(
        profiles: Arc<ProfileIpcService>,
        command: Arc<dyn TaskExecutor>,
        budget: TaskResourceBudget,
    ) -> Result<Self, TaskError> {
        let repository: Arc<dyn MixedTaskRepository> = Arc::new(Repository(profiles.clone()));
        let executors = MixedTaskExecutors {
            command,
            upload: Arc::new(SshUploadExecutor(profiles.clone())),
            download: Arc::new(SshDownloadExecutor(profiles)),
        };
        let runner = MixedTaskRunner::new(
            repository.clone(),
            executors,
            budget,
            Arc::new(SystemTaskClock::new()?),
        );
        Ok(Self(Arc::new(Inner {
            repository,
            runner,
            active: Mutex::new(BTreeMap::new()),
            operations: tokio::sync::Mutex::new(()),
            repairs: Mutex::new(BTreeMap::new()),
        })))
    }
    pub async fn create(
        &self,
        snapshot: MixedTaskSnapshot,
    ) -> Result<TaskRunId, TaskRepositoryError> {
        self.0.repository.create_mixed_task(&snapshot).await?;
        Ok(snapshot.id())
    }
    pub fn is_active(&self, id: TaskRunId) -> Result<bool, TaskRepositoryError> {
        Ok(self
            .0
            .active
            .lock()
            .map_err(|_| TaskRepositoryError::Unavailable)?
            .contains_key(&id))
    }
    /// Saves a fresh Pending run; executing it requires a separate reviewed start.
    pub async fn retry(
        &self,
        confirmation: &MixedRetryConfirmation,
        clock: &dyn TaskClock,
    ) -> Result<MixedTaskSnapshot, MixedRetryError> {
        confirmation.validate()?;
        let _operation = self.0.operations.lock().await;
        if self.is_active(confirmation.run_id)? {
            return Err(TaskRepositoryError::Conflict.into());
        }
        let (parent, rows) = self.inspect(confirmation.run_id).await?;
        let now = clock.now_ms()?;
        let next =
            MixedTaskSnapshot::retry(&parent, &rows, confirmation, "local-user".into(), now)?;
        self.0.repository.create_mixed_task(&next).await?;
        Ok(next)
    }
    pub async fn get(
        &self,
        id: TaskRunId,
    ) -> Result<(MixedTaskSnapshot, Vec<MixedTargetRun>), TaskRepositoryError> {
        let _operation = self.0.operations.lock().await;
        self.inspect(id).await
    }
    /// Capture once while excluding new starts and repairs; later mutations cannot alter it.
    pub async fn capture_results(
        &self,
        id: TaskRunId,
        clock: &dyn TaskClock,
    ) -> Result<MixedResultDocument, TaskRepositoryError> {
        let _operation = self.0.operations.lock().await;
        if self.is_active(id)? {
            return Err(TaskRepositoryError::Conflict);
        }
        let (snapshot, rows) = self.inspect(id).await?;
        if rows
            .iter()
            .any(|row| matches!(row.state, MixedTaskState::Pending | MixedTaskState::Running))
        {
            return Err(TaskRepositoryError::Conflict);
        }
        let captured = clock
            .now_ms()
            .map_err(|_| TaskRepositoryError::Unavailable)?;
        if captured < snapshot.created_at_ms()
            || rows.iter().any(|row| row.updated_at_ms > captured)
        {
            return Err(TaskRepositoryError::Unavailable);
        }
        tokio::task::spawn_blocking(move || {
            MixedResultDocument::from_rows(snapshot, rows, captured)
        })
        .await
        .map_err(|_| TaskRepositoryError::Unavailable)?
        .map_err(|_| TaskRepositoryError::Corrupt)
    }
    async fn inspect(
        &self,
        id: TaskRunId,
    ) -> Result<(MixedTaskSnapshot, Vec<MixedTargetRun>), TaskRepositoryError> {
        let loaded = self
            .0
            .repository
            .load_mixed_task(id)
            .await?
            .ok_or(TaskRepositoryError::Missing)?;
        let has_terminal_stop = loaded
            .1
            .iter()
            .find_map(|row| row.rollout.as_ref())
            .and_then(MixedRolloutProgress::terminal_stop_reason)
            .is_some();
        if !self.is_active(id)?
            && loaded.1.iter().any(|row| {
                row.state == MixedTaskState::Running
                    || (has_terminal_stop && row.state == MixedTaskState::Pending)
                    || row
                        .rollout
                        .as_ref()
                        .is_some_and(|progress| progress.stage == MixedRolloutStage::Running)
            })
        {
            self.0.runner.recover(id).await?;
            self.0
                .repository
                .load_mixed_task(id)
                .await?
                .ok_or(TaskRepositoryError::Missing)
        } else {
            Ok(loaded)
        }
    }
    /// Starts exactly the displayed Pending set; terminal/unknown targets are untouched.
    pub async fn rollout_document(
        &self,
        id: TaskRunId,
    ) -> Result<MixedRolloutDocument, TaskRepositoryError> {
        let _operation = self.0.operations.lock().await;
        let (snapshot, rows) = self.inspect(id).await?;
        self.rollout_view(&snapshot, &rows[0])
    }
    fn rollout_view(
        &self,
        snapshot: &MixedTaskSnapshot,
        row: &MixedTargetRun,
    ) -> Result<MixedRolloutDocument, TaskRepositoryError> {
        let document = MixedRolloutDocument {
            format: "cshell.mixed-rollout".into(),
            version: 1,
            run_id: snapshot.id(),
            snapshot_sha256: *snapshot.fingerprint(),
            carrier_host: row.host_id,
            carrier_revision: row.revision,
            target_count: snapshot.targets().targets().len(),
            policy: snapshot
                .definition()
                .policy
                .rollout
                .clone()
                .ok_or(TaskRepositoryError::Conflict)?,
            progress: row.rollout.clone().ok_or(TaskRepositoryError::Corrupt)?,
            updated_at_ms: row.updated_at_ms,
            active: self.is_active(snapshot.id())?,
        };
        document
            .check_snapshot(snapshot)
            .map_err(|_| TaskRepositoryError::Corrupt)?;
        Ok(document)
    }
    pub async fn approve_rollout(
        &self,
        id: TaskRunId,
        revision: u64,
        gate: cshell_domain::TaskGateId,
    ) -> Result<MixedRolloutDocument, TaskRepositoryError> {
        let _operation = self.0.operations.lock().await;
        if self.is_active(id)? {
            return Err(TaskRepositoryError::Conflict);
        }
        let (snapshot, _) = self.inspect(id).await?;
        self.0
            .runner
            .rollout_action(
                &snapshot,
                MixedRolloutAction::Approve { gate },
                Some(revision),
            )
            .await?;
        let (_, row) = self.target(id, snapshot.targets().targets()[0].id).await?;
        self.rollout_view(&snapshot, &row)
    }
    pub async fn start(
        &self,
        id: TaskRunId,
        expected: &BTreeMap<HostId, u64>,
        confirmed: bool,
    ) -> Result<(), TaskRepositoryError> {
        self.start_bound(id, expected, None, None, confirmed).await
    }
    pub async fn start_confirmed(
        &self,
        confirmation: &MixedStartConfirmation,
        confirmed: bool,
    ) -> Result<(), TaskRepositoryError> {
        confirmation
            .validate()
            .map_err(|_| TaskRepositoryError::Corrupt)?;
        let expected = confirmation
            .pending
            .iter()
            .map(|row| (row.host_id, row.revision))
            .collect();
        self.start_bound(
            confirmation.run_id,
            &expected,
            Some(confirmation.snapshot_sha256),
            confirmation.control_revision,
            confirmed,
        )
        .await
    }
    async fn start_bound(
        &self,
        id: TaskRunId,
        expected: &BTreeMap<HostId, u64>,
        fingerprint: Option<[u8; 32]>,
        control_revision: Option<u64>,
        confirmed: bool,
    ) -> Result<(), TaskRepositoryError> {
        if !confirmed || expected.is_empty() {
            return Err(TaskRepositoryError::Conflict);
        }
        let _operation = self.0.operations.lock().await;
        let (snapshot, rows) = self.inspect(id).await?;
        if fingerprint.is_some_and(|fingerprint| snapshot.fingerprint() != &fingerprint) {
            return Err(TaskRepositoryError::Conflict);
        }
        let actual: BTreeMap<_, _> = rows
            .iter()
            .filter(|row| row.state == MixedTaskState::Pending)
            .map(|row| (row.host_id, row.revision))
            .collect();
        if actual != *expected {
            return Err(TaskRepositoryError::Conflict);
        }
        if snapshot.definition().policy.rollout.is_some() {
            let now = SystemTaskClock::new()
                .and_then(|clock| clock.now_ms())
                .map_err(|_| TaskRepositoryError::Unavailable)?;
            let (_, revision) = preflight_mixed_rollout_start(&snapshot, &rows, now)?;
            if control_revision != Some(revision) {
                return Err(TaskRepositoryError::Conflict);
            }
        } else if control_revision.is_some() {
            return Err(TaskRepositoryError::Conflict);
        }
        let mut active = self
            .0
            .active
            .lock()
            .map_err(|_| TaskRepositoryError::Unavailable)?;
        if active.contains_key(&id) || active.len() >= 64 {
            return Err(TaskRepositoryError::Conflict);
        }
        let cancel = TaskCancellation::detached();
        active.insert(id, cancel.clone());
        let worker = ActiveRun {
            inner: self.0.clone(),
            id,
        };
        tokio::spawn(async move {
            let _guard = worker;
            let inner = &_guard.inner;
            if inner.runner.run(id, true, cancel.clone()).await.is_err() {
                tracing::warn!(mixed_run_id = %id, "mixed runner stopped; inspect durable child receipts before another action");
            }
            Self::retire_active_run(inner, id, &cancel).await;
        });
        Ok(())
    }
    async fn retire_active_run(inner: &Arc<Inner>, id: TaskRunId, cancel: &TaskCancellation) {
        // Serialize runner retirement with cancel/approve/start so a cancel
        // that arrived just before exiting into Paused cannot be dropped.
        let _operation = inner.operations.lock().await;
        if cancel.reason() == Some(TaskStopReason::UserCancelled)
            && let Err(error) = inner.runner.cancel_pending(id).await
        {
            tracing::warn!(mixed_run_id = %id, %error, "failed to persist late mixed cancellation");
        }
        let mut active = inner
            .active
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        active.remove(&id);
    }
    pub async fn cancel(&self, id: TaskRunId) -> Result<(), TaskRepositoryError> {
        let _operation = self.0.operations.lock().await;
        {
            let active = self
                .0
                .active
                .lock()
                .map_err(|_| TaskRepositoryError::Unavailable)?;
            if let Some(cancel) = active.get(&id) {
                cancel.cancel(TaskStopReason::UserCancelled);
                return Ok(());
            }
        }
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            self.0.runner.cancel_pending(id),
        )
        .await
        .map_err(|_| TaskRepositoryError::Unavailable)?
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cshell_domain::*;
    use std::collections::BTreeSet;

    #[derive(Debug)]
    struct NoRemote;

    #[async_trait::async_trait]
    impl TaskExecutor for NoRemote {
        async fn connect(
            &self,
            _: TaskSnapshot,
            _: HostId,
            _: TaskCancellation,
        ) -> Result<Box<dyn TaskConnection>, TaskStopReason> {
            Err(TaskStopReason::ConnectionFailure)
        }
    }

    #[tokio::test]
    async fn starting_a_cancelled_rollout_returns_conflict_before_spawning()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let repository =
            cshell_storage::SqliteProfileRepository::open(directory.path().join("rollouts.db"))
                .await?;
        let profiles = Arc::new(ProfileIpcService::new(repository));
        let service = MixedTaskService::new(
            profiles,
            Arc::new(NoRemote),
            TaskResourceBudget::new(TaskResourceLimits::default())?,
        )?;
        let profile = ProfileId::new();
        let host = HostId::new();
        let now = SystemTaskClock::new()?.now_ms()?;
        let catalog = CatalogSnapshot {
            revision: 1,
            profiles: vec![ProfileRecord {
                id: profile,
                name: "test profile".into(),
                kind: ProfileKind::Ssh,
                folder_id: None,
                tags: BTreeSet::new(),
                favorite: false,
                terminal: TerminalOverrides::default(),
            }],
            ssh_connections: vec![SshConnectionRecord {
                options: Default::default(),
                profile_id: profile,
                host: "example.test".into(),
                port: 22,
                username: "test".into(),
                auth_method: SshAuthMethod::Password,
                private_key_path: None,
                certificate_path: None,
                agent_backend: Default::default(),
                agent_identity: None,
                route: Default::default(),
            }],
            ..Default::default()
        };
        let hosts = HostCatalogSnapshot {
            revision: 1,
            catalog: HostCatalog {
                hosts: vec![HostRecord {
                    id: host,
                    name: "test host".into(),
                    address: "example.test".into(),
                    port: 22,
                    profile_id: profile,
                    tags: BTreeSet::new(),
                    labels: BTreeMap::new(),
                    platform_hint: HostPlatformHint::Unknown,
                }],
                ..Default::default()
            },
        };
        let targets = freeze_hosts(
            &hosts,
            &catalog,
            HostSelection::Selector {
                expression: "all".into(),
            },
            2,
        )?;
        let snapshot = MixedTaskSnapshot::new(
            MixedTaskDefinition {
                name: "test rollout".into(),
                steps: vec![MixedTaskAction::Command {
                    definition: TaskDefinition {
                        id: TaskId::new(),
                        name: "test step".into(),
                        shell: RemoteShellProfile::Posix,
                        steps: vec![TaskStep {
                            name: "test".into(),
                            command: TaskCommand::Script {
                                text: "true".into(),
                            },
                            success_codes: BTreeSet::from([0]),
                            idempotent: true,
                        }],
                        variables: BTreeMap::new(),
                        environment: BTreeMap::new(),
                        policy: TaskPolicy {
                            concurrency: 1,
                            ..Default::default()
                        },
                    },
                }],
                policy: MixedTaskPolicy {
                    rollout: Some(MixedRolloutPolicy::default()),
                    ..Default::default()
                },
            },
            targets,
            "tester".into(),
            now,
        )?;
        let id = service.create(snapshot.clone()).await?;
        let progress = service
            .0
            .runner
            .rollout_action(
                &snapshot,
                MixedRolloutAction::Stop(MixedRolloutStop::UserCancelled),
                None,
            )
            .await?;
        let (_, row) = service.target(id, host).await?;
        assert_eq!(row.state, MixedTaskState::Pending);
        assert_eq!(
            service
                .start_bound(
                    id,
                    &BTreeMap::from([(host, row.revision)]),
                    None,
                    Some(progress.revision),
                    true
                )
                .await,
            Err(TaskRepositoryError::Conflict),
        );
        assert!(!service.is_active(id)?);
        Ok(())
    }

    #[tokio::test]
    async fn canary_failure_closes_pending_target_and_allows_immediate_result_capture()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let repository =
            cshell_storage::SqliteProfileRepository::open(directory.path().join("canary.db"))
                .await?;
        let profiles = Arc::new(ProfileIpcService::new(repository));
        let service = MixedTaskService::new(
            profiles,
            Arc::new(NoRemote),
            TaskResourceBudget::new(TaskResourceLimits::default())?,
        )?;
        let profile = ProfileId::new();
        let host0 = HostId::new();
        let host1 = HostId::new();
        let now = SystemTaskClock::new()?.now_ms()?;
        let catalog = CatalogSnapshot {
            revision: 1,
            profiles: vec![ProfileRecord {
                id: profile,
                name: "test profile".into(),
                kind: ProfileKind::Ssh,
                folder_id: None,
                tags: BTreeSet::new(),
                favorite: false,
                terminal: TerminalOverrides::default(),
            }],
            ssh_connections: vec![SshConnectionRecord {
                options: Default::default(),
                profile_id: profile,
                host: "example.test".into(),
                port: 22,
                username: "test".into(),
                auth_method: SshAuthMethod::Password,
                private_key_path: None,
                certificate_path: None,
                agent_backend: Default::default(),
                agent_identity: None,
                route: Default::default(),
            }],
            ..Default::default()
        };
        let hosts = HostCatalogSnapshot {
            revision: 1,
            catalog: HostCatalog {
                hosts: vec![
                    HostRecord {
                        id: host0,
                        name: "canary-host".into(),
                        address: "canary.example.test".into(),
                        port: 22,
                        profile_id: profile,
                        tags: BTreeSet::new(),
                        labels: BTreeMap::new(),
                        platform_hint: HostPlatformHint::Unknown,
                    },
                    HostRecord {
                        id: host1,
                        name: "follower-host".into(),
                        address: "follower.example.test".into(),
                        port: 22,
                        profile_id: profile,
                        tags: BTreeSet::new(),
                        labels: BTreeMap::new(),
                        platform_hint: HostPlatformHint::Unknown,
                    },
                ],
                ..Default::default()
            },
        };
        let targets = freeze_hosts(
            &hosts,
            &catalog,
            HostSelection::Selector {
                expression: "all".into(),
            },
            2,
        )?;
        let snapshot = MixedTaskSnapshot::new(
            MixedTaskDefinition {
                name: "canary rollout".into(),
                steps: vec![MixedTaskAction::Command {
                    definition: TaskDefinition {
                        id: TaskId::new(),
                        name: "step".into(),
                        shell: RemoteShellProfile::Posix,
                        steps: vec![TaskStep {
                            name: "run".into(),
                            command: TaskCommand::Script {
                                text: "true".into(),
                            },
                            success_codes: BTreeSet::from([0]),
                            idempotent: true,
                        }],
                        variables: BTreeMap::new(),
                        environment: BTreeMap::new(),
                        policy: TaskPolicy {
                            concurrency: 1,
                            ..Default::default()
                        },
                    },
                }],
                policy: MixedTaskPolicy {
                    concurrency: 1,
                    rollout: Some(MixedRolloutPolicy {
                        batch_size: 1,
                        canary_count: 1,
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            },
            targets,
            "tester".into(),
            now,
        )?;
        let id = service.create(snapshot.clone()).await?;
        let (_, rows) = service.get(id).await?;
        let expected: BTreeMap<_, _> = rows.iter().map(|row| (row.host_id, row.revision)).collect();
        let control_rev = rows[0].rollout.as_ref().map(|progress| progress.revision);
        service
            .start_bound(id, &expected, None, control_rev, true)
            .await?;
        for _ in 0..100 {
            if !service.is_active(id)? {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(!service.is_active(id)?);
        let (_, after) = service.get(id).await?;
        let canary = after
            .iter()
            .find(|row| row.host_id == host0)
            .ok_or("missing canary target")?;
        let follower = after
            .iter()
            .find(|row| row.host_id == host1)
            .ok_or("missing follower target")?;
        assert_eq!(canary.state, MixedTaskState::Failed);
        assert_eq!(follower.state, MixedTaskState::Cancelled);
        assert_eq!(follower.reason, Some(MixedStopReason::CanaryFailed));

        let clock = SystemTaskClock::new()?;
        let captured = service.capture_results(id, &clock).await?;
        assert_eq!(captured.targets.len(), 2);

        let confirmation = MixedRetryConfirmation {
            format: "cshell.mixed-retry".into(),
            version: 1,
            run_id: id,
            snapshot_sha256: *snapshot.fingerprint(),
            targets: vec![MixedTargetRevision {
                host_id: follower.host_id,
                revision: follower.revision,
            }],
            confirm_unknown: false,
            confirm_file_replay: false,
        };
        let retried = service.retry(&confirmation, &clock).await?;
        assert_eq!(retried.targets().targets().len(), 1);
        assert_eq!(retried.targets().targets()[0].id, host1);
        Ok(())
    }

    #[tokio::test]
    async fn capture_results_auto_closes_legacy_pending_target_under_stopped_rollout()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let repository =
            cshell_storage::SqliteProfileRepository::open(directory.path().join("legacy-r3.db"))
                .await?;
        let profiles = Arc::new(ProfileIpcService::new(repository));
        let remote = Arc::new(NoRemote);
        let service = MixedTaskService::new(
            profiles,
            remote,
            TaskResourceBudget::new(TaskResourceLimits::default())?,
        )?;
        let profile = ProfileId::new();
        let host0 = HostId::new();
        let host1 = HostId::new();
        let now = SystemTaskClock::new()?.now_ms()?;
        let catalog = CatalogSnapshot {
            revision: 1,
            profiles: vec![ProfileRecord {
                id: profile,
                name: "test profile".into(),
                kind: ProfileKind::Ssh,
                folder_id: None,
                tags: BTreeSet::new(),
                favorite: false,
                terminal: TerminalOverrides::default(),
            }],
            ssh_connections: vec![SshConnectionRecord {
                options: Default::default(),
                profile_id: profile,
                host: "127.0.0.1".into(),
                port: 22,
                username: "tester".into(),
                auth_method: SshAuthMethod::Password,
                private_key_path: None,
                certificate_path: None,
                agent_backend: Default::default(),
                agent_identity: None,
                route: Default::default(),
            }],
            ..Default::default()
        };
        let hosts = HostCatalogSnapshot {
            revision: 1,
            catalog: HostCatalog {
                hosts: vec![
                    HostRecord {
                        id: host0,
                        name: "canary".into(),
                        address: "127.0.0.1".into(),
                        port: 22,
                        profile_id: profile,
                        tags: BTreeSet::new(),
                        labels: BTreeMap::new(),
                        platform_hint: HostPlatformHint::Unknown,
                    },
                    HostRecord {
                        id: host1,
                        name: "follower".into(),
                        address: "127.0.0.2".into(),
                        port: 22,
                        profile_id: profile,
                        tags: BTreeSet::new(),
                        labels: BTreeMap::new(),
                        platform_hint: HostPlatformHint::Unknown,
                    },
                ],
                ..Default::default()
            },
        };
        let targets = freeze_hosts(
            &hosts,
            &catalog,
            HostSelection::Selector {
                expression: "all".into(),
            },
            2,
        )?;
        let snapshot = MixedTaskSnapshot::new(
            MixedTaskDefinition {
                name: "legacy-pending-export".into(),
                steps: vec![MixedTaskAction::Command {
                    definition: TaskDefinition {
                        id: TaskId::new(),
                        name: "step".into(),
                        shell: RemoteShellProfile::Posix,
                        steps: vec![TaskStep {
                            name: "run".into(),
                            command: TaskCommand::Script {
                                text: "true".into(),
                            },
                            success_codes: BTreeSet::from([0]),
                            idempotent: true,
                        }],
                        variables: BTreeMap::new(),
                        environment: BTreeMap::new(),
                        policy: TaskPolicy {
                            concurrency: 1,
                            ..Default::default()
                        },
                    },
                }],
                policy: MixedTaskPolicy {
                    concurrency: 1,
                    rollout: Some(MixedRolloutPolicy {
                        batch_size: 1,
                        canary_count: 1,
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            },
            targets,
            "tester".into(),
            now,
        )?;
        let id = service.create(snapshot.clone()).await?;
        // Simulate a legacy persisted run: rollout Stopped(CanaryFailed) while target rows remain Pending.
        let _started = service
            .0
            .runner
            .rollout_action(&snapshot, MixedRolloutAction::Start { batch: 0 }, None)
            .await?;
        let _stopped = service
            .0
            .runner
            .rollout_action(
                &snapshot,
                MixedRolloutAction::Stop(MixedRolloutStop::CanaryFailed),
                None,
            )
            .await?;

        // Direct capture_results on the first try must auto-close leftover Pending targets with CanaryFailed
        // and succeed without requiring manual cancel_pending or executing any command.
        let clock = SystemTaskClock::new()?;
        let captured = service.capture_results(id, &clock).await?;
        assert_eq!(captured.targets.len(), 2);
        for target in &captured.targets {
            assert_eq!(target.run.state, MixedTaskState::Cancelled);
            assert_eq!(target.run.reason, Some(MixedStopReason::CanaryFailed));
            if let MixedReceipt::Command { target: cmd, .. } = &target.run.steps[0].receipt {
                assert_eq!(cmd.steps[0].started_at_ms, None);
            }
        }
        let rollout = service.rollout_document(id).await?;
        assert_eq!(rollout.progress.stage, MixedRolloutStage::Stopped);
        assert_eq!(
            rollout.progress.reason,
            Some(MixedRolloutStop::CanaryFailed)
        );
        Ok(())
    }

    #[tokio::test]
    async fn late_cancel_before_runner_retirement_stops_paused_rollout_instead_of_leaving_gate()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let repository =
            cshell_storage::SqliteProfileRepository::open(directory.path().join("late-cancel.db"))
                .await?;
        let profiles = Arc::new(ProfileIpcService::new(repository));
        let service = MixedTaskService::new(
            profiles,
            Arc::new(NoRemote),
            TaskResourceBudget::new(TaskResourceLimits::default())?,
        )?;
        let profile = ProfileId::new();
        let host0 = HostId::new();
        let host1 = HostId::new();
        let now = SystemTaskClock::new()?.now_ms()?;
        let catalog = CatalogSnapshot {
            revision: 1,
            profiles: vec![ProfileRecord {
                id: profile,
                name: "test profile".into(),
                kind: ProfileKind::Ssh,
                folder_id: None,
                tags: BTreeSet::new(),
                favorite: false,
                terminal: TerminalOverrides::default(),
            }],
            ssh_connections: vec![SshConnectionRecord {
                options: Default::default(),
                profile_id: profile,
                host: "127.0.0.1".into(),
                port: 22,
                username: "tester".into(),
                auth_method: SshAuthMethod::Password,
                private_key_path: None,
                certificate_path: None,
                agent_backend: Default::default(),
                agent_identity: None,
                route: Default::default(),
            }],
            ..Default::default()
        };
        let hosts = HostCatalogSnapshot {
            revision: 1,
            catalog: HostCatalog {
                hosts: vec![
                    HostRecord {
                        id: host0,
                        name: "canary".into(),
                        address: "127.0.0.1".into(),
                        port: 22,
                        profile_id: profile,
                        tags: BTreeSet::new(),
                        labels: BTreeMap::new(),
                        platform_hint: HostPlatformHint::Unknown,
                    },
                    HostRecord {
                        id: host1,
                        name: "follower".into(),
                        address: "127.0.0.2".into(),
                        port: 22,
                        profile_id: profile,
                        tags: BTreeSet::new(),
                        labels: BTreeMap::new(),
                        platform_hint: HostPlatformHint::Unknown,
                    },
                ],
                ..Default::default()
            },
        };
        let targets = freeze_hosts(
            &hosts,
            &catalog,
            HostSelection::Selector {
                expression: "all".into(),
            },
            2,
        )?;
        let snapshot = MixedTaskSnapshot::new(
            MixedTaskDefinition {
                name: "late-cancel-retire".into(),
                steps: vec![MixedTaskAction::Command {
                    definition: TaskDefinition {
                        id: TaskId::new(),
                        name: "step".into(),
                        shell: RemoteShellProfile::Posix,
                        steps: vec![TaskStep {
                            name: "run".into(),
                            command: TaskCommand::Script {
                                text: "true".into(),
                            },
                            success_codes: BTreeSet::from([0]),
                            idempotent: true,
                        }],
                        variables: BTreeMap::new(),
                        environment: BTreeMap::new(),
                        policy: TaskPolicy {
                            concurrency: 1,
                            ..Default::default()
                        },
                    },
                }],
                policy: MixedTaskPolicy {
                    concurrency: 1,
                    rollout: Some(MixedRolloutPolicy {
                        batch_size: 1,
                        canary_count: 1,
                        approve_after_canary: true,
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            },
            targets,
            "tester".into(),
            now,
        )?;
        let id = service.create(snapshot.clone()).await?;
        let _started = service
            .0
            .runner
            .rollout_action(&snapshot, MixedRolloutAction::Start { batch: 0 }, None)
            .await?;
        let paused = service
            .0
            .runner
            .rollout_action(&snapshot, MixedRolloutAction::Advance { batch: 0 }, None)
            .await?;
        assert_eq!(paused.stage, MixedRolloutStage::Paused);
        let gate_id = paused.gate.as_ref().ok_or("missing paused gate")?.id;

        // Simulate the exact window after runner.run() returns Ok(()) on Paused
        // and before retire_active_run removes the active token.
        let cancel = TaskCancellation::detached();
        service
            .0
            .active
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(id, cancel.clone());
        service.cancel(id).await?;
        assert_eq!(cancel.reason(), Some(TaskStopReason::UserCancelled));

        MixedTaskService::retire_active_run(&service.0, id, &cancel).await;
        assert!(!service.is_active(id)?);
        let rollout = service.rollout_document(id).await?;
        assert_eq!(rollout.progress.stage, MixedRolloutStage::Stopped);
        assert_eq!(
            rollout.progress.reason,
            Some(MixedRolloutStop::UserCancelled)
        );
        let (_, rows) = service.get(id).await?;
        for row in &rows {
            assert_eq!(row.state, MixedTaskState::Cancelled);
            assert_eq!(row.reason, Some(MixedStopReason::UserCancelled));
        }
        assert_eq!(
            service
                .approve_rollout(id, rollout.progress.revision, gate_id)
                .await
                .err(),
            Some(TaskRepositoryError::Conflict)
        );
        Ok(())
    }
}
