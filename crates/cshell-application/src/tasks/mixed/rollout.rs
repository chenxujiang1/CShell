//! Durable rollout state is carried by the first frozen target's existing CAS ledger.
use super::*;
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MixedRolloutPolicy {
    pub batch_size: u16,
    pub canary_count: u16,
    pub approve_after_canary: bool,
    pub pause_between_batches: bool,
    pub batch_delay_ms: u64,
    pub failure_limit: Option<u16>,
}
impl Default for MixedRolloutPolicy {
    fn default() -> Self {
        Self {
            batch_size: 20,
            canary_count: 0,
            approve_after_canary: false,
            pause_between_batches: false,
            batch_delay_ms: 0,
            failure_limit: None,
        }
    }
}
impl MixedRolloutPolicy {
    pub fn validate(&self) -> Result<(), TaskError> {
        if self.batch_size == 0
            || self.batch_size as usize > crate::MAX_HOST_TARGETS
            || self.canary_count as usize > crate::MAX_HOST_TARGETS
            || self.approve_after_canary && self.canary_count == 0
            || self.batch_delay_ms > MAX_TIMEOUT_MS
            || self
                .failure_limit
                .is_some_and(|value| value == 0 || value as usize > crate::MAX_HOST_TARGETS)
        {
            return Err(TaskError::Invalid);
        }
        Ok(())
    }
    fn approval_required_after(&self, batch: usize, batches: usize) -> bool {
        batch + 1 < batches
            && (self.pause_between_batches
                || batch == 0 && self.canary_count != 0 && self.approve_after_canary)
    }
    pub fn batch_count(&self, targets: usize) -> usize {
        let canary = usize::from(self.canary_count).min(targets);
        usize::from(canary != 0) + (targets - canary).div_ceil(usize::from(self.batch_size))
    }
}
pub fn mixed_rollout_batches(snapshot: &MixedTaskSnapshot) -> Vec<Vec<HostId>> {
    let hosts: Vec<_> = snapshot
        .targets()
        .targets()
        .iter()
        .map(|host| host.id)
        .collect();
    let Some(policy) = &snapshot.definition().policy.rollout else {
        return vec![hosts];
    };
    let canary = usize::from(policy.canary_count).min(hosts.len());
    let mut batches = Vec::new();
    if canary != 0 {
        batches.push(hosts[..canary].to_vec());
    }
    batches.extend(
        hosts[canary..]
            .chunks(usize::from(policy.batch_size))
            .map(|chunk| chunk.to_vec()),
    );
    batches
}
pub(crate) fn failure_count(rows: &[MixedTargetRun]) -> usize {
    rows.iter()
        .filter(|row| {
            matches!(
                row.state,
                MixedTaskState::Failed | MixedTaskState::Unknown | MixedTaskState::TimedOut
            )
        })
        .count()
}
/// Checks whether the saved rollout can start and returns its first batch and revision.
pub fn preflight_mixed_rollout_start(
    snapshot: &MixedTaskSnapshot,
    rows: &[MixedTargetRun],
    now: u64,
) -> Result<(usize, u64), TaskRepositoryError> {
    let policy = &snapshot.definition().policy;
    let rollout = policy
        .rollout
        .as_ref()
        .ok_or(TaskRepositoryError::Corrupt)?;
    let batches = mixed_rollout_batches(snapshot);
    let current = rows
        .first()
        .and_then(|row| row.rollout.as_ref())
        .ok_or(TaskRepositoryError::Corrupt)?;
    if rollout
        .failure_limit
        .is_some_and(|limit| failure_count(rows) >= usize::from(limit))
    {
        return Err(TaskRepositoryError::Conflict);
    }
    if matches!(
        current.reason,
        Some(MixedRolloutStop::CanaryFailed | MixedRolloutStop::FailureThreshold)
    ) {
        return Err(TaskRepositoryError::Conflict);
    }
    let pending_batch = batches
        .iter()
        .position(|batch| {
            rows.iter()
                .any(|row| row.state == MixedTaskState::Pending && batch.contains(&row.host_id))
        })
        .ok_or(TaskRepositoryError::Conflict)?;
    let first = pending_batch.min(current.next_batch);
    let action = if current.stage == MixedRolloutStage::Finished {
        if rows
            .iter()
            .filter(|row| row.state == MixedTaskState::Pending)
            .any(|row| row.next_step == 0)
        {
            return Err(TaskRepositoryError::Conflict);
        }
        MixedRolloutAction::ResumeRepaired { batch: first }
    } else {
        MixedRolloutAction::Start { batch: first }
    };
    current
        .prepare(
            rollout,
            snapshot.targets().targets().len(),
            policy.total_timeout_ms,
            action,
            now,
        )
        .map_err(|error| match error {
            TaskError::Transition => TaskRepositoryError::Conflict,
            TaskError::Clock => TaskRepositoryError::Unavailable,
            _ => TaskRepositoryError::Corrupt,
        })?;
    Ok((first, current.revision))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MixedRolloutStage {
    Ready,
    Running,
    Paused,
    Stopped,
    Finished,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MixedRolloutStop {
    UserCancelled,
    TotalTimeout,
    FailureThreshold,
    CanaryFailed,
    Restarted,
    StorageFailure,
}
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MixedRolloutGate {
    pub id: TaskGateId,
    pub kind: TaskGateKind,
    pub next_batch: usize,
}
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MixedRolloutProgress {
    pub revision: u64,
    pub stage: MixedRolloutStage,
    pub next_batch: usize,
    pub approved: BTreeSet<usize>,
    pub gate: Option<MixedRolloutGate>,
    pub not_before_ms: u64,
    pub deadline_ms: Option<u64>,
    pub reason: Option<MixedRolloutStop>,
}
#[derive(Clone, Debug)]
pub enum MixedRolloutAction {
    Start {
        batch: usize,
    },
    /// Re-enters a finished rollout after file repair produced remaining Pending steps.
    ResumeRepaired {
        batch: usize,
    },
    Advance {
        batch: usize,
    },
    Approve {
        gate: TaskGateId,
    },
    Stop(MixedRolloutStop),
    Finish,
}
impl MixedRolloutProgress {
    pub fn initial() -> Self {
        Self {
            revision: 1,
            stage: MixedRolloutStage::Ready,
            next_batch: 0,
            approved: BTreeSet::new(),
            gate: None,
            not_before_ms: 0,
            deadline_ms: None,
            reason: None,
        }
    }
    #[must_use]
    pub fn terminal_stop_reason(&self) -> Option<MixedStopReason> {
        if self.stage != MixedRolloutStage::Stopped {
            return None;
        }
        match self.reason {
            Some(MixedRolloutStop::CanaryFailed) => Some(MixedStopReason::CanaryFailed),
            Some(MixedRolloutStop::FailureThreshold) => Some(MixedStopReason::FailureThreshold),
            Some(MixedRolloutStop::TotalTimeout) => Some(MixedStopReason::TotalTimeout),
            Some(MixedRolloutStop::UserCancelled) => Some(MixedStopReason::UserCancelled),
            _ => None,
        }
    }
    pub fn validate(
        &self,
        policy: &MixedRolloutPolicy,
        targets: usize,
        updated: u64,
    ) -> Result<(), TaskError> {
        policy.validate()?;
        let batches = policy.batch_count(targets);
        if targets == 0
            || targets > crate::MAX_HOST_TARGETS
            || self.revision == 0
            || self.revision > i64::MAX as u64
            || self.next_batch > batches
            || self.approved.iter().any(|batch| *batch >= batches)
            || (self.stage == MixedRolloutStage::Paused) != self.gate.is_some()
            || (self.stage == MixedRolloutStage::Stopped) != self.reason.is_some()
            || self.stage == MixedRolloutStage::Finished && self.next_batch != batches
            || self.not_before_ms > i64::MAX as u64
            || self.not_before_ms > updated.saturating_add(MAX_TIMEOUT_MS)
            || self
                .deadline_ms
                .is_some_and(|deadline| deadline > i64::MAX as u64)
            || self.deadline_ms.is_none()
                && (!matches!(
                    self.stage,
                    MixedRolloutStage::Ready | MixedRolloutStage::Stopped
                ) || self.next_batch != 0
                    || !self.approved.is_empty()
                    || self.not_before_ms != 0)
            || self.gate.as_ref().is_some_and(|gate| {
                gate.id.as_uuid().is_nil()
                    || gate.next_batch != self.next_batch
                    || gate.next_batch == 0
                    || gate.next_batch >= batches
                    || self.approved.contains(&(gate.next_batch - 1))
                    || match gate.kind {
                        TaskGateKind::Canary => {
                            !policy.approve_after_canary
                                || policy.canary_count == 0
                                || gate.next_batch != 1
                        }
                        TaskGateKind::BetweenBatches => !policy.pause_between_batches,
                    }
            })
        {
            return Err(TaskError::Invalid);
        }
        Ok(())
    }
    pub fn prepare(
        &self,
        policy: &MixedRolloutPolicy,
        targets: usize,
        total_timeout: u64,
        action: MixedRolloutAction,
        now: u64,
    ) -> Result<Self, TaskError> {
        self.validate(policy, targets, now)?;
        let batches = policy.batch_count(targets);
        let mut next = self.clone();
        next.revision += 1;
        match action {
            MixedRolloutAction::Start { batch } => {
                if matches!(
                    self.stage,
                    MixedRolloutStage::Running | MixedRolloutStage::Finished
                ) || matches!(
                    self.reason,
                    Some(
                        MixedRolloutStop::UserCancelled
                            | MixedRolloutStop::TotalTimeout
                            | MixedRolloutStop::FailureThreshold
                            | MixedRolloutStop::CanaryFailed
                    )
                ) || self.gate.is_some()
                    || batch >= batches
                    || (0..batch).any(|prior| {
                        policy.approval_required_after(prior, batches)
                            && !self.approved.contains(&prior)
                    })
                    || self.deadline_ms.is_some_and(|deadline| now >= deadline)
                {
                    return Err(TaskError::Transition);
                }
                next.stage = MixedRolloutStage::Running;
                next.next_batch = batch;
                next.reason = None;
                next.deadline_ms = Some(
                    self.deadline_ms
                        .unwrap_or(now.checked_add(total_timeout).ok_or(TaskError::Clock)?),
                );
            }
            MixedRolloutAction::ResumeRepaired { batch } => {
                let Some(deadline) = self.deadline_ms else {
                    return Err(TaskError::Transition);
                };
                if self.stage != MixedRolloutStage::Finished
                    || self.gate.is_some()
                    || batch >= batches
                    || (0..batch).any(|prior| {
                        policy.approval_required_after(prior, batches)
                            && !self.approved.contains(&prior)
                    })
                    || now >= deadline
                {
                    return Err(TaskError::Transition);
                }
                next.stage = MixedRolloutStage::Running;
                next.next_batch = batch;
                next.not_before_ms = 0;
                next.reason = None;
            }
            MixedRolloutAction::Advance { batch } => {
                if self.stage != MixedRolloutStage::Running
                    || batch != self.next_batch
                    || batch >= batches
                {
                    return Err(TaskError::Transition);
                }
                next.next_batch = batch + 1;
                if next.next_batch == batches {
                    next.not_before_ms = 0;
                    next.stage = MixedRolloutStage::Finished;
                } else {
                    next.not_before_ms = now
                        .checked_add(policy.batch_delay_ms)
                        .ok_or(TaskError::Clock)?;
                    if !self.approved.contains(&batch)
                        && policy.approval_required_after(batch, batches)
                    {
                        next.stage = MixedRolloutStage::Paused;
                        next.gate = Some(MixedRolloutGate {
                            id: TaskGateId::new(),
                            kind: if batch == 0
                                && policy.canary_count != 0
                                && policy.approve_after_canary
                            {
                                TaskGateKind::Canary
                            } else {
                                TaskGateKind::BetweenBatches
                            },
                            next_batch: batch + 1,
                        });
                    }
                }
            }
            MixedRolloutAction::Approve { gate } => {
                let saved = self.gate.as_ref().ok_or(TaskError::Transition)?;
                if self.stage != MixedRolloutStage::Paused
                    || saved.id != gate
                    || self.deadline_ms.is_some_and(|deadline| now >= deadline)
                {
                    return Err(TaskError::Transition);
                }
                next.approved.insert(saved.next_batch - 1);
                next.gate = None;
                next.stage = MixedRolloutStage::Ready;
            }
            MixedRolloutAction::Stop(reason) => {
                next.stage = MixedRolloutStage::Stopped;
                next.reason = Some(reason);
                next.gate = None;
            }
            MixedRolloutAction::Finish => {
                if self.stage != MixedRolloutStage::Running {
                    return Err(TaskError::Transition);
                }
                next.next_batch = batches;
                next.not_before_ms = 0;
                next.stage = MixedRolloutStage::Finished;
                next.gate = None;
            }
        }
        next.validate(policy, targets, now)?;
        Ok(next)
    }
}
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MixedRolloutDocument {
    pub format: String,
    pub version: u32,
    pub run_id: TaskRunId,
    pub snapshot_sha256: [u8; 32],
    pub carrier_host: HostId,
    pub carrier_revision: u64,
    pub target_count: usize,
    pub policy: MixedRolloutPolicy,
    pub progress: MixedRolloutProgress,
    pub updated_at_ms: u64,
    pub active: bool,
}
impl MixedRolloutDocument {
    pub fn validate(&self) -> Result<(), TaskError> {
        if self.format != "cshell.mixed-rollout"
            || self.version != 1
            || self.run_id.as_uuid().is_nil()
            || self.carrier_host.as_uuid().is_nil()
            || self.carrier_revision == 0
            || self.carrier_revision > i64::MAX as u64
            || self.updated_at_ms > i64::MAX as u64
        {
            return Err(TaskError::Invalid);
        }
        self.progress
            .validate(&self.policy, self.target_count, self.updated_at_ms)
    }
    pub fn check_snapshot(&self, plan: &MixedTaskSnapshot) -> Result<(), TaskError> {
        self.validate()?;
        if self.run_id != plan.id()
            || self.snapshot_sha256 != *plan.fingerprint()
            || plan.definition().policy.rollout.as_ref() != Some(&self.policy)
            || self.carrier_host != plan.targets().targets()[0].id
            || self.target_count != plan.targets().targets().len()
        {
            return Err(TaskError::Invalid);
        }
        Ok(())
    }
}
pub fn decode_mixed_rollout(bytes: &[u8]) -> Result<MixedRolloutDocument, TaskError> {
    let value: MixedRolloutDocument = decode(bytes, 128 * 1024)?;
    value.validate()?;
    Ok(value)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod approval_tests {
    use super::*;

    #[test]
    fn restarting_rollout_checks_required_approvals() -> Result<(), TaskError> {
        let policy = MixedRolloutPolicy {
            canary_count: 1,
            approve_after_canary: true,
            ..Default::default()
        };
        let started = MixedRolloutProgress::initial().prepare(
            &policy,
            2,
            1000,
            MixedRolloutAction::Start { batch: 0 },
            10,
        )?;
        let stopped = started.prepare(
            &policy,
            2,
            1000,
            MixedRolloutAction::Stop(MixedRolloutStop::Restarted),
            15,
        )?;
        assert!(
            stopped
                .prepare(&policy, 2, 1000, MixedRolloutAction::Start { batch: 1 }, 20,)
                .is_err()
        );
        let paused = started.prepare(
            &policy,
            2,
            1000,
            MixedRolloutAction::Advance { batch: 0 },
            15,
        )?;
        let gate = paused.gate.as_ref().ok_or(TaskError::Invalid)?.id;
        let approved =
            paused.prepare(&policy, 2, 1000, MixedRolloutAction::Approve { gate }, 20)?;
        let running =
            approved.prepare(&policy, 2, 1000, MixedRolloutAction::Start { batch: 1 }, 25)?;
        let finished = running.prepare(
            &policy,
            2,
            1000,
            MixedRolloutAction::Advance { batch: 1 },
            30,
        )?;
        assert_eq!(finished.stage, MixedRolloutStage::Finished);
        assert!(
            finished
                .prepare(&policy, 2, 1000, MixedRolloutAction::Start { batch: 1 }, 35)
                .is_err()
        );
        Ok(())
    }

    fn mixed_upload_command_snapshot(
        count: usize,
        rollout: Option<MixedRolloutPolicy>,
    ) -> Result<MixedTaskSnapshot, TaskError> {
        let base = crate::tasks::tests::fixture(count).map_err(|_| TaskError::Invalid)?;
        let mut command = base.definition().clone();
        command.policy.concurrency = 1;
        MixedTaskSnapshot::new(
            MixedTaskDefinition {
                name: "rollout-repair".into(),
                steps: vec![
                    MixedTaskAction::Upload {
                        definition: BatchUploadDefinition {
                            publication_policy: None,
                            name: "upload".into(),
                            local_source: std::env::temp_dir()
                                .join("cshell-mixed-upload")
                                .to_string_lossy()
                                .into_owned(),
                            remote_destination: "/srv/file".into(),
                            size: 0,
                            sha256: Sha256::digest([]).into(),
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
                    total_timeout_ms: 1_000,
                    rollout,
                },
            },
            base.targets().clone(),
            "operator".into(),
            10,
        )
    }

    #[test]
    fn preflight_finished_rollout_allows_only_repaired_pending_before_deadline()
    -> Result<(), TaskError> {
        let policy = MixedRolloutPolicy {
            batch_size: 1,
            canary_count: 0,
            ..Default::default()
        };
        let snapshot = mixed_upload_command_snapshot(2, Some(policy.clone()))?;
        let mut rows: Vec<_> = snapshot
            .targets()
            .targets()
            .iter()
            .map(|host| MixedTargetRun::initial(&snapshot, host.id))
            .collect::<Result<_, _>>()?;
        let started = MixedRolloutProgress::initial().prepare(
            &policy,
            2,
            1_000,
            MixedRolloutAction::Start { batch: 0 },
            10,
        )?;
        let advanced = started.prepare(
            &policy,
            2,
            1_000,
            MixedRolloutAction::Advance { batch: 0 },
            20,
        )?;
        let finished = advanced.prepare(
            &policy,
            2,
            1_000,
            MixedRolloutAction::Advance { batch: 1 },
            30,
        )?;
        assert_eq!(finished.stage, MixedRolloutStage::Finished);
        assert_eq!(finished.deadline_ms, Some(1_010));
        rows[0].rollout = Some(finished.clone());

        // Finished rollout with no Pending targets is rejected.
        for row in &mut rows {
            row.state = MixedTaskState::Succeeded;
            row.next_step = 2;
            for step in &mut row.steps {
                step.state = MixedTaskState::Succeeded;
            }
        }
        assert_eq!(
            preflight_mixed_rollout_start(&snapshot, &rows, 40),
            Err(TaskRepositoryError::Conflict)
        );

        // Repaired step 0 leaves target Pending at next_step == 1 -> allowed before deadline.
        rows[0].state = MixedTaskState::Pending;
        rows[0].next_step = 1;
        rows[0].steps[1].state = MixedTaskState::Pending;
        assert_eq!(
            preflight_mixed_rollout_start(&snapshot, &rows, 40),
            Ok((0, finished.revision))
        );
        let resumed = finished.prepare(
            &policy,
            2,
            1_000,
            MixedRolloutAction::ResumeRepaired { batch: 0 },
            40,
        )?;
        assert_eq!(resumed.stage, MixedRolloutStage::Running);
        assert_eq!(resumed.next_batch, 0);
        assert_eq!(resumed.deadline_ms, Some(1_010));

        // Expired deadline must be rejected even with a repaired Pending target.
        assert_eq!(
            preflight_mixed_rollout_start(&snapshot, &rows, 1_010),
            Err(TaskRepositoryError::Conflict)
        );
        Ok(())
    }

    #[test]
    fn v1_ipc_status_and_mixed_result_pages_omit_internal_cleanup_fields_and_preserve_digest() {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        #[allow(dead_code)]
        struct LegacyUploadTarget {
            #[serde(default)]
            publication: Option<FilePublicationReceipt>,
            run_id: TaskRunId,
            host_id: HostId,
            revision: u64,
            phase: UploadPhase,
            intent: UploadIntent,
            bytes: u64,
            temporary_owned: bool,
            verified: bool,
            committed: bool,
            adopted: bool,
            temporary_cleaned: bool,
            reason: Option<UploadReason>,
            updated_at_ms: u64,
        }
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        #[allow(dead_code)]
        struct LegacyDownloadTarget {
            #[serde(default)]
            publication: Option<FilePublicationReceipt>,
            run_id: TaskRunId,
            host_id: HostId,
            revision: u64,
            phase: DownloadPhase,
            intent: DownloadIntent,
            bytes: u64,
            content: Option<DownloadContent>,
            temporary_owned: bool,
            verified: bool,
            committed: bool,
            adopted: bool,
            temporary_cleaned: bool,
            reason: Option<DownloadReason>,
            updated_at_ms: u64,
        }
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        #[allow(dead_code)]
        struct LegacyUploadStatusTarget {
            host_id: HostId,
            name: String,
            address: String,
            port: u16,
            row: LegacyUploadTarget,
        }
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        #[allow(dead_code)]
        struct LegacyUploadStatusDocument {
            format: String,
            version: u32,
            id: TaskRunId,
            definition: BatchUploadDefinition,
            created_at_ms: u64,
            host_revision: u64,
            profile_revision: u64,
            active: bool,
            targets: Vec<LegacyUploadStatusTarget>,
            #[serde(default)]
            recovery: Option<UploadRecoveryJob>,
        }
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        #[allow(dead_code)]
        struct LegacyDownloadStatusTarget {
            host_id: HostId,
            name: String,
            address: String,
            port: u16,
            row: LegacyDownloadTarget,
        }
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        #[allow(dead_code)]
        struct LegacyDownloadStatusDocument {
            format: String,
            version: u32,
            id: TaskRunId,
            definition: BatchDownloadDefinition,
            created_at_ms: u64,
            host_revision: u64,
            profile_revision: u64,
            active: bool,
            targets: Vec<LegacyDownloadStatusTarget>,
            recovery: Option<DownloadRecoveryJob>,
        }
        #[derive(Deserialize)]
        #[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
        #[allow(dead_code)]
        enum LegacyMixedReceipt {
            Command {
                meta: TaskRunMeta,
                target: TaskTargetRun,
            },
            Upload {
                row: LegacyUploadTarget,
            },
            Download {
                row: LegacyDownloadTarget,
            },
        }
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        #[allow(dead_code)]
        struct LegacyMixedStepRun {
            state: MixedTaskState,
            receipt: LegacyMixedReceipt,
        }
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        #[allow(dead_code)]
        struct LegacyMixedTargetRun {
            run_id: TaskRunId,
            host_id: HostId,
            revision: u64,
            state: MixedTaskState,
            next_step: usize,
            reason: Option<MixedStopReason>,
            steps: Vec<LegacyMixedStepRun>,
            #[serde(default)]
            rollout: Option<MixedRolloutProgress>,
            updated_at_ms: u64,
        }
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        #[allow(dead_code)]
        struct LegacyMixedTargetView {
            name: String,
            address: String,
            port: u16,
            children: Vec<TaskRunId>,
            run: LegacyMixedTargetRun,
        }
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        #[allow(dead_code)]
        struct LegacyMixedStatusPage {
            format: String,
            version: u32,
            run_id: TaskRunId,
            name: String,
            created_at_ms: u64,
            snapshot_sha256: [u8; 32],
            host_revision: u64,
            profile_revision: u64,
            policy: MixedTaskPolicy,
            steps: Vec<MixedStepInfo>,
            total_targets: u64,
            counts: [u64; 7],
            pending: Vec<MixedTargetRevision>,
            active: bool,
            after: Option<HostId>,
            next: Option<HostId>,
            limit: usize,
            targets: Vec<LegacyMixedTargetView>,
        }
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        #[allow(dead_code)]
        struct LegacyMixedResultPage {
            format: String,
            version: u32,
            run_id: TaskRunId,
            result_id: TaskRunId,
            result_sha256: [u8; 32],
            after: Option<HostId>,
            next: Option<HostId>,
            limit: usize,
            targets: Vec<LegacyMixedTargetView>,
        }

        let base = crate::tasks::tests::fixture(1).unwrap();
        let host = &base.targets().targets()[0];
        let upload_def = BatchUploadDefinition {
            publication_policy: None,
            name: "upload".into(),
            local_source: std::env::temp_dir()
                .join("cshell-v1-upload")
                .to_string_lossy()
                .into_owned(),
            remote_destination: "/srv/upload".into(),
            size: 16,
            sha256: Sha256::digest(b"0123456789abcdef").into(),
            concurrency: 1,
            queue_timeout_ms: 5_000,
            connect_timeout_ms: 5_000,
            transfer_timeout_ms: 5_000,
        };
        let download_def = BatchDownloadDefinition {
            publication_policy: None,
            name: "download".into(),
            remote_source: "/srv/download".into(),
            local_directory: std::env::temp_dir()
                .join("cshell-v1-download")
                .to_string_lossy()
                .into_owned(),
            local_name: "download.bin".into(),
            maximum_bytes: 1024,
            concurrency: 1,
            queue_timeout_ms: 5_000,
            connect_timeout_ms: 5_000,
            transfer_timeout_ms: 5_000,
        };

        // 1) Standalone UploadGet document
        let upload_snapshot =
            BatchUploadSnapshot::new(upload_def.clone(), base.targets().clone(), 10).unwrap();
        let mut upload_row = UploadTarget::initial(&upload_snapshot, host.id);
        upload_row.revision = 2;
        upload_row.phase = UploadPhase::CleanupRequired;
        upload_row.intent = UploadIntent::Cleanup;
        upload_row.bytes = 16;
        upload_row.temporary_owned = true;
        upload_row.reason = Some(UploadReason::Checksum);
        upload_row.cleanup_origin = Some(CleanupPriorPhase::Failed);
        upload_row.cleanup_error = Some(UploadReason::Cleanup);
        upload_row.validate(&upload_snapshot).unwrap();
        let upload_doc = UploadStatusDocument {
            format: "cshell.batch-upload-status".into(),
            version: 1,
            id: upload_snapshot.id,
            definition: upload_snapshot.definition.clone(),
            created_at_ms: upload_snapshot.created_at_ms,
            host_revision: upload_snapshot.targets.host_revision(),
            profile_revision: upload_snapshot.targets.profile_revision(),
            active: false,
            targets: vec![UploadStatusTarget {
                host_id: host.id,
                name: host.name.clone(),
                address: host.address.clone(),
                port: host.port,
                row: upload_row.for_v1_ipc(),
            }],
            recovery: None,
        };
        upload_doc.validate().unwrap();
        let upload_json = serde_json::to_vec(&upload_doc).unwrap();
        let legacy_upload: LegacyUploadStatusDocument =
            serde_json::from_slice(&upload_json).unwrap();
        assert_eq!(
            legacy_upload.targets[0].row.reason,
            Some(UploadReason::Checksum)
        );

        // 2) Standalone DownloadGet document
        let content = DownloadContent {
            size: 16,
            sha256: Sha256::digest(b"0123456789abcdef").into(),
        };
        let download_snapshot =
            BatchDownloadSnapshot::new(download_def.clone(), base.targets().clone(), 10).unwrap();
        let mut download_row = DownloadTarget::initial(&download_snapshot, host.id);
        download_row.revision = 2;
        download_row.phase = DownloadPhase::CleanupRequired;
        download_row.intent = DownloadIntent::Cleanup;
        download_row.bytes = 16;
        download_row.content = Some(content);
        download_row.temporary_owned = true;
        download_row.reason = Some(DownloadReason::Checksum);
        download_row.cleanup_origin = Some(CleanupPriorPhase::Cancelled);
        download_row.cleanup_error = Some(DownloadReason::Cleanup);
        download_row.validate(&download_snapshot).unwrap();
        let download_doc = DownloadStatusDocument {
            format: "cshell.batch-download-status".into(),
            version: 1,
            id: download_snapshot.id,
            definition: download_snapshot.definition.clone(),
            created_at_ms: download_snapshot.created_at_ms,
            host_revision: download_snapshot.targets.host_revision(),
            profile_revision: download_snapshot.targets.profile_revision(),
            active: false,
            targets: vec![DownloadStatusTarget {
                host_id: host.id,
                name: host.name.clone(),
                address: host.address.clone(),
                port: host.port,
                row: download_row.for_v1_ipc(),
            }],
            recovery: None,
        };
        download_doc.validate().unwrap();
        let download_json = serde_json::to_vec(&download_doc).unwrap();
        let legacy_download: LegacyDownloadStatusDocument =
            serde_json::from_slice(&download_json).unwrap();
        assert_eq!(
            legacy_download.targets[0].row.reason,
            Some(DownloadReason::Checksum)
        );

        // 3) MixedGet status page + MixedResults manifest/page reassembly + CSV/JSON export
        let mixed_snapshot = MixedTaskSnapshot::new(
            MixedTaskDefinition {
                name: "mixed-v1".into(),
                steps: vec![
                    MixedTaskAction::Upload {
                        definition: upload_def,
                    },
                    MixedTaskAction::Download {
                        definition: download_def,
                    },
                ],
                policy: MixedTaskPolicy {
                    concurrency: 1,
                    queue_timeout_ms: 5_000,
                    total_timeout_ms: 5_000,
                    rollout: None,
                },
            },
            base.targets().clone(),
            "operator".into(),
            10,
        )
        .unwrap();
        let mut mixed_row = MixedTargetRun::initial(&mixed_snapshot, host.id).unwrap();
        mixed_row.revision = 2;
        mixed_row.state = MixedTaskState::Failed;
        mixed_row.reason = Some(MixedStopReason::ChildFailed);
        mixed_row.steps[0].state = MixedTaskState::Failed;
        if let MixedReceipt::Upload { row } = &mut mixed_row.steps[0].receipt {
            row.revision = 2;
            row.phase = UploadPhase::CleanupRequired;
            row.intent = UploadIntent::Cleanup;
            row.bytes = 16;
            row.temporary_owned = true;
            row.reason = Some(UploadReason::Checksum);
            row.cleanup_origin = Some(CleanupPriorPhase::Failed);
            row.cleanup_error = Some(UploadReason::Cleanup);
        }
        mixed_row.validate(&mixed_snapshot).unwrap();

        let mut counts = [0_u64; 7];
        counts[MixedTaskState::Failed.code() as usize] = 1;
        let status_page = MixedStatusPage::from_data(
            MixedPageData {
                snapshot: mixed_snapshot.clone(),
                rows: vec![mixed_row.clone()],
                counts,
                pending: Vec::new(),
                after: None,
                next: None,
                limit: 16,
            },
            false,
        )
        .unwrap();
        let status_json = serde_json::to_vec(&status_page).unwrap();
        let legacy_status: LegacyMixedStatusPage = serde_json::from_slice(&status_json).unwrap();
        assert_eq!(legacy_status.targets.len(), 1);

        let result_doc =
            MixedResultDocument::from_rows(mixed_snapshot.clone(), vec![mixed_row.clone()], 20)
                .unwrap();
        let manifest = result_doc.manifest(TaskRunId::new()).unwrap();
        let result_page = result_doc
            .page(&manifest, None, MAX_MIXED_STATUS_TARGETS)
            .unwrap();
        let page_json = serde_json::to_vec(&result_page).unwrap();
        let legacy_page: LegacyMixedResultPage = serde_json::from_slice(&page_json).unwrap();
        assert_eq!(legacy_page.targets.len(), 1);

        let mut collector = MixedResultCollector::new(manifest).unwrap();
        assert!(collector.push(&page_json).unwrap());
        let reassembled = collector.finish().unwrap();
        reassembled.check_snapshot(&mixed_snapshot).unwrap();

        // Export CSV & JSON after cleanup succeeds and confirm original Checksum reason survives.
        if let MixedReceipt::Upload { row } = &mut mixed_row.steps[0].receipt {
            row.revision = 3;
            row.phase = UploadPhase::Failed;
            row.temporary_cleaned = true;
            row.cleanup_origin = None;
            row.cleanup_cancelled = None;
            row.cleanup_error = None;
        }
        let cleaned_doc =
            MixedResultDocument::from_rows(mixed_snapshot, vec![mixed_row], 30).unwrap();
        let mut csv = Vec::new();
        write_mixed_result_export(&cleaned_doc, TaskResultExportFormat::Csv, &mut csv).unwrap();
        let csv_text = String::from_utf8(csv).unwrap();
        assert!(csv_text.contains("\"'Checksum\""), "csv={csv_text}");
        let mut json = Vec::new();
        write_mixed_result_export(&cleaned_doc, TaskResultExportFormat::Json, &mut json).unwrap();
        let json_text = String::from_utf8(json).unwrap();
        assert!(json_text.contains("\"reason\":\"checksum\""));
        assert!(!json_text.contains("cleanup_origin"));
        assert!(!json_text.contains("cleanup_cancelled"));
        assert!(!json_text.contains("cleanup_error"));
    }

    #[test]
    fn advance_to_finished_and_resume_repaired_clear_delay_and_block_terminal_stops()
    -> Result<(), TaskError> {
        let policy = MixedRolloutPolicy {
            batch_size: 1,
            canary_count: 1,
            batch_delay_ms: 30_000,
            failure_limit: Some(1),
            ..Default::default()
        };
        let started = MixedRolloutProgress::initial().prepare(
            &policy,
            1,
            5_000,
            MixedRolloutAction::Start { batch: 0 },
            100,
        )?;
        let finished = started.prepare(
            &policy,
            1,
            5_000,
            MixedRolloutAction::Advance { batch: 0 },
            150,
        )?;
        assert_eq!(finished.stage, MixedRolloutStage::Finished);
        assert_eq!(finished.not_before_ms, 0);
        assert_eq!(finished.deadline_ms, Some(5_100));

        // Legacy persisted Finished record carrying stale not_before_ms > now.
        let mut legacy_finished = finished.clone();
        legacy_finished.not_before_ms = 30_150;
        let resumed = legacy_finished.prepare(
            &policy,
            1,
            5_000,
            MixedRolloutAction::ResumeRepaired { batch: 0 },
            200,
        )?;
        assert_eq!(resumed.stage, MixedRolloutStage::Running);
        assert_eq!(resumed.not_before_ms, 0);
        assert_eq!(resumed.deadline_ms, Some(5_100));
        assert!(
            legacy_finished
                .prepare(
                    &policy,
                    1,
                    5_000,
                    MixedRolloutAction::ResumeRepaired { batch: 0 },
                    5_100,
                )
                .is_err()
        );

        // Terminal CanaryFailed / FailureThreshold stops reject Start in-place.
        for reason in [
            MixedRolloutStop::CanaryFailed,
            MixedRolloutStop::FailureThreshold,
        ] {
            let stopped =
                started.prepare(&policy, 1, 5_000, MixedRolloutAction::Stop(reason), 120)?;
            assert!(
                stopped
                    .prepare(
                        &policy,
                        1,
                        5_000,
                        MixedRolloutAction::Start { batch: 0 },
                        130
                    )
                    .is_err()
            );
        }
        Ok(())
    }

    #[test]
    fn mixed_retry_keeps_cleaned_unknown_file_receipts_blocked_and_allows_recovered_failed() {
        let snapshot = mixed_upload_command_snapshot(1, None).unwrap();
        let host = snapshot.targets().targets()[0].id;

        // 1) Already-persisted Unknown + temporary_cleaned (intent overwritten to Cleanup) must stay blocked.
        let mut unknown_row = MixedTargetRun::initial(&snapshot, host).unwrap();
        unknown_row.revision = 3;
        unknown_row.state = MixedTaskState::Unknown;
        unknown_row.reason = Some(MixedStopReason::ChildUnknown);
        unknown_row.steps[0].state = MixedTaskState::Unknown;
        if let MixedReceipt::Upload { row } = &mut unknown_row.steps[0].receipt {
            row.revision = 4;
            row.phase = UploadPhase::Unknown;
            row.intent = UploadIntent::Cleanup;
            row.temporary_owned = true;
            row.temporary_cleaned = true;
            row.reason = Some(UploadReason::Checksum);
        }
        unknown_row.validate(&snapshot).unwrap();
        assert_eq!(
            mixed_retry_block(&snapshot, &unknown_row),
            Some(MixedRetryBlock::UncertainFile)
        );
        let confirm = MixedRetryConfirmation {
            format: "cshell.mixed-retry".into(),
            version: 1,
            run_id: snapshot.id(),
            snapshot_sha256: *snapshot.fingerprint(),
            targets: vec![MixedTargetRevision {
                host_id: host,
                revision: unknown_row.revision,
            }],
            confirm_unknown: true,
            confirm_file_replay: true,
        };
        assert_eq!(
            MixedTaskSnapshot::retry(&snapshot, &[unknown_row], &confirm, "op".into(), 50),
            Err(TaskError::UnsafeRetry)
        );

        // 2) Recovered Failed + temporary_cleaned allows reviewed retry into a new run.
        let mut failed_row = MixedTargetRun::initial(&snapshot, host).unwrap();
        failed_row.revision = 3;
        failed_row.state = MixedTaskState::Failed;
        failed_row.reason = Some(MixedStopReason::ChildFailed);
        failed_row.steps[0].state = MixedTaskState::Failed;
        if let MixedReceipt::Upload { row } = &mut failed_row.steps[0].receipt {
            row.revision = 4;
            row.phase = UploadPhase::Failed;
            row.intent = UploadIntent::Cleanup;
            row.temporary_owned = true;
            row.temporary_cleaned = true;
            row.reason = Some(UploadReason::Checksum);
        }
        failed_row.validate(&snapshot).unwrap();
        assert_eq!(mixed_retry_block(&snapshot, &failed_row), None);
        let retry_confirm = MixedRetryConfirmation {
            format: "cshell.mixed-retry".into(),
            version: 1,
            run_id: snapshot.id(),
            snapshot_sha256: *snapshot.fingerprint(),
            targets: vec![MixedTargetRevision {
                host_id: host,
                revision: failed_row.revision,
            }],
            confirm_unknown: false,
            confirm_file_replay: true,
        };
        let next =
            MixedTaskSnapshot::retry(&snapshot, &[failed_row], &retry_confirm, "op".into(), 50)
                .unwrap();
        assert_ne!(next.id(), snapshot.id());
        assert_eq!(next.targets().targets().len(), 1);
    }

    #[test]
    fn mixed_retry_blocks_cleanup_required_and_committed_files_and_recover_preserves_terminal_child_reason()
     {
        let upload_snapshot = mixed_upload_command_snapshot(1, None).unwrap();
        let host = upload_snapshot.targets().targets()[0].id;

        // 1) Upload in CleanupRequired: daemon and client v1 projection both report PendingCleanup
        //    consistently (never mislabeling known Failed/Cancelled cleanup as UncertainFile).
        let upload_cases = [
            (
                false,
                Some(CleanupPriorPhase::Unknown),
                None,
                MixedRetryBlock::PendingCleanup,
            ),
            (false, None, None, MixedRetryBlock::PendingCleanup),
            (false, None, Some(false), MixedRetryBlock::PendingCleanup),
            (
                false,
                Some(CleanupPriorPhase::Failed),
                None,
                MixedRetryBlock::PendingCleanup,
            ),
            (
                false,
                Some(CleanupPriorPhase::Cancelled),
                None,
                MixedRetryBlock::PendingCleanup,
            ),
            (true, None, None, MixedRetryBlock::PendingCleanup),
        ];
        for (committed, origin, legacy_cancelled, expected_block) in upload_cases {
            let mut row = MixedTargetRun::initial(&upload_snapshot, host).unwrap();
            row.revision = 4;
            row.state = MixedTaskState::Failed;
            row.reason = Some(MixedStopReason::ChildFailed);
            row.steps[0].state = MixedTaskState::Failed;
            if let MixedReceipt::Upload { row: child } = &mut row.steps[0].receipt {
                child.revision = 5;
                child.phase = UploadPhase::CleanupRequired;
                child.intent = UploadIntent::Cleanup;
                child.bytes = 0;
                child.temporary_owned = true;
                child.verified = committed;
                child.committed = committed;
                child.cleanup_origin = origin;
                child.cleanup_cancelled = legacy_cancelled;
                child.cleanup_error = Some(UploadReason::Cleanup);
                child.reason = Some(if committed {
                    UploadReason::Cleanup
                } else {
                    UploadReason::Transport
                });
            }
            row.validate(&upload_snapshot).unwrap();
            assert_eq!(
                mixed_retry_block(&upload_snapshot, &row),
                Some(expected_block),
                "committed={committed}, origin={origin:?}, legacy={legacy_cancelled:?}"
            );
            assert_eq!(
                mixed_retry_block(&upload_snapshot, &row.for_v1_ipc()),
                Some(expected_block),
                "for_v1_ipc() must report the exact same PendingCleanup block"
            );
            let confirm = MixedRetryConfirmation {
                format: "cshell.mixed-retry".into(),
                version: 1,
                run_id: upload_snapshot.id(),
                snapshot_sha256: *upload_snapshot.fingerprint(),
                targets: vec![MixedTargetRevision {
                    host_id: host,
                    revision: row.revision,
                }],
                confirm_unknown: false,
                confirm_file_replay: true,
            };
            assert_eq!(
                MixedTaskSnapshot::retry(&upload_snapshot, &[row], &confirm, "op".into(), 60),
                Err(TaskError::UnsafeRetry)
            );
        }

        // 2) Download in CleanupRequired with Unknown origin stays UncertainFile and blocks retry.
        let base = crate::tasks::tests::fixture(1).unwrap();
        let download_host = base.targets().targets()[0].id;
        let download_snapshot = MixedTaskSnapshot::new(
            MixedTaskDefinition {
                name: "mixed-download-cleanup-required".into(),
                steps: vec![MixedTaskAction::Download {
                    definition: BatchDownloadDefinition {
                        publication_policy: None,
                        name: "dl".into(),
                        remote_source: "/srv/file".into(),
                        local_directory: std::env::temp_dir()
                            .join("cshell-mixed-dl-block")
                            .to_string_lossy()
                            .into_owned(),
                        local_name: "file.bin".into(),
                        maximum_bytes: 1024,
                        concurrency: 1,
                        queue_timeout_ms: 5_000,
                        connect_timeout_ms: 5_000,
                        transfer_timeout_ms: 5_000,
                    },
                }],
                policy: MixedTaskPolicy {
                    concurrency: 1,
                    queue_timeout_ms: 5_000,
                    total_timeout_ms: 5_000,
                    rollout: None,
                },
            },
            base.targets().clone(),
            "op".into(),
            10,
        )
        .unwrap();
        let mut dl_row = MixedTargetRun::initial(&download_snapshot, download_host).unwrap();
        dl_row.revision = 4;
        dl_row.state = MixedTaskState::Failed;
        dl_row.reason = Some(MixedStopReason::ChildFailed);
        dl_row.steps[0].state = MixedTaskState::Failed;
        if let MixedReceipt::Download { row: child } = &mut dl_row.steps[0].receipt {
            child.revision = 5;
            child.phase = DownloadPhase::CleanupRequired;
            child.intent = DownloadIntent::Cleanup;
            child.content = Some(DownloadContent {
                size: 16,
                sha256: Sha256::digest(b"0123456789abcdef").into(),
            });
            child.bytes = 16;
            child.temporary_owned = true;
            child.cleanup_origin = Some(CleanupPriorPhase::Unknown);
            child.cleanup_error = Some(DownloadReason::Cleanup);
            child.reason = Some(DownloadReason::SourceChanged);
        }
        dl_row.validate(&download_snapshot).unwrap();
        assert_eq!(
            mixed_retry_block(&download_snapshot, &dl_row),
            Some(MixedRetryBlock::PendingCleanup)
        );
        assert_eq!(
            mixed_retry_block(&download_snapshot, &dl_row.for_v1_ipc()),
            Some(MixedRetryBlock::PendingCleanup)
        );

        // 3) Recover preserves already-persisted ChildFailed / ChildUnknown reasons when child was not active,
        //    and stamps Restarted when interrupting an active child.
        let mut persisted_failed = MixedTargetRun::initial(&upload_snapshot, host).unwrap();
        persisted_failed.revision = 3;
        persisted_failed.state = MixedTaskState::Running;
        persisted_failed.steps[0].state = MixedTaskState::Running;
        if let MixedReceipt::Upload { row: child } = &mut persisted_failed.steps[0].receipt {
            child.revision = 4;
            child.phase = UploadPhase::Failed;
            child.intent = UploadIntent::Verify;
            child.temporary_owned = true;
            child.reason = Some(UploadReason::Checksum);
        }
        let patch = persisted_failed
            .prepare(&upload_snapshot, MixedTargetAction::Recover(None), 40)
            .unwrap();
        assert_eq!(patch.after().state, MixedTaskState::Failed);
        assert_eq!(patch.after().reason, Some(MixedStopReason::ChildFailed));

        let mut active_child = MixedTargetRun::initial(&upload_snapshot, host).unwrap();
        active_child.revision = 3;
        active_child.state = MixedTaskState::Running;
        active_child.steps[0].state = MixedTaskState::Running;
        if let MixedReceipt::Upload { row: child } = &mut active_child.steps[0].receipt {
            child.revision = 4;
            child.phase = UploadPhase::Writing;
            child.intent = UploadIntent::Write;
            child.temporary_owned = true;
        }
        let patch = active_child
            .prepare(&upload_snapshot, MixedTargetAction::Recover(None), 40)
            .unwrap();
        assert_eq!(patch.after().state, MixedTaskState::Unknown);
        assert_eq!(patch.after().reason, Some(MixedStopReason::Restarted));
    }
}
