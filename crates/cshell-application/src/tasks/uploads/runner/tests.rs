// Test fixtures deliberately panic on failed setup and mutate defaults for individual cases.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::field_reassign_with_default
)]

use super::*;
use std::sync::Mutex;

#[derive(Debug)]
struct Repository {
    snapshot: BatchUploadSnapshot,
    rows: Mutex<Vec<UploadTarget>>,
}
#[async_trait]
impl UploadRepository for Repository {
    async fn list_uploads(
        &self,
        _: Option<TaskRunId>,
        _: usize,
    ) -> Result<Vec<UploadRunSummary>, UploadRepositoryError> {
        Ok(Vec::new())
    }
    async fn create_upload(&self, _: &BatchUploadSnapshot) -> Result<(), UploadRepositoryError> {
        Err(UploadRepositoryError::Conflict)
    }
    async fn load_upload(
        &self,
        id: TaskRunId,
    ) -> Result<Option<(BatchUploadSnapshot, Vec<UploadTarget>)>, UploadRepositoryError> {
        Ok((id == self.snapshot.id)
            .then(|| (self.snapshot.clone(), self.rows.lock().unwrap().clone())))
    }
    async fn commit_upload_target(
        &self,
        expected: &UploadTarget,
        next: &UploadTarget,
    ) -> Result<(), UploadRepositoryError> {
        expected
            .validate_next(next, &self.snapshot)
            .map_err(|_| UploadRepositoryError::Corrupt)?;
        let mut rows = self.rows.lock().unwrap();
        let row = rows
            .iter_mut()
            .find(|r| r.host_id == expected.host_id)
            .ok_or(UploadRepositoryError::Missing)?;
        if row != expected {
            return Err(UploadRepositoryError::Conflict);
        }
        *row = next.clone();
        Ok(())
    }
}

#[derive(Debug)]
struct Executor {
    calls: Mutex<Vec<HostId>>,
    entered: tokio::sync::Notify,
    release: tokio::sync::Notify,
}
#[async_trait]
impl UploadExecutor for Executor {
    async fn source(&self, _: &BatchUploadSnapshot) -> Result<Box<dyn UploadSource>, UploadReason> {
        panic!("a failed connection must never read the upload source")
    }
    async fn connect(
        &self,
        _: &BatchUploadSnapshot,
        host: HostId,
        _: TaskCancellation,
    ) -> Result<Box<dyn UploadRemote>, UploadReason> {
        let first = {
            let mut calls = self.calls.lock().unwrap();
            calls.push(host);
            calls.len() == 1
        };
        if first {
            self.entered.notify_one();
            self.release.notified().await;
        }
        Err(UploadReason::Connection)
    }
}

fn fixture() -> (Arc<Repository>, Arc<Executor>, BatchUploadRunner) {
    let targets = crate::tasks::tests::fixture(2).unwrap().targets().clone();
    let clock = Arc::new(SystemTaskClock::new().unwrap());
    let snapshot = BatchUploadSnapshot::new(
        BatchUploadDefinition {
            publication_policy: None,
            name: "queue deadline".into(),
            local_source: std::env::temp_dir()
                .join("cshell-upload-source")
                .to_str()
                .unwrap()
                .into(),
            remote_destination: "/srv/upload".into(),
            size: 0,
            sha256: Sha256::digest([]).into(),
            concurrency: 1,
            queue_timeout_ms: 100,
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
        .map(|host| UploadTarget::initial(&snapshot, host.id))
        .collect();
    let repository = Arc::new(Repository {
        snapshot,
        rows: Mutex::new(rows),
    });
    let executor = Arc::new(Executor {
        calls: Mutex::new(Vec::new()),
        entered: tokio::sync::Notify::new(),
        release: tokio::sync::Notify::new(),
    });
    let runner = BatchUploadRunner::new(
        repository.clone(),
        executor.clone(),
        TaskResourceBudget::new(TaskResourceLimits::default()).unwrap(),
        clock,
    );
    (repository, executor, runner)
}

#[tokio::test]
async fn waiting_for_a_batch_slot_counts_towards_upload_queue_timeout() {
    let (repository, executor, runner) = fixture();
    let id = repository.snapshot.id;
    let running =
        tokio::spawn(async move { runner.run(id, true, TaskCancellation::detached()).await });
    tokio::time::timeout(Duration::from_secs(2), executor.entered.notified())
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(150)).await;
    executor.release.notify_one();
    tokio::time::timeout(Duration::from_secs(2), running)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let calls = executor.calls.lock().unwrap();
    assert_eq!(calls.len(), 1, "an expired target must never connect");
    let rows = repository.rows.lock().unwrap();
    assert_eq!(rows[0].host_id, calls[0]);
    assert_eq!(rows[0].reason, Some(UploadReason::Connection));
    assert_eq!(rows[1].phase, UploadPhase::Failed);
    assert_eq!(rows[1].reason, Some(UploadReason::Timeout));
    assert!(!rows[1].temporary_owned);
}

#[tokio::test]
async fn expired_upload_queue_deadline_wins_even_when_a_resource_is_available() {
    let (repository, executor, runner) = fixture();
    let row = repository.rows.lock().unwrap()[0].clone();
    runner
        .target(
            &repository.snapshot,
            row,
            false,
            TaskCancellation::detached(),
            tokio::time::Instant::now() - Duration::from_millis(150),
        )
        .await
        .unwrap();
    assert!(executor.calls.lock().unwrap().is_empty());
    assert_eq!(
        repository.rows.lock().unwrap()[0].reason,
        Some(UploadReason::Timeout)
    );
}

#[derive(Debug)]
struct CleanupRemote {
    destination: UploadContent,
    fail_cleanup: bool,
}

#[async_trait]
impl UploadRemote for CleanupRemote {
    async fn preflight(&mut self, _: &str, _: &str) -> Result<(), UploadReason> {
        Err(UploadReason::Unsupported)
    }
    async fn create(&mut self, _: &str) -> Result<(), UploadReason> {
        Err(UploadReason::Unsupported)
    }
    async fn reopen(&mut self, _: &str) -> Result<u64, UploadReason> {
        Err(UploadReason::Unsupported)
    }
    async fn read(&mut self, _: &str, _: u64, _: usize) -> Result<Vec<u8>, UploadReason> {
        Err(UploadReason::Unsupported)
    }
    async fn write(&mut self, _: u64, _: &[u8]) -> Result<(), UploadReason> {
        Err(UploadReason::Unsupported)
    }
    async fn verify(&mut self, _: &str) -> Result<UploadContent, UploadReason> {
        Err(UploadReason::Unsupported)
    }
    async fn publish(&mut self, _: &str, _: &str) -> Result<(), UploadReason> {
        Err(UploadReason::Unsupported)
    }
    async fn cleanup(&mut self, _: &str) -> Result<(), UploadReason> {
        if self.fail_cleanup {
            Err(UploadReason::Cleanup)
        } else {
            Ok(())
        }
    }
    async fn probe(&mut self, _: &str, _: &str) -> Result<UploadProbe, UploadReason> {
        Ok(UploadProbe {
            temporary: None,
            destination: Some(self.destination),
        })
    }
    async fn close(&mut self) {}
}

#[tokio::test]
async fn adoption_and_cancelled_cleanup_keep_their_results_after_retry() {
    for adopt in [true, false] {
        let (repository, _, runner) = fixture();
        let snapshot = &repository.snapshot;
        let mut row = {
            let mut rows = repository.rows.lock().unwrap();
            let row = &mut rows[0];
            row.temporary_owned = true;
            if adopt {
                row.phase = UploadPhase::Unknown;
                row.intent = UploadIntent::Publish;
                row.verified = true;
            } else {
                row.phase = UploadPhase::Cancelled;
                row.reason = Some(UploadReason::Cancelled);
            }
            row.clone()
        };
        let mut remote = CleanupRemote {
            destination: UploadContent {
                size: snapshot.definition.size,
                sha256: snapshot.definition.sha256,
            },
            fail_cleanup: true,
        };
        assert_eq!(
            runner
                .resolve_remote(snapshot, &mut row, adopt, &mut remote)
                .await,
            Err(UploadRepositoryError::Unavailable)
        );
        assert_eq!(row.phase, UploadPhase::CleanupRequired);
        assert_eq!(row.cleanup_error, Some(UploadReason::Cleanup));
        assert_eq!(
            row.reason,
            Some(if adopt {
                UploadReason::Cleanup
            } else {
                UploadReason::Cancelled
            })
        );

        let saved = crate::tasks::encode_upload_target(&row).unwrap();
        let mut reloaded = crate::tasks::decode_upload_target(&saved, snapshot).unwrap();
        assert_eq!(reloaded.cleanup_error, Some(UploadReason::Cleanup));
        remote.fail_cleanup = false;
        runner
            .resolve_remote(snapshot, &mut reloaded, false, &mut remote)
            .await
            .unwrap();
        assert!(reloaded.temporary_cleaned);
        assert_eq!(reloaded.cleanup_error, None);
        assert_eq!(reloaded.cleanup_origin, None);
        assert_eq!(reloaded.cleanup_cancelled, None);
        assert_eq!(
            reloaded.reason,
            if adopt {
                None
            } else {
                Some(UploadReason::Cancelled)
            }
        );
        assert_eq!(
            reloaded.phase,
            if adopt {
                UploadPhase::Succeeded
            } else {
                UploadPhase::Cancelled
            },
        );
    }
}

#[tokio::test]
async fn upload_checksum_failure_reason_survives_first_and_retried_cleanup() {
    for fail_first in [false, true] {
        let (repository, _, runner) = fixture();
        let snapshot = &repository.snapshot;
        let mut row = {
            let mut rows = repository.rows.lock().unwrap();
            let row = &mut rows[0];
            row.temporary_owned = true;
            row.phase = UploadPhase::Failed;
            row.intent = UploadIntent::Verify;
            row.reason = Some(UploadReason::Checksum);
            row.clone()
        };
        let mut remote = CleanupRemote {
            destination: UploadContent {
                size: snapshot.definition.size,
                sha256: snapshot.definition.sha256,
            },
            fail_cleanup: fail_first,
        };
        if fail_first {
            assert_eq!(
                runner
                    .resolve_remote(snapshot, &mut row, false, &mut remote)
                    .await,
                Err(UploadRepositoryError::Unavailable)
            );
            assert_eq!(row.phase, UploadPhase::CleanupRequired);
            assert_eq!(row.reason, Some(UploadReason::Checksum));
            assert_eq!(row.cleanup_error, Some(UploadReason::Cleanup));
            assert_eq!(row.cleanup_origin, Some(CleanupPriorPhase::Failed));
            assert_eq!(row.cleanup_cancelled, None);
            let saved = crate::tasks::encode_upload_target(&row).unwrap();
            row = crate::tasks::decode_upload_target(&saved, snapshot).unwrap();
            assert_eq!(row.cleanup_error, Some(UploadReason::Cleanup));
            assert_eq!(row.cleanup_origin, Some(CleanupPriorPhase::Failed));
            remote.fail_cleanup = false;
        }
        runner
            .resolve_remote(snapshot, &mut row, false, &mut remote)
            .await
            .unwrap();
        assert_eq!(row.phase, UploadPhase::Failed);
        assert!(row.temporary_cleaned);
        assert_eq!(row.reason, Some(UploadReason::Checksum));
        assert_eq!(row.cleanup_origin, None);
        assert_eq!(row.cleanup_cancelled, None);
        assert_eq!(row.cleanup_error, None);
    }
}

#[tokio::test]
async fn legacy_upload_cleanup_preserves_evidence_and_keeps_ambiguous_records_unknown() {
    let cases = [
        // Legacy cancellation marker preserves Cancelled.
        (
            false,
            Some(true),
            Some(UploadReason::Cancelled),
            UploadPhase::Cancelled,
        ),
        // Ambiguous legacy `Some(false)` or `None` cannot distinguish Failed from Unknown.
        (
            false,
            Some(false),
            Some(UploadReason::Checksum),
            UploadPhase::Unknown,
        ),
        (
            false,
            Some(false),
            Some(UploadReason::SourceChanged),
            UploadPhase::Unknown,
        ),
        (
            false,
            None,
            Some(UploadReason::Checksum),
            UploadPhase::Unknown,
        ),
        (
            true,
            None,
            Some(UploadReason::Checksum),
            UploadPhase::Unknown,
        ),
        (
            false,
            None,
            Some(UploadReason::Transport),
            UploadPhase::Unknown,
        ),
        (
            false,
            None,
            Some(UploadReason::Timeout),
            UploadPhase::Unknown,
        ),
        (
            false,
            None,
            Some(UploadReason::Cancelled),
            UploadPhase::Unknown,
        ),
        (
            false,
            None,
            Some(UploadReason::Cleanup),
            UploadPhase::Unknown,
        ),
        (
            false,
            None,
            Some(UploadReason::Restarted),
            UploadPhase::Unknown,
        ),
        (false, None, None, UploadPhase::Unknown),
    ];
    for (verified, legacy_cancelled, reason, expected_phase) in cases {
        let (repository, _, runner) = fixture();
        let snapshot = &repository.snapshot;
        let mut row = {
            let mut rows = repository.rows.lock().unwrap();
            let row = &mut rows[0];
            row.temporary_owned = true;
            row.verified = verified;
            row.bytes = snapshot.definition.size;
            row.phase = UploadPhase::CleanupRequired;
            row.intent = UploadIntent::Cleanup;
            row.cleanup_origin = None;
            row.cleanup_cancelled = legacy_cancelled;
            row.reason = reason;
            row.clone()
        };
        let mut remote = CleanupRemote {
            destination: UploadContent {
                size: snapshot.definition.size,
                sha256: snapshot.definition.sha256,
            },
            fail_cleanup: false,
        };
        runner
            .resolve_remote(snapshot, &mut row, false, &mut remote)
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
    }
}

#[derive(Debug)]
struct MemoryUploadSource(Vec<u8>);
#[async_trait]
impl UploadSource for MemoryUploadSource {
    async fn read(&mut self, offset: u64, limit: usize) -> Result<Vec<u8>, UploadReason> {
        let start = usize::try_from(offset).unwrap();
        let end = (start + limit).min(self.0.len());
        Ok(self.0[start..end].to_vec())
    }
}

#[derive(Debug)]
struct MismatchedPrefixRemote {
    remote_prefix: Vec<u8>,
    fail_cleanup: bool,
}
#[async_trait]
impl UploadRemote for MismatchedPrefixRemote {
    async fn preflight(&mut self, _: &str, _: &str) -> Result<(), UploadReason> {
        Ok(())
    }
    async fn create(&mut self, _: &str) -> Result<(), UploadReason> {
        Err(UploadReason::Unsupported)
    }
    async fn reopen(&mut self, _: &str) -> Result<u64, UploadReason> {
        Ok(self.remote_prefix.len() as u64)
    }
    async fn read(&mut self, _: &str, offset: u64, limit: usize) -> Result<Vec<u8>, UploadReason> {
        let start = usize::try_from(offset).unwrap();
        let end = (start + limit).min(self.remote_prefix.len());
        Ok(self.remote_prefix[start..end].to_vec())
    }
    async fn write(&mut self, _: u64, _: &[u8]) -> Result<(), UploadReason> {
        Err(UploadReason::Unsupported)
    }
    async fn verify(&mut self, _: &str) -> Result<UploadContent, UploadReason> {
        Err(UploadReason::Unsupported)
    }
    async fn publish(&mut self, _: &str, _: &str) -> Result<(), UploadReason> {
        Err(UploadReason::Unsupported)
    }
    async fn cleanup(&mut self, _: &str) -> Result<(), UploadReason> {
        if self.fail_cleanup {
            Err(UploadReason::Cleanup)
        } else {
            Ok(())
        }
    }
    async fn probe(&mut self, _: &str, _: &str) -> Result<UploadProbe, UploadReason> {
        Ok(UploadProbe {
            temporary: None,
            destination: None,
        })
    }
    async fn close(&mut self) {}
}

#[derive(Debug)]
struct ResumeMismatchExecutor {
    source_bytes: Vec<u8>,
    remote_prefix: Vec<u8>,
    fail_cleanup: std::sync::atomic::AtomicBool,
}
#[async_trait]
impl UploadExecutor for ResumeMismatchExecutor {
    async fn source(&self, _: &BatchUploadSnapshot) -> Result<Box<dyn UploadSource>, UploadReason> {
        Ok(Box::new(MemoryUploadSource(self.source_bytes.clone())))
    }
    async fn connect(
        &self,
        _: &BatchUploadSnapshot,
        _: HostId,
        _: TaskCancellation,
    ) -> Result<Box<dyn UploadRemote>, UploadReason> {
        Ok(Box::new(MismatchedPrefixRemote {
            remote_prefix: self.remote_prefix.clone(),
            fail_cleanup: self.fail_cleanup.load(std::sync::atomic::Ordering::Acquire),
        }))
    }
}

#[tokio::test]
async fn unknown_upload_after_resume_checksum_mismatch_stays_unknown_through_cleanup_and_blocks_mixed_retry()
 {
    for mode in [
        "direct",
        "interrupted_new",
        "interrupted_legacy_none",
        "interrupted_legacy_false",
    ] {
        let payload = b"0123456789abcdef".to_vec();
        let targets = crate::tasks::tests::fixture(1).unwrap().targets().clone();
        let host = targets.targets()[0].id;
        let clock = Arc::new(SystemTaskClock::new().unwrap());
        let snapshot = BatchUploadSnapshot::new(
            BatchUploadDefinition {
                publication_policy: None,
                name: "resume-mismatch-cleanup".into(),
                local_source: std::env::temp_dir()
                    .join("cshell-upload-mismatch")
                    .to_string_lossy()
                    .into_owned(),
                remote_destination: "/srv/upload".into(),
                size: payload.len() as u64,
                sha256: Sha256::digest(&payload).into(),
                concurrency: 1,
                queue_timeout_ms: 5_000,
                connect_timeout_ms: 5_000,
                transfer_timeout_ms: 5_000,
            },
            targets.clone(),
            clock.now_ms().unwrap(),
        )
        .unwrap();
        let mut initial = UploadTarget::initial(&snapshot, host);
        initial.revision = 2;
        initial.phase = UploadPhase::Unknown;
        initial.intent = UploadIntent::Write;
        initial.bytes = 4;
        initial.temporary_owned = true;
        initial.reason = Some(UploadReason::Transport);
        let repository = Arc::new(Repository {
            snapshot: snapshot.clone(),
            rows: Mutex::new(vec![initial.clone()]),
        });
        let executor = Arc::new(ResumeMismatchExecutor {
            source_bytes: payload.clone(),
            remote_prefix: b"XXXX".to_vec(),
            fail_cleanup: std::sync::atomic::AtomicBool::new(mode != "direct"),
        });
        let runner = BatchUploadRunner::new(
            repository.clone(),
            executor.clone(),
            TaskResourceBudget::new(TaskResourceLimits::default()).unwrap(),
            clock,
        );

        // Real resume hits prefix Checksum mismatch before re-entering Writing; phase stays Unknown.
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
        assert_eq!(after_resume.phase, UploadPhase::Unknown, "mode={mode}");
        assert_eq!(
            after_resume.reason,
            Some(UploadReason::Checksum),
            "mode={mode}"
        );

        if mode == "direct" {
            runner
                .resolve_controlled(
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
                    .resolve_controlled(
                        snapshot.id,
                        host,
                        after_resume.revision,
                        true,
                        false,
                        TaskCancellation::detached(),
                    )
                    .await,
                Err(UploadRepositoryError::Unavailable)
            );
            let mut interrupted = repository.rows.lock().unwrap()[0].clone();
            assert_eq!(interrupted.phase, UploadPhase::CleanupRequired);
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
                .resolve_controlled(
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
        assert_eq!(cleaned.phase, UploadPhase::Unknown, "mode={mode}");
        assert!(cleaned.temporary_cleaned, "mode={mode}");
        assert_eq!(cleaned.reason, Some(UploadReason::Checksum), "mode={mode}");
        assert_eq!(cleaned.cleanup_origin, None, "mode={mode}");
        assert_eq!(cleaned.cleanup_cancelled, None, "mode={mode}");

        // In a mixed plan, this cleaned Unknown receipt MUST stay UncertainFile and block retry.
        let mixed_snapshot = MixedTaskSnapshot::new(
            MixedTaskDefinition {
                name: "mixed-upload-unknown".into(),
                steps: vec![MixedTaskAction::Upload {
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
        if let MixedReceipt::Upload { row } = &mut mixed_row.steps[0].receipt {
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
async fn upload_resume_rejects_temporary_cleaned_before_connecting() {
    let (repository, executor, runner) = fixture();
    let snapshot = repository.snapshot.clone();
    let host = snapshot.targets.targets()[0].id;
    let cleaned_row = {
        let mut rows = repository.rows.lock().unwrap();
        let row = &mut rows[0];
        row.revision = 3;
        row.phase = UploadPhase::Unknown;
        row.intent = UploadIntent::Cleanup;
        row.temporary_owned = true;
        row.temporary_cleaned = true;
        row.verified = false;
        row.committed = false;
        row.reason = Some(UploadReason::Cleanup);
        row.clone()
    };
    assert!(!cleaned_row.can_resume());
    assert_eq!(
        runner
            .resume(
                snapshot.id,
                host,
                cleaned_row.revision,
                true,
                TaskCancellation::detached(),
            )
            .await,
        Err(UploadRepositoryError::Conflict)
    );
    assert!(
        executor.calls.lock().unwrap().is_empty(),
        "resume must reject cleaned upload before opening a connection"
    );

    // State machine must also reject Unknown -> Writing / CleanupRequired once temporary_cleaned.
    let mut to_writing = cleaned_row.clone();
    to_writing.revision += 1;
    to_writing.phase = UploadPhase::Writing;
    to_writing.intent = UploadIntent::Write;
    assert_eq!(
        cleaned_row.validate_next(&to_writing, &snapshot),
        Err(TaskError::Transition)
    );
    let mut to_cleanup = cleaned_row.clone();
    to_cleanup.revision += 1;
    to_cleanup.phase = UploadPhase::CleanupRequired;
    assert_eq!(
        cleaned_row.validate_next(&to_cleanup, &snapshot),
        Err(TaskError::Transition)
    );
}

#[tokio::test]
async fn upload_connect_cancel_and_resume_failure_checkpoint_expected_phases() {
    let (repository, _, runner) = fixture();
    let snapshot = repository.snapshot.clone();

    // 1) Cancelling a Pending upload during connect/queue marks Cancelled (not Failed).
    let mut row = repository.rows.lock().unwrap()[0].clone();
    runner
        .fail(&snapshot, &mut row, UploadReason::Cancelled)
        .await
        .unwrap();
    let stored = repository.rows.lock().unwrap()[0].clone();
    assert_eq!(stored.phase, UploadPhase::Cancelled);
    assert_eq!(stored.reason, Some(UploadReason::Cancelled));

    // 2) Resume of an Unknown upload that hits a pre-transfer cancellation checkpoints reason & revision.
    let (repository, _, runner) = fixture();
    let snapshot = repository.snapshot.clone();
    let host = snapshot.targets.targets()[0].id;
    let unknown_rev = {
        let mut rows = repository.rows.lock().unwrap();
        let row = &mut rows[0];
        row.revision = 3;
        row.phase = UploadPhase::Unknown;
        row.intent = UploadIntent::Write;
        row.temporary_owned = true;
        row.reason = Some(UploadReason::Restarted);
        row.revision
    };
    let cancel = TaskCancellation::detached();
    cancel.cancel(TaskStopReason::UserCancelled);
    runner
        .resume(snapshot.id, host, unknown_rev, true, cancel)
        .await
        .unwrap();
    let updated = repository.rows.lock().unwrap()[0].clone();
    assert_eq!(updated.phase, UploadPhase::Unknown);
    assert_eq!(updated.reason, Some(UploadReason::Cancelled));
    assert_eq!(updated.revision, unknown_rev + 1);

    // 3) fail() reloads after a mid-checkpoint Conflict from cancelled transfer().
    let stale_row = updated.clone();
    let mut advanced = stale_row.clone();
    advanced.revision += 1;
    advanced.phase = UploadPhase::Writing;
    advanced.intent = UploadIntent::Write;
    repository
        .commit_upload_target(&stale_row, &advanced)
        .await
        .unwrap();
    let mut caller_row = stale_row;
    runner
        .fail(&snapshot, &mut caller_row, UploadReason::Timeout)
        .await
        .unwrap();
    let final_row = repository.rows.lock().unwrap()[0].clone();
    assert_eq!(final_row.phase, UploadPhase::Unknown);
    assert_eq!(final_row.reason, Some(UploadReason::Timeout));
    assert_eq!(final_row.revision, advanced.revision + 1);
}
