use crate::{
    LatestSnapshot, PipelineClosed, PipelineError, PipelineIngress, SubmitError, TerminalPipeline,
    TerminalResponses,
};
use cshell_domain::{InputAction, TerminalSize};
use cshell_local::{LocalProfile, LocalPtyError, PtySession};
use cshell_output_store::JournalLineIndex;
use cshell_terminal::InputEncodeError;
use std::collections::VecDeque;
use std::io::Read;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use thiserror::Error;

const CONTROL_QUEUE_CAPACITY: usize = 64;
const USER_QUEUE_CAPACITY: usize = 256;
const OUTPUT_READ_BUFFER_SIZE: usize = 64 * 1024;
const RESPONSE_POLL_INTERVAL: Duration = Duration::from_millis(20);
const NORMAL_EXIT_DRAIN_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LocalSessionExit {
    pub success: bool,
    pub code: u32,
    pub signal: Option<String>,
}

#[derive(Error)]
pub enum LocalSessionError {
    #[error(transparent)]
    Pty(#[from] LocalPtyError),
    #[error(transparent)]
    Pipeline(#[from] PipelineError),
    #[error(transparent)]
    Input(#[from] InputEncodeError),
    #[error(transparent)]
    PipelineClosed(#[from] PipelineClosed),
    #[error("local PTY output reader failed")]
    OutputRead(std::io::Error),
    #[error("local terminal input queue is full")]
    InputBackpressure,
    #[error("local terminal session is closed")]
    Closed,
    #[error("local terminal {0} worker panicked")]
    WorkerPanicked(&'static str),
    #[error("local terminal process did not exit within {0:?}")]
    ExitTimeout(Duration),
}
impl std::fmt::Debug for LocalSessionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(self, f)
    }
}

struct OutboundState {
    control: VecDeque<Vec<u8>>,
    user: VecDeque<Vec<u8>>,
    closed: bool,
}
impl std::fmt::Debug for OutboundState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OutboundState")
            .field("control_count", &self.control.len())
            .field("user_count", &self.user.len())
            .field("closed", &self.closed)
            .finish()
    }
}

#[derive(Clone, Debug)]
struct OutboundQueue {
    shared: Arc<(Mutex<OutboundState>, Condvar)>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum OutboundError {
    Full,
    Closed,
}

impl OutboundQueue {
    fn new() -> Self {
        Self {
            shared: Arc::new((
                Mutex::new(OutboundState {
                    control: VecDeque::with_capacity(CONTROL_QUEUE_CAPACITY),
                    user: VecDeque::with_capacity(USER_QUEUE_CAPACITY),
                    closed: false,
                }),
                Condvar::new(),
            )),
        }
    }

    fn try_submit_user(&self, bytes: Vec<u8>) -> Result<(), OutboundError> {
        let (state, signal) = &*self.shared;
        let mut state = state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.closed {
            return Err(OutboundError::Closed);
        }
        if state.user.len() == USER_QUEUE_CAPACITY {
            return Err(OutboundError::Full);
        }
        state.user.push_back(bytes);
        signal.notify_one();
        Ok(())
    }

    fn submit_control_blocking(&self, bytes: Vec<u8>) -> Result<(), OutboundError> {
        let (state, signal) = &*self.shared;
        let mut state = state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        while !state.closed && state.control.len() == CONTROL_QUEUE_CAPACITY {
            state = signal
                .wait(state)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
        if state.closed {
            return Err(OutboundError::Closed);
        }
        state.control.push_back(bytes);
        signal.notify_one();
        Ok(())
    }

    fn next_blocking(&self) -> Option<Vec<u8>> {
        let (state, signal) = &*self.shared;
        let mut state = state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        while !state.closed && state.control.is_empty() && state.user.is_empty() {
            state = signal
                .wait(state)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
        let bytes = state.control.pop_front().or_else(|| state.user.pop_front());
        signal.notify_all();
        bytes
    }

    fn close(&self) {
        let (state, signal) = &*self.shared;
        let mut state = state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.closed = true;
        signal.notify_all();
    }
}

/// Daemon-owned local terminal whose PTY survives independently of any GUI view.
///
/// PTY output is backpressured into the parser and, when enabled, the journal. Parser
/// control responses use a separate queue that is always drained before user input.
#[derive(Debug)]
pub struct LocalTerminalSession {
    #[cfg(unix)]
    io_shutdown: Option<cshell_local::PtyIoShutdown>,
    pty: Option<Arc<Mutex<PtySession>>>,
    pipeline: Option<TerminalPipeline>,
    ingress: Option<PipelineIngress>,
    snapshots: LatestSnapshot,
    responses: TerminalResponses,
    line_index: JournalLineIndex,
    outbound: OutboundQueue,
    closed: Arc<AtomicBool>,
    exit_drain_deadline: Arc<Mutex<Option<Instant>>>,
    parser_stopped: Arc<AtomicBool>,
    reader_worker: Option<JoinHandle<Result<(), LocalSessionError>>>,
    response_worker: Option<JoinHandle<Result<(), LocalSessionError>>>,
    writer_worker: Option<JoinHandle<Result<(), LocalSessionError>>>,
    finished: bool,
}

/// Cloneable control/view handle for GUI or CLI attachments.
///
/// The weak PTY reference ensures attachments never extend the transport lifetime;
/// immutable snapshots remain readable after the process exits.
#[derive(Clone, Debug)]
pub struct LocalTerminalHandle {
    pty: Weak<Mutex<PtySession>>,
    ingress: PipelineIngress,
    snapshots: LatestSnapshot,
    outbound: OutboundQueue,
    closed: Arc<AtomicBool>,
}

impl LocalTerminalHandle {
    #[must_use]
    pub fn snapshots(&self) -> LatestSnapshot {
        self.snapshots.clone()
    }

    #[must_use]
    pub fn process_id(&self) -> Option<u32> {
        self.pty.upgrade().and_then(|pty| {
            pty.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .process_id()
        })
    }

    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    pub fn send_input(&self, action: &InputAction) -> Result<(), LocalSessionError> {
        if self.is_closed() {
            return Err(LocalSessionError::Closed);
        }
        let bytes = self.snapshots.encode_input(action)?;
        if bytes.is_empty() {
            return Ok(());
        }
        self.outbound
            .try_submit_user(bytes)
            .map_err(|error| match error {
                OutboundError::Full => LocalSessionError::InputBackpressure,
                OutboundError::Closed => LocalSessionError::Closed,
            })
    }

    pub fn resize(&self, size: TerminalSize) -> Result<(), LocalSessionError> {
        if self.is_closed() {
            return Err(LocalSessionError::Closed);
        }
        self.ingress.resize_blocking(size)?;
        self.pty
            .upgrade()
            .ok_or(LocalSessionError::Closed)?
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .resize(size)?;
        Ok(())
    }
}

impl LocalTerminalSession {
    pub fn spawn(
        profile: &LocalProfile,
        size: TerminalSize,
        journal_path: impl AsRef<Path>,
        ingress_capacity: usize,
    ) -> Result<Self, LocalSessionError> {
        Self::spawn_inner(
            profile,
            size,
            journal_path.as_ref(),
            ingress_capacity,
            None,
            true,
        )
    }

    #[cfg(unix)]
    pub fn spawn_guarded(
        profile: &LocalProfile,
        size: TerminalSize,
        journal_path: impl AsRef<Path>,
        ingress_capacity: usize,
        guardian_executable: impl AsRef<Path>,
    ) -> Result<Self, LocalSessionError> {
        Self::spawn_inner(
            profile,
            size,
            journal_path.as_ref(),
            ingress_capacity,
            Some(guardian_executable.as_ref()),
            true,
        )
    }

    pub(crate) fn spawn_configured(
        profile: &LocalProfile,
        size: TerminalSize,
        journal_path: &Path,
        ingress_capacity: usize,
        guardian: Option<&Path>,
        logging: bool,
    ) -> Result<Self, LocalSessionError> {
        Self::spawn_inner(
            profile,
            size,
            journal_path,
            ingress_capacity,
            guardian,
            logging,
        )
    }

    fn spawn_inner(
        profile: &LocalProfile,
        size: TerminalSize,
        journal_path: &Path,
        ingress_capacity: usize,
        #[cfg(unix)] guardian_executable: Option<&Path>,
        #[cfg(windows)] _guardian_executable: Option<&Path>,
        logging: bool,
    ) -> Result<Self, LocalSessionError> {
        let pipeline = TerminalPipeline::spawn_configured(
            journal_path,
            size,
            ingress_capacity,
            None,
            logging,
        )?;
        let ingress = pipeline.ingress().ok_or(LocalSessionError::Closed)?;
        let snapshots = pipeline.snapshots();
        let responses = pipeline.responses();
        let line_index = pipeline.line_index();

        let mut pty = {
            #[cfg(unix)]
            let result = match guardian_executable {
                Some(guardian) => PtySession::spawn_guarded(profile, size, guardian),
                None => PtySession::spawn(profile, size),
            };
            #[cfg(windows)]
            let result = PtySession::spawn(profile, size);
            match result {
                Ok(pty) => pty,
                Err(error) => {
                    drop(ingress);
                    let _ = pipeline.shutdown();
                    return Err(error.into());
                }
            }
        };
        #[cfg(unix)]
        let (reader, writer, io_shutdown) = match pty.take_interruptible_io() {
            Ok(io) => io,
            Err(error) => {
                drop(pty);
                drop(ingress);
                let _ = pipeline.shutdown();
                return Err(error.into());
            }
        };
        #[cfg(windows)]
        let (reader, writer) = match pty
            .take_reader()
            .and_then(|reader| pty.take_writer().map(|writer| (reader, writer)))
        {
            Ok(io) => io,
            Err(error) => {
                drop(pty);
                drop(ingress);
                let _ = pipeline.shutdown();
                return Err(error.into());
            }
        };
        let pty = Arc::new(Mutex::new(pty));
        let outbound = OutboundQueue::new();
        let closed = Arc::new(AtomicBool::new(false));
        let exit_drain_deadline = Arc::new(Mutex::new(None));
        let parser_stopped = Arc::new(AtomicBool::new(false));

        let mut session = Self {
            #[cfg(unix)]
            io_shutdown: Some(io_shutdown),
            pty: Some(pty),
            pipeline: Some(pipeline),
            ingress: Some(ingress),
            snapshots,
            responses,
            line_index,
            outbound,
            closed,
            exit_drain_deadline,
            parser_stopped,
            reader_worker: None,
            response_worker: None,
            writer_worker: None,
            finished: false,
        };
        session.start_workers_with(reader, writer, |name, task| {
            thread::Builder::new().name(name.to_owned()).spawn(task)
        })?;
        Ok(session)
    }

    fn start_workers_with<R, W, F>(
        &mut self,
        reader: R,
        mut writer: W,
        mut spawn_thread: F,
    ) -> Result<(), LocalSessionError>
    where
        R: Read + Send + 'static,
        W: std::io::Write + Send + 'static,
        F: FnMut(
            &str,
            Box<dyn FnOnce() -> Result<(), LocalSessionError> + Send>,
        ) -> std::io::Result<thread::JoinHandle<Result<(), LocalSessionError>>>,
    {
        let writer_closed = Arc::clone(&self.closed);
        let writer_outbound = self.outbound.clone();
        let writer_close = self.outbound.clone();
        self.writer_worker = Some(
            spawn_thread(
                "cshell-local-pty-writer",
                Box::new(move || {
                    while let Some(bytes) = writer_outbound.next_blocking() {
                        if writer_closed.load(Ordering::Acquire) {
                            break;
                        }
                        let result = writer.write_all(&bytes).and_then(|()| writer.flush());
                        if let Err(error) = result {
                            writer_close.close();
                            if writer_closed.load(Ordering::Acquire) && is_transport_eof(&error) {
                                return Ok(());
                            }
                            return Err(LocalSessionError::Pty(LocalPtyError::Io(error)));
                        }
                    }
                    Ok(())
                }),
            )
            .map_err(LocalPtyError::Io)?,
        );

        let response_source = self.responses.clone();
        let response_outbound = self.outbound.clone();
        let response_stopped = Arc::clone(&self.parser_stopped);
        self.response_worker = Some(
            spawn_thread(
                "cshell-terminal-responses",
                Box::new(move || {
                    loop {
                        let batches = response_source.wait_and_drain(RESPONSE_POLL_INTERVAL);
                        let was_empty = batches.is_empty();
                        for bytes in batches {
                            // A closed writer means the child transport is already gone;
                            // keep draining until the parser itself has stopped.
                            let _result = response_outbound.submit_control_blocking(bytes);
                        }
                        if response_stopped.load(Ordering::Acquire) && was_empty {
                            break;
                        }
                    }
                    Ok(())
                }),
            )
            .map_err(LocalPtyError::Io)?,
        );

        let reader_ingress = self.ingress.clone().ok_or(LocalSessionError::Closed)?;
        let reader_closed = Arc::clone(&self.closed);
        let reader_exit_deadline = Arc::clone(&self.exit_drain_deadline);
        self.reader_worker = Some(
            spawn_thread(
                "cshell-local-pty-reader",
                Box::new(move || {
                    pump_reader(reader, &reader_closed, &reader_exit_deadline, |bytes| {
                        reader_ingress.try_submit(bytes)
                    })
                }),
            )
            .map_err(LocalPtyError::Io)?,
        );
        Ok(())
    }

    #[must_use]
    pub fn snapshots(&self) -> LatestSnapshot {
        self.snapshots.clone()
    }

    #[must_use]
    pub fn line_index(&self) -> JournalLineIndex {
        self.line_index.clone()
    }

    #[must_use]
    pub fn handle(&self) -> LocalTerminalHandle {
        LocalTerminalHandle {
            pty: self.pty.as_ref().map_or_else(Weak::new, Arc::downgrade),
            ingress: self
                .ingress
                .as_ref()
                .map_or_else(PipelineIngress::closed, Clone::clone),
            snapshots: self.snapshots.clone(),
            outbound: self.outbound.clone(),
            closed: Arc::clone(&self.closed),
        }
    }

    #[must_use]
    pub fn process_id(&self) -> Option<u32> {
        self.pty.as_ref().and_then(|pty| {
            pty.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .process_id()
        })
    }

    pub fn send_input(&self, action: &InputAction) -> Result<(), LocalSessionError> {
        self.handle().send_input(action)
    }

    pub fn resize(&self, size: TerminalSize) -> Result<(), LocalSessionError> {
        self.handle().resize(size)
    }

    pub fn wait_for_exit(
        &mut self,
        timeout: Duration,
    ) -> Result<LocalSessionExit, LocalSessionError> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(exit) = self.try_wait()? {
                return Ok(exit);
            }
            if Instant::now() >= deadline {
                self.finish()?;
                return Err(LocalSessionError::ExitTimeout(timeout));
            }
            thread::sleep(Duration::from_millis(10));
        }
    }

    pub fn try_wait(&mut self) -> Result<Option<LocalSessionExit>, LocalSessionError> {
        if self.finished {
            return Ok(None);
        }
        let status = self
            .pty
            .as_ref()
            .ok_or(LocalSessionError::Closed)?
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .try_wait()?;
        let Some(status) = status else {
            return Ok(None);
        };
        let exit = LocalSessionExit {
            success: status.success(),
            code: status.exit_code(),
            signal: status.signal().map(str::to_owned),
        };
        if let Err(error) = self.finish_with_mode(true, NORMAL_EXIT_DRAIN_TIMEOUT) {
            tracing::warn!(
                ?error,
                code = exit.code,
                "local session teardown reported an error after process exit; preserving exit status"
            );
        }
        Ok(Some(exit))
    }

    pub fn kill(&mut self) -> Result<(), LocalSessionError> {
        self.finish()
    }

    fn finish(&mut self) -> Result<(), LocalSessionError> {
        self.finish_with_mode(false, Duration::ZERO)
    }

    fn finish_with_mode(
        &mut self,
        normal_exit: bool,
        drain_timeout: Duration,
    ) -> Result<(), LocalSessionError> {
        if self.finished {
            return Ok(());
        }
        self.finished = true;
        // Publish the exit drain deadline before setting `closed` so any
        // reader observing `closed == true` sees the exact shutdown mode.
        *self
            .exit_drain_deadline
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            normal_exit.then(|| Instant::now() + drain_timeout);
        self.closed.store(true, Ordering::Release);

        self.outbound.close();
        if let Some(reader) = &self.reader_worker {
            reader.thread().unpark();
        }
        let terminate_result = self.pty.as_ref().map(|pty| {
            pty.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .terminate()
        });
        #[cfg(unix)]
        drop(self.io_shutdown.take());
        // On Windows the output reader must keep draining the pipe while
        // dropping the master invokes ClosePseudoConsole.
        self.pty.take();
        let writer_result = join_worker(self.writer_worker.take(), "writer");
        let reader_result = join_worker(self.reader_worker.take(), "reader");
        self.ingress.take();
        let pipeline_result = self.pipeline.take().map(TerminalPipeline::shutdown);

        self.parser_stopped.store(true, Ordering::Release);
        self.responses.wake_waiters();
        let response_result = join_worker(self.response_worker.take(), "response");

        if let Some(result) = terminate_result {
            result?;
        }
        writer_result?;
        reader_result?;
        if let Some(result) = pipeline_result {
            result?;
        }
        response_result?;
        Ok(())
    }
}

impl Drop for LocalTerminalSession {
    fn drop(&mut self) {
        if !self.finished {
            let _finish_result = self.finish();
        }
    }
}

fn pump_reader<R: Read>(
    mut reader: R,
    closed: &AtomicBool,
    exit_drain_deadline: &Mutex<Option<Instant>>,
    mut submit: impl FnMut(Vec<u8>) -> Result<(), SubmitError>,
) -> Result<(), LocalSessionError> {
    let mut buffer = vec![0_u8; OUTPUT_READ_BUFFER_SIZE];
    #[cfg(unix)]
    let mut exit_bytes = 0;
    loop {
        match reader.read(&mut buffer) {
            Ok(0) => return Ok(()),
            Ok(count) => {
                let mut bytes = buffer[..count].to_vec();
                let mut deadline_cache = None;
                loop {
                    match submit(bytes) {
                        Ok(()) => break,
                        Err(SubmitError::Backpressure(returned)) => {
                            if closed.load(Ordering::Acquire) {
                                let deadline = *deadline_cache.get_or_insert_with(|| {
                                    *exit_drain_deadline
                                        .lock()
                                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                                });
                                let Some(deadline) = deadline else {
                                    break;
                                };
                                let now = Instant::now();
                                if now >= deadline {
                                    break;
                                }
                                bytes = returned;
                                thread::park_timeout(
                                    Duration::from_millis(2)
                                        .min(deadline.saturating_duration_since(now)),
                                );
                                continue;
                            }
                            bytes = returned;
                            thread::park_timeout(Duration::from_millis(2));
                        }
                        Err(SubmitError::Closed(_)) if closed.load(Ordering::Acquire) => {
                            break;
                        }
                        Err(SubmitError::Closed(_) | SubmitError::TooLarge(_)) => {
                            return Err(LocalSessionError::Closed);
                        }
                    }
                }
                #[cfg(unix)]
                if closed.load(Ordering::Acquire) {
                    exit_bytes += count;
                    // An orphan may still hold the slave open. Drain
                    // the last output without waiting indefinitely.
                    if exit_bytes >= 1024 * 1024 {
                        return Ok(());
                    }
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => (),
            Err(error) if is_transport_eof(&error) => return Ok(()),
            Err(error) => return Err(LocalSessionError::OutputRead(error)),
        }
    }
}

fn join_worker(
    worker: Option<JoinHandle<Result<(), LocalSessionError>>>,
    name: &'static str,
) -> Result<(), LocalSessionError> {
    let Some(worker) = worker else {
        return Ok(());
    };
    worker
        .join()
        .map_err(|_| LocalSessionError::WorkerPanicked(name))?
}

fn is_transport_eof(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        std::io::ErrorKind::BrokenPipe
            | std::io::ErrorKind::ConnectionAborted
            | std::io::ErrorKind::ConnectionReset
            | std::io::ErrorKind::UnexpectedEof
    )
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::{LocalTerminalSession, OutboundQueue};
    use cshell_domain::TerminalSize;
    use cshell_local::{LocalProfile, WorkingDirectoryPolicy};
    use cshell_output_store::scan;
    use std::collections::BTreeMap;
    use std::path::PathBuf;
    use std::time::Duration;

    #[test]
    fn terminal_control_responses_have_priority_over_queued_user_input() {
        let queue = OutboundQueue::new();
        queue.try_submit_user(b"user".to_vec()).unwrap();
        queue.submit_control_blocking(b"control".to_vec()).unwrap();

        assert_eq!(queue.next_blocking().unwrap(), b"control");
        assert_eq!(queue.next_blocking().unwrap(), b"user");
        queue.close();
        assert!(queue.next_blocking().is_none());
    }

    #[test]
    fn daemon_hosts_real_pty_through_journal_and_terminal_pipeline() {
        #[cfg(windows)]
        let profile = LocalProfile {
            name: "daemon PTY probe".to_owned(),
            program: PathBuf::from("whoami.exe"),
            args: Vec::new(),
            cwd_policy: WorkingDirectoryPolicy::Inherit,
            env_overrides: BTreeMap::new(),
        };

        #[cfg(not(windows))]
        let profile = LocalProfile {
            name: "daemon PTY probe".to_owned(),
            program: PathBuf::from("/bin/sh"),
            args: vec!["-lc".to_owned(), "printf CSHELL_DAEMON_PTY_OK".to_owned()],
            cwd_policy: WorkingDirectoryPolicy::Inherit,
            env_overrides: BTreeMap::new(),
        };

        let directory = tempfile::tempdir().unwrap();
        let journal_path = directory.path().join("local-session.csjr");
        let mut session =
            LocalTerminalSession::spawn(&profile, TerminalSize::cells(24, 80), &journal_path, 32)
                .unwrap();
        assert!(session.process_id().is_some());
        let snapshots = session.snapshots();

        let status = session.wait_for_exit(Duration::from_secs(5)).unwrap();
        assert!(status.success, "PTY exit: {status:?}");

        let snapshot = snapshots.latest().unwrap();
        assert!(snapshot.generation > 0);
        let rendered: String = snapshot.cells.iter().map(|cell| cell.character).collect();
        assert!(!rendered.trim().is_empty());
        #[cfg(unix)]
        assert!(rendered.contains("CSHELL_DAEMON_PTY_OK"));

        let report = scan(journal_path, false).unwrap();
        assert!(!report.records.is_empty());
        #[cfg(unix)]
        {
            let bytes: Vec<_> = report
                .records
                .iter()
                .flat_map(|record| record.payload.iter().copied())
                .collect();
            assert!(
                bytes
                    .windows(b"CSHELL_DAEMON_PTY_OK".len())
                    .any(|bytes| bytes == b"CSHELL_DAEMON_PTY_OK")
            );
        }
        assert!(
            report
                .records
                .iter()
                .any(|record| !record.payload.is_empty())
        );
    }

    #[test]
    fn killing_a_running_session_releases_pty_workers_promptly() {
        #[cfg(windows)]
        let profile = LocalProfile {
            name: "daemon PTY kill probe".to_owned(),
            program: PathBuf::from("cmd.exe"),
            args: vec![
                "/D".to_owned(),
                "/S".to_owned(),
                "/C".to_owned(),
                "ping -n 30 127.0.0.1 >nul".to_owned(),
            ],
            cwd_policy: WorkingDirectoryPolicy::Inherit,
            env_overrides: BTreeMap::new(),
        };

        #[cfg(not(windows))]
        let profile = LocalProfile {
            name: "daemon PTY kill probe".to_owned(),
            program: PathBuf::from("/bin/sh"),
            args: vec!["-lc".to_owned(), "sleep 30".to_owned()],
            cwd_policy: WorkingDirectoryPolicy::Inherit,
            env_overrides: BTreeMap::new(),
        };

        let directory = tempfile::tempdir().unwrap();
        let mut session = LocalTerminalSession::spawn(
            &profile,
            TerminalSize::cells(24, 80),
            directory.path().join("killed-session.csjr"),
            32,
        )
        .unwrap();
        let started = std::time::Instant::now();
        session.kill().unwrap();
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "PTY worker shutdown took {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn normal_exit_drains_backpressured_tail_into_snapshot_and_journal() {
        use std::io::Cursor;
        use std::sync::{
            Arc, Mutex,
            atomic::{AtomicBool, Ordering},
        };
        use std::time::{Duration, Instant};

        let directory = tempfile::tempdir().unwrap();
        let journal_path = directory.path().join("normal-exit-tail.csjr");
        let pipeline = crate::TerminalPipeline::spawn_configured(
            &journal_path,
            TerminalSize::cells(24, 80),
            4,
            None,
            true,
        )
        .unwrap();
        let ingress = pipeline.ingress().unwrap();
        let snapshots = pipeline.snapshots();

        let closed = Arc::new(AtomicBool::new(true));
        let deadline = Arc::new(Mutex::new(Some(Instant::now() + Duration::from_secs(2))));
        let queue_full = Arc::new(AtomicBool::new(true));
        let entered_backpressure = Arc::new(AtomicBool::new(false));

        let release_full = Arc::clone(&queue_full);
        let wait_entered = Arc::clone(&entered_backpressure);
        let releaser = std::thread::spawn(move || {
            let start = Instant::now();
            while !wait_entered.load(Ordering::Acquire) && start.elapsed() < Duration::from_secs(1)
            {
                std::thread::sleep(Duration::from_millis(2));
            }
            std::thread::sleep(Duration::from_millis(30));
            release_full.store(false, Ordering::Release);
        });

        let payload = b"first-line\r\nCSHELL_NORMAL_EXIT_TAIL_OK\r\n".to_vec();
        super::pump_reader(Cursor::new(payload), &closed, &deadline, |bytes| {
            if queue_full.load(Ordering::Acquire) {
                entered_backpressure.store(true, Ordering::Release);
                return Err(crate::SubmitError::Backpressure(bytes));
            }
            ingress.try_submit(bytes)
        })
        .unwrap();
        releaser.join().unwrap();
        drop(ingress);
        pipeline.shutdown().unwrap();

        let snapshot = snapshots.latest().unwrap();
        let rendered: String = snapshot.cells.iter().map(|cell| cell.character).collect();
        assert!(
            rendered.contains("CSHELL_NORMAL_EXIT_TAIL_OK"),
            "snapshot missed drained tail: {rendered:?}"
        );

        let report = scan(journal_path, false).unwrap();
        let bytes: Vec<u8> = report
            .records
            .iter()
            .flat_map(|record| record.payload.iter().copied())
            .collect();
        assert!(
            bytes
                .windows(b"CSHELL_NORMAL_EXIT_TAIL_OK".len())
                .any(|window| window == b"CSHELL_NORMAL_EXIT_TAIL_OK"),
            "journal missed drained tail"
        );
    }

    #[test]
    fn normal_exit_drain_and_forced_close_respect_deadlines_under_sustained_backpressure() {
        use std::io::Cursor;
        use std::sync::{Mutex, atomic::AtomicBool};
        use std::time::{Duration, Instant};

        // Normal exit with permanently full queue must finish within the unified deadline.
        let closed = AtomicBool::new(true);
        let timeout = Duration::from_millis(80);
        let deadline = Mutex::new(Some(Instant::now() + timeout));
        let started = Instant::now();
        super::pump_reader(
            Cursor::new(b"chunk-a-chunk-b".to_vec()),
            &closed,
            &deadline,
            |bytes| Err(crate::SubmitError::Backpressure(bytes)),
        )
        .unwrap();
        let elapsed = started.elapsed();
        assert!(
            elapsed >= Duration::from_millis(50) && elapsed < Duration::from_secs(1),
            "normal-exit backpressure drain took {elapsed:?}"
        );

        // Forced close (`deadline == None`) drops immediately without waiting.
        let forced_deadline = Mutex::new(None);
        let forced_started = Instant::now();
        super::pump_reader(
            Cursor::new(b"forced-drop".to_vec()),
            &closed,
            &forced_deadline,
            |bytes| Err(crate::SubmitError::Backpressure(bytes)),
        )
        .unwrap();
        assert!(
            forced_started.elapsed() < Duration::from_millis(200),
            "forced close waited unexpectedly: {:?}",
            forced_started.elapsed()
        );
    }

    #[test]
    fn failed_worker_spawn_rolls_back_and_joins_previously_started_workers() {
        use super::{LocalPtyError, LocalSessionError, LocalTerminalSession, OutboundQueue};
        use std::io::{self, Cursor};
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use std::sync::{Arc, Mutex};
        use std::thread;

        for fail_on_spawn in [2_usize, 3_usize] {
            let directory = tempfile::tempdir().unwrap();
            let pipeline = crate::TerminalPipeline::spawn_configured(
                directory.path().join("rollback.csjr"),
                TerminalSize::cells(4, 80),
                8,
                None,
                false,
            )
            .unwrap();
            let ingress = pipeline.ingress().unwrap();
            let snapshots = pipeline.snapshots();
            let responses = pipeline.responses();
            let line_index = pipeline.line_index();
            let alive = Arc::new(AtomicUsize::new(0));
            let mut spawned = 0_usize;

            let result = {
                let mut session = LocalTerminalSession {
                    #[cfg(unix)]
                    io_shutdown: None,
                    pty: None,
                    pipeline: Some(pipeline),
                    ingress: Some(ingress),
                    snapshots,
                    responses,
                    line_index,
                    outbound: OutboundQueue::new(),
                    closed: Arc::new(AtomicBool::new(false)),
                    exit_drain_deadline: Arc::new(Mutex::new(None)),
                    parser_stopped: Arc::new(AtomicBool::new(false)),
                    reader_worker: None,
                    response_worker: None,
                    writer_worker: None,
                    finished: false,
                };
                session.start_workers_with(Cursor::new(Vec::new()), Vec::new(), |name, task| {
                    spawned += 1;
                    if spawned == fail_on_spawn {
                        return Err(io::Error::other("injected worker thread spawn failure"));
                    }
                    let alive = Arc::clone(&alive);
                    alive.fetch_add(1, Ordering::AcqRel);
                    struct Guard(Arc<AtomicUsize>);
                    impl Drop for Guard {
                        fn drop(&mut self) {
                            self.0.fetch_sub(1, Ordering::AcqRel);
                        }
                    }
                    thread::Builder::new().name(name.to_owned()).spawn(move || {
                        let _guard = Guard(alive);
                        task()
                    })
                })
            };

            assert!(
                matches!(result, Err(LocalSessionError::Pty(LocalPtyError::Io(_)))),
                "fail_on_spawn={fail_on_spawn}: expected Io error, got {result:?}"
            );
            assert_eq!(
                alive.load(Ordering::Acquire),
                0,
                "fail_on_spawn={fail_on_spawn}: leaked worker thread after failed session start"
            );
        }
    }

    #[test]
    fn live_local_session_survives_stalled_writer_dsr_flood_and_keeps_rendering_normal_output() {
        use super::{LocalTerminalSession, OutboundQueue};
        use std::io::{self, Read, Write};
        use std::sync::{Arc, Condvar, Mutex, atomic::AtomicBool, mpsc};
        use std::thread;
        use std::time::Instant;

        struct ChannelReader {
            receiver: mpsc::Receiver<Vec<u8>>,
            pending: Vec<u8>,
            offset: usize,
        }
        impl Read for ChannelReader {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                if self.offset >= self.pending.len() {
                    match self.receiver.recv() {
                        Ok(chunk) if !chunk.is_empty() => {
                            self.pending = chunk;
                            self.offset = 0;
                        }
                        Ok(_) => return Ok(0),
                        Err(_) => return Ok(0),
                    }
                }
                let available = &self.pending[self.offset..];
                let count = available.len().min(buf.len());
                buf[..count].copy_from_slice(&available[..count]);
                self.offset += count;
                Ok(count)
            }
        }

        struct BlockingWriter {
            release: Arc<(Mutex<bool>, Condvar)>,
        }
        impl Write for BlockingWriter {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                let (released, signal) = &*self.release;
                let mut guard = released
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                while !*guard {
                    guard = signal
                        .wait(guard)
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                }
                Ok(buf.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let directory = tempfile::tempdir().unwrap();
        let pipeline = crate::TerminalPipeline::spawn_configured(
            directory.path().join("dsr-flood.csjr"),
            TerminalSize::cells(24, 80),
            8,
            None,
            false,
        )
        .unwrap();
        let ingress = pipeline.ingress().unwrap();
        let snapshots = pipeline.snapshots();
        let responses = pipeline.responses();
        let line_index = pipeline.line_index();
        let (tx, rx) = mpsc::channel::<Vec<u8>>();
        let writer_release = Arc::new((Mutex::new(false), Condvar::new()));

        let mut session = LocalTerminalSession {
            #[cfg(unix)]
            io_shutdown: None,
            pty: None,
            pipeline: Some(pipeline),
            ingress: Some(ingress),
            snapshots: snapshots.clone(),
            responses: responses.clone(),
            line_index,
            outbound: OutboundQueue::new(),
            closed: Arc::new(AtomicBool::new(false)),
            exit_drain_deadline: Arc::new(Mutex::new(None)),
            parser_stopped: Arc::new(AtomicBool::new(false)),
            reader_worker: None,
            response_worker: None,
            writer_worker: None,
            finished: false,
        };
        session
            .start_workers_with(
                ChannelReader {
                    receiver: rx,
                    pending: Vec::new(),
                    offset: 0,
                },
                BlockingWriter {
                    release: Arc::clone(&writer_release),
                },
                |name, task| thread::Builder::new().name(name.to_owned()).spawn(task),
            )
            .unwrap();

        // Flood far beyond both OutboundQueue::control (64) and TerminalResponses (64)
        // while the PTY writer is completely stalled, then send ordinary output while
        // the child stream stays open.
        tx.send(b"\x1b[6n".repeat(220)).unwrap();
        tx.send(b"CSHELL_LIVE_AFTER_DSR_FLOOD\r\n".to_vec())
            .unwrap();

        let wait_for_text = |needle: &str| {
            let deadline = Instant::now() + Duration::from_secs(3);
            let mut rendered = String::new();
            while Instant::now() < deadline {
                if let Some(snapshot) = snapshots.latest() {
                    rendered = snapshot.cells.iter().map(|cell| cell.character).collect();
                    if rendered.contains(needle) {
                        return;
                    }
                }
                thread::sleep(Duration::from_millis(10));
            }
            panic!("session froze before rendering {needle:?}: {rendered:?}");
        };

        wait_for_text("CSHELL_LIVE_AFTER_DSR_FLOOD");
        assert!(responses.dropped_count() > 0);

        // Send a second ordinary chunk AFTER saturation to confirm reader & parser are both alive.
        tx.send(b"CSHELL_SECOND_LIVE_LINE\r\n".to_vec()).unwrap();
        wait_for_text("CSHELL_SECOND_LIVE_LINE");

        // Unblock writer and close child stream; full session teardown must succeed cleanly.
        drop(tx);
        {
            let (released, signal) = &*writer_release;
            *released
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = true;
            signal.notify_all();
        }
        session.finish().unwrap();
    }
}
