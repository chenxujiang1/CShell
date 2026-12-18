use crate::{
    LocalSessionError, LocalSessionExit, LocalTerminalHandle, LocalTerminalSession,
    TerminalFrameSubscription,
};
use cshell_domain::{InputAction, ProfileId, SessionId, TerminalSize};
use cshell_ipc::{
    FullFrame, HistorySearchCodecError, HistorySearchDirection as IpcHistorySearchDirection,
    HistorySearchRequest as IpcHistorySearchRequest, LogPageCodecError, LogPageRequest,
    SnapshotRequest,
};
use cshell_local::LocalProfile;
use cshell_output_store::{
    HistorySearchCursor, HistorySearchDirection, HistorySearchError, HistorySearchOptions,
    HistorySearchRequest, HistorySearchResult, JournalError, JournalStyledLogPage,
};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock, TryLockError};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum SessionRegistryError {
    #[error("cannot prepare terminal journal directory: {0}")]
    JournalDirectory(std::io::Error),
    #[error(transparent)]
    Session(#[from] LocalSessionError),
    #[error("terminal session {0} does not exist")]
    UnknownSession(SessionId),
    #[error("terminal session {0} has no snapshot")]
    SnapshotUnavailable(SessionId),
    #[error("IPC session ID must contain exactly 16 bytes, got {0}")]
    InvalidSessionIdLength(usize),
    #[error("terminal size {rows}x{cols} is outside the supported range")]
    InvalidTerminalSize { rows: u32, cols: u32 },
    #[error(transparent)]
    Journal(#[from] JournalError),
    #[error(transparent)]
    LogPageProtocol(#[from] LogPageCodecError),
    #[error(transparent)]
    HistorySearchProtocol(#[from] HistorySearchCodecError),
    #[error(transparent)]
    HistorySearch(#[from] HistorySearchError),
}

#[derive(Debug)]
struct ManagedLocalLifecycle {
    session: LocalTerminalSession,
    exit: Option<LocalSessionExit>,
}

#[derive(Debug)]
struct ManagedLocalSession {
    title: String,
    profile_id: Option<ProfileId>,
    local_program: String,
    local_wsl_distro: Option<String>,
    launch_detail: Option<String>,
    close_policy: cshell_domain::LocalClosePolicy,
    handle: LocalTerminalHandle,
    line_index: cshell_output_store::JournalLineIndex,
    lifecycle: Mutex<ManagedLocalLifecycle>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LocalSessionInfo {
    pub session_id: SessionId,
    pub title: String,
    pub profile_id: Option<ProfileId>,
    pub local_program: String,
    pub local_wsl_distro: Option<String>,
    pub launch_detail: Option<String>,
    pub running: bool,
    pub generation: u64,
}

/// A GUI/CLI attachment that never owns the daemon session itself.
///
/// Dropping every attachment leaves the registered PTY running. A later client can
/// attach again and request the latest complete terminal frame.
#[derive(Clone, Debug)]
pub struct LocalSessionAttachment {
    session_id: SessionId,
    handle: LocalTerminalHandle,
}

impl LocalSessionAttachment {
    #[must_use]
    pub const fn session_id(&self) -> SessionId {
        self.session_id
    }

    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.handle.is_closed()
    }

    pub fn send_input(&self, action: &InputAction) -> Result<(), LocalSessionError> {
        self.handle.send_input(action)
    }

    pub fn resize(&self, size: TerminalSize) -> Result<(), LocalSessionError> {
        self.handle.resize(size)
    }

    pub fn full_frame(&self) -> Result<FullFrame, SessionRegistryError> {
        let snapshot = self
            .handle
            .snapshots()
            .latest()
            .ok_or(SessionRegistryError::SnapshotUnavailable(self.session_id))?;
        Ok(FullFrame::from_terminal_snapshot(
            self.session_id,
            &snapshot,
        ))
    }

    /// Returns the latest-frame notification source without transferring session ownership.
    #[must_use]
    pub fn snapshots(&self) -> crate::LatestSnapshot {
        self.handle.snapshots()
    }
}

/// Daemon session directory with short global lock scope and per-session locking.
#[derive(Debug)]
pub struct LocalSessionRegistry {
    journal_root: PathBuf,
    ingress_capacity: usize,
    #[cfg(unix)]
    guardian_executable: Option<PathBuf>,
    sessions: RwLock<BTreeMap<SessionId, Arc<ManagedLocalSession>>>,
}

impl LocalSessionRegistry {
    pub fn new(
        journal_root: impl AsRef<Path>,
        ingress_capacity: usize,
    ) -> Result<Self, SessionRegistryError> {
        let journal_root = journal_root.as_ref().to_path_buf();
        std::fs::create_dir_all(&journal_root).map_err(SessionRegistryError::JournalDirectory)?;
        Ok(Self {
            journal_root,
            ingress_capacity: ingress_capacity.max(1),
            #[cfg(unix)]
            guardian_executable: None,
            sessions: RwLock::new(BTreeMap::new()),
        })
    }

    #[cfg(unix)]
    pub fn new_with_guardian(
        journal_root: impl AsRef<Path>,
        ingress_capacity: usize,
        guardian_executable: impl AsRef<Path>,
    ) -> Result<Self, SessionRegistryError> {
        let mut registry = Self::new(journal_root, ingress_capacity)?;
        registry.guardian_executable = Some(guardian_executable.as_ref().to_path_buf());
        Ok(registry)
    }

    pub fn spawn_local(
        &self,
        profile: &LocalProfile,
        size: TerminalSize,
    ) -> Result<LocalSessionAttachment, SessionRegistryError> {
        self.spawn_local_inner(
            profile,
            size,
            None,
            None,
            cshell_domain::LocalClosePolicy::KeepAlive,
            true,
        )
    }

    pub fn spawn_saved_local(
        &self,
        profile_id: ProfileId,
        profile: &LocalProfile,
        size: TerminalSize,
        close_policy: cshell_domain::LocalClosePolicy,
    ) -> Result<LocalSessionInfo, SessionRegistryError> {
        self.spawn_saved_local_configured(profile_id, profile, size, close_policy, true)
    }

    pub(crate) fn spawn_saved_local_configured(
        &self,
        profile_id: ProfileId,
        profile: &LocalProfile,
        size: TerminalSize,
        close_policy: cshell_domain::LocalClosePolicy,
        logging: bool,
    ) -> Result<LocalSessionInfo, SessionRegistryError> {
        let mut profile = profile.clone();
        let launch_detail = if matches!(&profile.cwd_policy, cshell_local::WorkingDirectoryPolicy::Explicit(path) if !path.is_dir())
        {
            let home = cshell_local::home_directory().ok_or_else(|| {
                LocalSessionError::from(cshell_local::LocalPtyError::InvalidProfile(
                    "configured directory and home directory are unavailable",
                ))
            })?;
            let detail = format!(
                "Configured working directory is unavailable; using home directory: {}",
                home.display()
            );
            profile.cwd_policy = cshell_local::WorkingDirectoryPolicy::Explicit(home);
            Some(detail)
        } else {
            None
        };
        let launch_detail = if !logging {
            Some(match launch_detail {
                Some(detail) => format!("{detail}; output recording is disabled for this session"),
                None => "Output recording is disabled for this session".into(),
            })
        } else {
            launch_detail
        };
        let attachment = self.spawn_local_inner(
            &profile,
            size,
            Some(profile_id),
            launch_detail,
            close_policy,
            logging,
        )?;
        self.session_info(attachment.session_id())
    }

    fn spawn_local_inner(
        &self,
        profile: &LocalProfile,
        size: TerminalSize,
        profile_id: Option<ProfileId>,
        launch_detail: Option<String>,
        close_policy: cshell_domain::LocalClosePolicy,
        logging: bool,
    ) -> Result<LocalSessionAttachment, SessionRegistryError> {
        let size = validated_terminal_size(u32::from(size.rows), u32::from(size.cols))?;
        let session_id = SessionId::new();
        let journal_path = self.journal_path(session_id);
        #[cfg(unix)]
        let guardian = self.guardian_executable.as_deref();
        #[cfg(windows)]
        let guardian = None;
        let session = LocalTerminalSession::spawn_configured(
            profile,
            size,
            &journal_path,
            self.ingress_capacity,
            guardian,
            logging,
        )?;
        let handle = session.handle();
        let line_index = session.line_index();
        let attachment = LocalSessionAttachment {
            session_id,
            handle: handle.clone(),
        };
        let (local_program, local_wsl_distro) = capture_local_launch_metadata(profile);
        let managed = Arc::new(ManagedLocalSession {
            title: profile.name.clone(),
            profile_id,
            local_program,
            local_wsl_distro,
            launch_detail,
            close_policy,
            handle,
            line_index,
            lifecycle: Mutex::new(ManagedLocalLifecycle {
                session,
                exit: None,
            }),
        });
        self.sessions
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(session_id, managed);
        Ok(attachment)
    }

    pub fn spawn_local_info(
        &self,
        profile: &LocalProfile,
        rows: u32,
        cols: u32,
    ) -> Result<LocalSessionInfo, SessionRegistryError> {
        let size = validated_terminal_size(rows, cols)?;
        let attachment = self.spawn_local(profile, size)?;
        self.session_info(attachment.session_id())
    }

    pub fn spawn_platform_default(
        &self,
        rows: u32,
        cols: u32,
    ) -> Result<LocalSessionInfo, SessionRegistryError> {
        self.spawn_local_info(&LocalProfile::platform_default(), rows, cols)
    }

    pub fn attach(
        &self,
        session_id: SessionId,
    ) -> Result<LocalSessionAttachment, SessionRegistryError> {
        let managed = self.lookup(session_id)?;
        Ok(LocalSessionAttachment {
            session_id,
            handle: managed.handle.clone(),
        })
    }

    /// Resolves an IPC recovery request to the latest complete frame.
    pub fn fulfill_snapshot_request(
        &self,
        request: &SnapshotRequest,
    ) -> Result<FullFrame, SessionRegistryError> {
        self.attach(Self::request_session_id(request)?)?
            .full_frame()
    }

    pub fn subscribe_request(
        &self,
        request: &SnapshotRequest,
    ) -> Result<TerminalFrameSubscription, SessionRegistryError> {
        self.subscribe(Self::request_session_id(request)?)
    }

    pub fn subscribe(
        &self,
        session_id: SessionId,
    ) -> Result<TerminalFrameSubscription, SessionRegistryError> {
        let attachment = self.attach(session_id)?;
        Ok(TerminalFrameSubscription::new(
            session_id,
            attachment.handle.snapshots(),
        ))
    }

    pub fn fulfill_log_page_request(
        &self,
        request: &LogPageRequest,
    ) -> Result<JournalStyledLogPage, SessionRegistryError> {
        request.validate()?;
        let session_id = Self::parse_session_id(&request.session_id)?;
        let index = self.journal_index(session_id)?;
        Self::fulfill_log_page_request_for_index(&index, request)
    }

    pub fn fulfill_log_page_request_for_index(
        index: &cshell_output_store::JournalLineIndex,
        request: &LogPageRequest,
    ) -> Result<JournalStyledLogPage, SessionRegistryError> {
        request.validate()?;
        index
            .read_styled_page(
                request.anchor_line_id,
                request.rows_before as usize,
                request.rows_after as usize,
            )
            .map_err(Into::into)
    }

    pub(crate) fn journal_index(
        &self,
        session_id: SessionId,
    ) -> Result<cshell_output_store::JournalLineIndex, SessionRegistryError> {
        Ok(self.lookup(session_id)?.line_index.clone())
    }

    pub fn fulfill_history_search_request(
        &self,
        request: &IpcHistorySearchRequest,
    ) -> Result<HistorySearchResult, SessionRegistryError> {
        request.validate()?;
        let session_id = Self::parse_session_id(&request.session_id)?;
        let index = self.journal_index(session_id)?;
        Self::fulfill_history_search_request_for_index(&index, request)
    }

    pub fn fulfill_history_search_request_for_index(
        index: &cshell_output_store::JournalLineIndex,
        request: &IpcHistorySearchRequest,
    ) -> Result<HistorySearchResult, SessionRegistryError> {
        request.validate()?;
        let direction = match IpcHistorySearchDirection::try_from(request.direction)
            .map_err(|_| HistorySearchCodecError::UnknownDirection)?
        {
            IpcHistorySearchDirection::Forward => HistorySearchDirection::Forward,
            IpcHistorySearchDirection::Backward => HistorySearchDirection::Backward,
        };
        let cursor =
            request
                .cursor_line_id
                .zip(request.cursor_byte_offset)
                .map(|(line_id, byte_offset)| HistorySearchCursor {
                    line_id,
                    byte_offset: byte_offset as usize,
                });
        index
            .search_history(&HistorySearchRequest {
                query: request.query.clone(),
                options: HistorySearchOptions {
                    case_sensitive: request.case_sensitive,
                    whole_word: request.whole_word,
                    regex: request.regex,
                },
                direction,
                cursor,
                max_scan_lines: request.max_scan_lines as usize,
                max_matches: request.max_matches as usize,
            })
            .map_err(Into::into)
    }

    /// Non-blockingly observes and finalizes a child exit while retaining its last frame.
    pub fn poll_exit(
        &self,
        session_id: SessionId,
    ) -> Result<Option<LocalSessionExit>, SessionRegistryError> {
        let managed = self.lookup(session_id)?;
        let mut lifecycle = managed
            .lifecycle
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if lifecycle.exit.is_none() {
            lifecycle.exit = lifecycle.session.try_wait()?;
        }
        Ok(lifecycle.exit.clone())
    }

    /// Observes every registered child without holding the registry lock while
    /// individual sessions finalize their worker threads.
    pub fn poll_exits(&self) -> Result<Vec<(SessionId, LocalSessionExit)>, SessionRegistryError> {
        let entries: Vec<_> = self
            .sessions
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .map(|(session_id, managed)| (*session_id, Arc::clone(managed)))
            .collect();
        let mut exits = Vec::new();
        for (session_id, managed) in entries {
            let mut lifecycle = match managed.lifecycle.try_lock() {
                Ok(guard) => guard,
                Err(TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
                Err(TryLockError::WouldBlock) => continue,
            };
            if lifecycle.exit.is_none() {
                match lifecycle.session.try_wait() {
                    Ok(Some(exit)) => {
                        lifecycle.exit = Some(exit.clone());
                        exits.push((session_id, exit));
                    }
                    Ok(None) => {}
                    Err(error) => {
                        tracing::warn!(
                            %session_id,
                            ?error,
                            "local session exit poll failed; isolating session error from daemon monitor"
                        );
                    }
                }
            }
        }
        Ok(exits)
    }

    /// Only an explicit view-close request applies this policy. Client disconnects
    /// and crashes never terminate a terminal.
    pub fn close_view(&self, session_id: SessionId) -> Result<(), SessionRegistryError> {
        let policy = self.lookup(session_id)?.close_policy;
        if policy == cshell_domain::LocalClosePolicy::TerminateOnViewClose {
            self.close(session_id)?;
        }
        Ok(())
    }

    /// Removes a session. A running child is terminated before its registry entry is lost.
    pub fn close(
        &self,
        session_id: SessionId,
    ) -> Result<Option<LocalSessionExit>, SessionRegistryError> {
        let managed = self
            .sessions
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&session_id)
            .ok_or(SessionRegistryError::UnknownSession(session_id))?;
        let mut lifecycle = managed
            .lifecycle
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if lifecycle.exit.is_none() {
            lifecycle.exit = lifecycle.session.try_wait()?;
        }
        if lifecycle.exit.is_none() {
            lifecycle.session.kill()?;
        }
        Ok(lifecycle.exit.clone())
    }

    pub fn list(&self) -> Result<Vec<LocalSessionInfo>, SessionRegistryError> {
        let entries: Vec<_> = self
            .sessions
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .map(|(session_id, managed)| (*session_id, Arc::clone(managed)))
            .collect();
        entries
            .into_iter()
            .map(|(session_id, managed)| {
                let running = match managed.lifecycle.try_lock() {
                    Ok(mut lifecycle) => {
                        if lifecycle.exit.is_none() {
                            lifecycle.exit = lifecycle.session.try_wait()?;
                        }
                        lifecycle.exit.is_none()
                    }
                    Err(TryLockError::Poisoned(poisoned)) => {
                        let mut lifecycle = poisoned.into_inner();
                        if lifecycle.exit.is_none() {
                            lifecycle.exit = lifecycle.session.try_wait()?;
                        }
                        lifecycle.exit.is_none()
                    }
                    // Do not stall SessionListRequest across all tabs while one
                    // local session is performing blocking ConPTY teardown.
                    Err(TryLockError::WouldBlock) => !managed.handle.is_closed(),
                };
                Ok(Self::managed_info(session_id, &managed, running))
            })
            .collect()
    }

    pub fn session_info(
        &self,
        session_id: SessionId,
    ) -> Result<LocalSessionInfo, SessionRegistryError> {
        let managed = self.lookup(session_id)?;
        let running = match managed.lifecycle.try_lock() {
            Ok(mut lifecycle) => {
                if lifecycle.exit.is_none() {
                    lifecycle.exit = lifecycle.session.try_wait()?;
                }
                lifecycle.exit.is_none()
            }
            Err(TryLockError::Poisoned(poisoned)) => {
                let mut lifecycle = poisoned.into_inner();
                if lifecycle.exit.is_none() {
                    lifecycle.exit = lifecycle.session.try_wait()?;
                }
                lifecycle.exit.is_none()
            }
            Err(TryLockError::WouldBlock) => !managed.handle.is_closed(),
        };
        Ok(Self::managed_info(session_id, &managed, running))
    }

    #[must_use]
    pub fn contains(&self, session_id: SessionId) -> bool {
        self.sessions
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains_key(&session_id)
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.sessions
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    #[must_use]
    pub fn session_ids(&self) -> Vec<SessionId> {
        self.sessions
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .keys()
            .copied()
            .collect()
    }

    #[must_use]
    pub fn journal_path(&self, session_id: SessionId) -> PathBuf {
        self.journal_root.join(format!("{session_id}.csjr"))
    }

    fn lookup(
        &self,
        session_id: SessionId,
    ) -> Result<Arc<ManagedLocalSession>, SessionRegistryError> {
        self.sessions
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&session_id)
            .cloned()
            .ok_or(SessionRegistryError::UnknownSession(session_id))
    }

    fn request_session_id(request: &SnapshotRequest) -> Result<SessionId, SessionRegistryError> {
        let bytes: [u8; 16] =
            request.session_id.as_slice().try_into().map_err(|_| {
                SessionRegistryError::InvalidSessionIdLength(request.session_id.len())
            })?;
        Ok(SessionId::from_bytes(bytes))
    }

    pub fn parse_session_id(bytes: &[u8]) -> Result<SessionId, SessionRegistryError> {
        let bytes: [u8; 16] = bytes
            .try_into()
            .map_err(|_| SessionRegistryError::InvalidSessionIdLength(bytes.len()))?;
        Ok(SessionId::from_bytes(bytes))
    }

    fn managed_info(
        session_id: SessionId,
        managed: &ManagedLocalSession,
        running: bool,
    ) -> LocalSessionInfo {
        LocalSessionInfo {
            session_id,
            title: managed.title.clone(),
            profile_id: managed.profile_id,
            local_program: managed.local_program.clone(),
            local_wsl_distro: managed.local_wsl_distro.clone(),
            launch_detail: managed.launch_detail.clone(),
            running,
            generation: managed
                .handle
                .snapshots()
                .latest()
                .map_or(0, |snapshot| snapshot.generation),
        }
    }
}

fn capture_local_launch_metadata(profile: &LocalProfile) -> (String, Option<String>) {
    let program = profile.program.to_string_lossy().into_owned();
    let wsl_distro = cshell_domain::is_wsl_program(&program, cfg!(windows))
        .then(|| cshell_domain::extract_wsl_distro_from_args(&profile.args))
        .flatten();
    (program, wsl_distro)
}

fn validated_terminal_size(rows: u32, cols: u32) -> Result<TerminalSize, SessionRegistryError> {
    if rows == 0
        || cols == 0
        || rows > u32::from(cshell_terminal::MAX_TERMINAL_ROWS)
        || cols > u32::from(cshell_terminal::MAX_TERMINAL_COLUMNS)
        || u64::from(rows) * u64::from(cols) > cshell_terminal::MAX_TERMINAL_CELLS as u64
    {
        return Err(SessionRegistryError::InvalidTerminalSize { rows, cols });
    }
    Ok(TerminalSize::cells(rows as u16, cols as u16))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::{LocalSessionRegistry, SessionRegistryError};
    use cshell_domain::TerminalSize;
    use cshell_ipc::SnapshotRequest;
    use cshell_local::{LocalProfile, WorkingDirectoryPolicy};
    use std::collections::BTreeMap;
    use std::path::PathBuf;
    use std::time::{Duration, Instant};

    #[test]
    fn default_local_creation_rejects_sizes_that_the_parser_would_clamp() {
        let directory = tempfile::tempdir().unwrap();
        let registry = LocalSessionRegistry::new(directory.path(), 8).unwrap();
        for (rows, cols) in [
            (0, 80),
            (24, 0),
            (513, 80),
            (24, 1025),
            (300, 300),
            (u32::MAX, u32::MAX),
        ] {
            assert!(matches!(
                registry.spawn_platform_default(rows, cols),
                Err(SessionRegistryError::InvalidTerminalSize { rows: r, cols: c })
                    if r == rows && c == cols
            ));
        }
        assert!(registry.list().unwrap().is_empty());
    }

    #[test]
    fn local_profile_creation_checks_size_before_starting_the_pty() {
        let directory = tempfile::tempdir().unwrap();
        let registry = LocalSessionRegistry::new(directory.path(), 8).unwrap();
        let mut profile = reconnect_probe_profile();
        profile.program = directory.path().join("missing-program");
        assert!(matches!(
            registry.spawn_local(&profile, TerminalSize::cells(300, 300)),
            Err(SessionRegistryError::InvalidTerminalSize {
                rows: 300,
                cols: 300
            })
        ));
        assert!(registry.list().unwrap().is_empty());
    }

    #[test]
    fn local_creation_accepts_exact_parser_size_boundaries() {
        for size in [
            TerminalSize::cells(1, 1),
            TerminalSize::cells(512, 128),
            TerminalSize::cells(64, 1024),
        ] {
            let checked =
                super::validated_terminal_size(u32::from(size.rows), u32::from(size.cols)).unwrap();
            assert_eq!(checked, size);
            let parser = cshell_terminal::AlacrittyTerminalEngine::new(checked);
            let snapshot = cshell_terminal::TerminalEngine::snapshot(&parser);
            assert_eq!((snapshot.rows, snapshot.cols), (size.rows, size.cols));
        }
    }

    fn reconnect_probe_profile() -> LocalProfile {
        #[cfg(windows)]
        return LocalProfile {
            name: "registry reconnect probe".to_owned(),
            program: PathBuf::from("cmd.exe"),
            args: vec![
                "/D".to_owned(),
                "/S".to_owned(),
                "/C".to_owned(),
                "echo CSHELL_RECONNECT_READY & ping -n 2 127.0.0.1 >nul & echo CSHELL_RECONNECT_DONE"
                    .to_owned(),
            ],
            cwd_policy: WorkingDirectoryPolicy::Inherit,
            env_overrides: BTreeMap::new(),
        };

        #[cfg(not(windows))]
        LocalProfile {
            name: "registry reconnect probe".to_owned(),
            program: PathBuf::from("/bin/sh"),
            args: vec![
                "-lc".to_owned(),
                "printf CSHELL_RECONNECT_READY; sleep 1; printf CSHELL_RECONNECT_DONE".to_owned(),
            ],
            cwd_policy: WorkingDirectoryPolicy::Inherit,
            env_overrides: BTreeMap::new(),
        }
    }

    #[test]
    fn a_new_attachment_recovers_full_frame_after_the_first_client_disconnects() {
        let directory = tempfile::tempdir().unwrap();
        let registry = LocalSessionRegistry::new(directory.path(), 32).unwrap();
        let first = registry
            .spawn_local(&reconnect_probe_profile(), TerminalSize::cells(24, 80))
            .unwrap();
        let session_id = first.session_id();
        let snapshots = first.handle.snapshots();
        let ready_deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let ready = snapshots.latest().is_some_and(|snapshot| {
                snapshot
                    .cells
                    .iter()
                    .map(|cell| cell.character)
                    .collect::<String>()
                    .contains("CSHELL_RECONNECT_READY")
            });
            if ready {
                break;
            }
            assert!(
                Instant::now() < ready_deadline,
                "registered PTY did not produce its ready marker"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(!first.is_closed());
        drop(first);

        assert!(registry.contains(session_id));
        assert_eq!(registry.session_ids(), vec![session_id]);
        let second = registry.attach(session_id).unwrap();
        let frame = registry
            .fulfill_snapshot_request(&SnapshotRequest {
                session_id: session_id.as_uuid().as_bytes().to_vec(),
                current_generation: None,
            })
            .unwrap();
        let snapshot = frame.decode_terminal_snapshot().unwrap();
        let visible: String = snapshot.cells.iter().map(|cell| cell.character).collect();
        assert!(visible.contains("CSHELL_RECONNECT_READY"));
        drop(second);

        let deadline = Instant::now() + Duration::from_secs(5);
        let exit = loop {
            if let Some(exit) = registry.poll_exit(session_id).unwrap() {
                break exit;
            }
            assert!(Instant::now() < deadline, "registered PTY did not exit");
            std::thread::sleep(Duration::from_millis(10));
        };
        assert!(exit.success, "PTY exit: {exit:?}");

        let after_exit = registry.attach(session_id).unwrap();
        assert!(after_exit.is_closed());
        let final_snapshot = after_exit
            .full_frame()
            .unwrap()
            .decode_terminal_snapshot()
            .unwrap();
        let visible: String = final_snapshot
            .cells
            .iter()
            .map(|cell| cell.character)
            .collect();
        assert!(visible.contains("CSHELL_RECONNECT_DONE"));

        assert_eq!(registry.close(session_id).unwrap(), Some(exit));
        assert!(registry.is_empty());
        assert!(matches!(
            registry.attach(session_id),
            Err(SessionRegistryError::UnknownSession(id)) if id == session_id
        ));
    }

    #[test]
    fn malformed_snapshot_request_session_id_is_rejected() {
        let directory = tempfile::tempdir().unwrap();
        let registry = LocalSessionRegistry::new(directory.path(), 8).unwrap();
        let request = SnapshotRequest {
            session_id: vec![7; 15],
            current_generation: None,
        };

        assert!(matches!(
            registry.fulfill_snapshot_request(&request),
            Err(SessionRegistryError::InvalidSessionIdLength(15))
        ));
    }

    #[test]
    fn capture_local_launch_metadata_extracts_wsl_distro_only_for_wsl_programs() {
        let wsl_profile = cshell_local::LocalProfile {
            name: "Dev WSL".into(),
            program: std::path::PathBuf::from(r"C:\Windows\System32\wsl.exe"),
            args: vec![
                "-u".into(),
                "dev".into(),
                "-d".into(),
                "Ubuntu-24.04".into(),
                "--".into(),
                "sh".into(),
                "-d".into(),
                "Debian".into(),
            ],
            cwd_policy: cshell_local::WorkingDirectoryPolicy::Home,
            env_overrides: std::collections::BTreeMap::new(),
        };
        assert_eq!(
            super::capture_local_launch_metadata(&wsl_profile),
            (
                r"C:\Windows\System32\wsl.exe".to_owned(),
                Some("Ubuntu-24.04".to_owned()),
            )
        );

        let non_wsl_profile = cshell_local::LocalProfile {
            name: "Custom Tool".into(),
            program: std::path::PathBuf::from("/usr/bin/env"),
            args: vec!["-d".into(), "NotADistro".into()],
            cwd_policy: cshell_local::WorkingDirectoryPolicy::Home,
            env_overrides: std::collections::BTreeMap::new(),
        };
        assert_eq!(
            super::capture_local_launch_metadata(&non_wsl_profile),
            ("/usr/bin/env".to_owned(), None)
        );
    }

    #[test]
    fn list_and_attach_do_not_block_while_session_lifecycle_lock_is_held() {
        let directory = tempfile::tempdir().unwrap();
        let registry = LocalSessionRegistry::new(directory.path(), 8).unwrap();
        let attachment = registry
            .spawn_local(
                &LocalProfile::platform_default(),
                TerminalSize::cells(24, 80),
            )
            .unwrap();
        let session_id = attachment.session_id();
        let managed = registry.lookup(session_id).unwrap();

        // Hold the lifecycle mutex to simulate a slow/blocking ConPTY teardown.
        let _guard = managed.lifecycle.lock().unwrap();

        let listed = registry.list().unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].session_id, session_id);
        assert!(listed[0].running);

        let info = registry.session_info(session_id).unwrap();
        assert_eq!(info.session_id, session_id);
        assert!(info.running);

        let reattached = registry.attach(session_id).unwrap();
        assert_eq!(reattached.session_id(), session_id);

        let exits = registry.poll_exits().unwrap();
        assert!(exits.is_empty());

        drop(_guard);
        let _ = registry.close(session_id).unwrap();
    }
}
