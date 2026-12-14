//! Cross-platform local terminal profiles and portable-pty adapter.

use cshell_domain::{TerminalSize, reserved_local_environment_name as reserved_environment_name};
use portable_pty::{Child, CommandBuilder, MasterPty, PtySize, native_pty_system};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;
use std::io::{Read, Write};
use std::path::PathBuf;

mod discovery;
pub use discovery::{discover_shells, find_discovered_shell};

#[cfg(unix)]
mod unix_guardian;
#[cfg(unix)]
mod unix_io;
#[cfg(unix)]
pub use unix_io::PtyIoShutdown;
#[cfg(unix)]
mod unix_process_tree;
#[cfg(windows)]
mod windows_control;
#[cfg(windows)]
mod windows_process_tree;

#[cfg(unix)]
use unix_process_tree::ProcessTree;
#[cfg(windows)]
use windows_process_tree::ProcessTree;

#[cfg(unix)]
pub use unix_guardian::{PTY_GUARDIAN_MODE_ARG, run_pty_guardian_from_args};

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum WorkingDirectoryPolicy {
    Inherit,
    Home,
    Explicit(PathBuf),
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
pub struct LocalProfile {
    pub name: String,
    pub program: PathBuf,
    pub args: Vec<String>,
    pub cwd_policy: WorkingDirectoryPolicy,
    pub env_overrides: BTreeMap<String, String>,
}

impl std::fmt::Debug for LocalProfile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LocalProfile")
            .field("argument_count", &self.args.len())
            .field("environment_count", &self.env_overrides.len())
            .finish_non_exhaustive()
    }
}

impl LocalProfile {
    #[must_use]
    pub fn platform_default() -> Self {
        #[cfg(windows)]
        let (name, program) = discover_shells().into_iter().next().map_or_else(
            || ("Command Prompt".to_owned(), PathBuf::from("cmd.exe")),
            |profile| (profile.name, profile.program),
        );

        #[cfg(not(windows))]
        let (name, program) = {
            let program = std::env::var_os("SHELL")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("/bin/sh"));
            let name = program
                .file_name()
                .and_then(|value| value.to_str())
                .unwrap_or("Shell")
                .to_owned();
            (name, program)
        };

        Self {
            name,
            program,
            args: Vec::new(),
            cwd_policy: WorkingDirectoryPolicy::Home,
            env_overrides: BTreeMap::new(),
        }
    }
}

pub enum LocalPtyError {
    InvalidProfile(&'static str),
    Open(String),
    Spawn(String),
    Io(std::io::Error),
    Resize(String),
    ReaderAlreadyTaken,
    InputClosed,
    ProcessTree(std::io::Error),
}
impl std::fmt::Display for LocalPtyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::InvalidProfile(_) => "invalid local profile",
            Self::Open(_) => "cannot open local PTY",
            Self::Spawn(_) => "cannot spawn local command",
            Self::Io(_) => "local PTY I/O failed",
            Self::Resize(_) => "cannot resize local PTY",
            Self::ReaderAlreadyTaken => "local PTY output reader was already taken",
            Self::InputClosed => "local PTY input is already closed",
            Self::ProcessTree(_) => "cannot supervise local process tree",
        })
    }
}
impl std::error::Error for LocalPtyError {}
impl From<std::io::Error> for LocalPtyError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error)
    }
}

impl std::fmt::Debug for LocalPtyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(self, f)
    }
}

pub struct PtySession {
    // Dropped first: descendants cannot retain the PTY after its owner exits.
    process_tree: ProcessTree,
    master: Box<dyn MasterPty + Send>,
    writer: Option<Box<dyn Write + Send>>,
    reader: Option<Box<dyn Read + Send>>,
    child: Option<Box<dyn Child + Send + Sync>>,
}

impl fmt::Debug for PtySession {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PtySession")
            .field("process_id", &self.process_id())
            .field("reader_available", &self.reader.is_some())
            .finish_non_exhaustive()
    }
}

impl PtySession {
    pub fn spawn(profile: &LocalProfile, size: TerminalSize) -> Result<Self, LocalPtyError> {
        Self::spawn_inner(profile, size, None)
    }

    #[cfg(unix)]
    pub fn spawn_guarded(
        profile: &LocalProfile,
        size: TerminalSize,
        guardian_executable: impl AsRef<std::path::Path>,
    ) -> Result<Self, LocalPtyError> {
        Self::spawn_inner(profile, size, Some(guardian_executable.as_ref()))
    }

    fn spawn_inner(
        profile: &LocalProfile,
        size: TerminalSize,
        #[cfg(unix)] guardian_executable: Option<&std::path::Path>,
        #[cfg(windows)] _guardian_executable: Option<&std::path::Path>,
    ) -> Result<Self, LocalPtyError> {
        if profile.program.as_os_str().is_empty()
            || profile.program.as_os_str().to_string_lossy().contains('\0')
            || profile.args.iter().any(|arg| arg.contains('\0'))
            || profile.env_overrides.iter().any(|(key, value)| {
                key.is_empty()
                    || key.contains(['=', '\0'])
                    || reserved_environment_name(key)
                    || value.contains('\0')
            })
        {
            return Err(LocalPtyError::InvalidProfile(
                "program, arguments or environment are invalid",
            ));
        }
        let cwd = match &profile.cwd_policy {
            WorkingDirectoryPolicy::Inherit => std::env::current_dir()?,
            WorkingDirectoryPolicy::Home => home_directory().ok_or(
                LocalPtyError::InvalidProfile("home directory is unavailable"),
            )?,
            WorkingDirectoryPolicy::Explicit(path) => path.clone(),
        };
        let cwd = if cwd.is_absolute() {
            cwd
        } else {
            std::env::current_dir()?.join(cwd)
        };
        if !cwd.is_dir() {
            return Err(LocalPtyError::InvalidProfile(
                "working directory does not exist",
            ));
        }
        let program = resolve_program(profile, &cwd)?;
        #[cfg(windows)]
        let program = windows_command_path(program);
        #[cfg(windows)]
        windows_control::restore_interrupt_inheritance()?;
        let pair = native_pty_system()
            .openpty(PtySize {
                rows: size.rows,
                cols: size.cols,
                pixel_width: size.pixel_width,
                pixel_height: size.pixel_height,
            })
            .map_err(|error| LocalPtyError::Open(error.to_string()))?;

        #[cfg(unix)]
        let mut command = guardian_executable.map_or_else(
            || {
                let mut command = CommandBuilder::new(&program);
                command.args(&profile.args);
                command
            },
            |guardian| {
                let mut command = CommandBuilder::new(guardian);
                command.arg(PTY_GUARDIAN_MODE_ARG);
                command.arg(std::process::id().to_string());
                command.arg(&program);
                command.args(&profile.args);
                command
            },
        );
        #[cfg(windows)]
        let mut command = {
            let mut command = CommandBuilder::new(&program);
            command.args(&profile.args);
            command
        };
        // CommandBuilder captures the system environment. Strip CShell's private
        // daemon/IPC controls before applying validated child-only overrides.
        for (key, _) in std::env::vars_os() {
            if reserved_environment_name(&key.to_string_lossy()) {
                command.env_remove(key);
            }
        }
        for (key, value) in &profile.env_overrides {
            command.env(key, value);
        }
        command.cwd(cwd);

        let reader = pair
            .master
            .try_clone_reader()
            .map_err(|error| LocalPtyError::Io(std::io::Error::other(error.to_string())))?;
        let writer = pair
            .master
            .take_writer()
            .map_err(|error| LocalPtyError::Io(std::io::Error::other(error.to_string())))?;
        let mut child = pair
            .slave
            .spawn_command(command)
            .map_err(|error| LocalPtyError::Spawn(error.to_string()))?;
        let process_tree = match ProcessTree::attach(&*child) {
            Ok(tree) => tree,
            Err(error) => {
                let _ = child.kill();
                reap_child(child);
                return Err(LocalPtyError::ProcessTree(error));
            }
        };
        drop(pair.slave);
        Ok(Self {
            process_tree,
            master: pair.master,
            writer: Some(writer),
            reader: Some(reader),
            child: Some(child),
        })
    }

    pub fn write_all(&mut self, bytes: &[u8]) -> Result<(), LocalPtyError> {
        let writer = self.writer.as_mut().ok_or(LocalPtyError::InputClosed)?;
        writer.write_all(bytes)?;
        writer.flush()?;
        Ok(())
    }

    pub fn take_writer(&mut self) -> Result<Box<dyn Write + Send>, LocalPtyError> {
        self.writer.take().ok_or(LocalPtyError::InputClosed)
    }

    #[cfg(unix)]
    pub fn take_interruptible_io(&mut self) -> Result<unix_io::Transport, LocalPtyError> {
        let fd = self
            .master
            .as_raw_fd()
            .ok_or_else(|| std::io::Error::other("local PTY master has no Unix file descriptor"))?;
        let reader = self.take_reader()?;
        let writer = self.take_writer()?;
        Ok(unix_io::interruptible(fd, reader, writer)?)
    }

    pub fn close_input(&mut self) {
        self.writer.take();
    }

    pub fn resize(&self, size: TerminalSize) -> Result<(), LocalPtyError> {
        self.master
            .resize(PtySize {
                rows: size.rows,
                cols: size.cols,
                pixel_width: size.pixel_width,
                pixel_height: size.pixel_height,
            })
            .map_err(|error| LocalPtyError::Resize(error.to_string()))
    }

    pub fn take_reader(&mut self) -> Result<Box<dyn Read + Send>, LocalPtyError> {
        self.reader.take().ok_or(LocalPtyError::ReaderAlreadyTaken)
    }

    pub fn try_wait(&mut self) -> Result<Option<portable_pty::ExitStatus>, LocalPtyError> {
        self.child
            .as_mut()
            .ok_or(LocalPtyError::InputClosed)?
            .try_wait()
            .map_err(Into::into)
    }

    pub fn wait(&mut self) -> Result<portable_pty::ExitStatus, LocalPtyError> {
        self.child
            .as_mut()
            .ok_or(LocalPtyError::InputClosed)?
            .wait()
            .map_err(Into::into)
    }

    pub fn kill(&mut self) -> Result<(), LocalPtyError> {
        self.terminate()?;
        self.wait()?;
        Ok(())
    }

    pub fn terminate(&mut self) -> Result<(), LocalPtyError> {
        #[cfg(unix)]
        {
            let foreground = self.master.process_group_leader();
            let child = &mut self.child;
            self.process_tree
                .terminate(foreground, || {
                    if let Some(live) = child.as_mut() {
                        let _ = live.try_wait();
                    }
                })
                .map_err(LocalPtyError::ProcessTree)?;
        }
        #[cfg(windows)]
        self.process_tree
            .terminate()
            .map_err(LocalPtyError::ProcessTree)?;
        Ok(())
    }

    #[must_use]
    pub fn process_id(&self) -> Option<u32> {
        self.child.as_ref().and_then(|child| child.process_id())
    }
}

impl Drop for PtySession {
    fn drop(&mut self) {
        let _ = self.terminate();
        if let Some(child) = self.child.take() {
            reap_child(child);
        }
    }
}

fn reap_child(child: Box<dyn Child + Send + Sync>) {
    reap_child_with(child, |task| {
        std::thread::Builder::new()
            .name("cshell-pty-reaper".to_owned())
            .spawn(task)
            .map(|_| ())
    });
}

fn reap_child_with(
    mut child: Box<dyn Child + Send + Sync>,
    spawn: impl FnOnce(Box<dyn FnOnce() + Send>) -> std::io::Result<()>,
) {
    if matches!(child.try_wait(), Ok(Some(_))) {
        return;
    }
    // A terminating child can outlive the close path. Keep its wait handle
    // without holding a session lock, and reclaim it synchronously if the OS
    // refuses to create a helper reaper thread.
    let pending = std::sync::Arc::new(std::sync::Mutex::new(Some(child)));
    let worker_pending = std::sync::Arc::clone(&pending);
    let handoff = spawn(Box::new(move || {
        let child = worker_pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(mut child) = child {
            let _ = child.wait();
        }
    }));
    if handoff.is_err()
        && let Some(mut child) = pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
    {
        let _ = child.wait();
    }
}

/// Legacy Windows PowerShell treats a verbatim executable path as its app base
/// and fails during .NET initialization. Use the ordinary spelling only when
/// canonicalization proves it resolves to the same executable. Keep long paths
/// and names whose Win32 normalization would change their target untouched.
#[cfg(windows)]
fn windows_command_path(program: PathBuf) -> PathBuf {
    use std::path::{Component, Prefix};
    let Some(Component::Prefix(prefix)) = program.components().next() else {
        return program;
    };
    let Some(text) = program.to_str() else {
        return program;
    };
    let ordinary = match prefix.kind() {
        Prefix::VerbatimDisk(_) => text.strip_prefix(r"\\?\").map(PathBuf::from),
        Prefix::VerbatimUNC(_, _) => text
            .strip_prefix(r"\\?\UNC\")
            .map(|tail| PathBuf::from(format!(r"\\{tail}"))),
        _ => None,
    };
    let Some(ordinary) = ordinary else {
        return program;
    };
    if ordinary.as_os_str().len() >= 260 {
        return program;
    }
    match (
        std::fs::canonicalize(&program),
        std::fs::canonicalize(&ordinary),
    ) {
        (Ok(original), Ok(normalized)) if original == normalized => ordinary,
        _ => program,
    }
}

fn resolve_program(
    profile: &LocalProfile,
    cwd: &std::path::Path,
) -> Result<PathBuf, LocalPtyError> {
    let executable = |candidate: PathBuf| -> Option<PathBuf> {
        if discovery::executable_file(&candidate) {
            return Some(candidate);
        }
        #[cfg(windows)]
        if candidate.extension().is_none() {
            let candidate = candidate.with_extension("exe");
            if discovery::executable_file(&candidate) {
                return Some(candidate);
            }
        }
        None
    };
    if profile.program.is_absolute() || profile.program.components().count() > 1 {
        return executable(cwd.join(&profile.program)).ok_or(LocalPtyError::InvalidProfile(
            "configured program is missing or not executable",
        ));
    }
    let path = profile
        .env_overrides
        .iter()
        .find(|(key, _)| {
            #[cfg(windows)]
            {
                key.eq_ignore_ascii_case("PATH")
            }
            #[cfg(unix)]
            {
                key.as_str() == "PATH"
            }
        })
        .map(|(_, value)| std::ffi::OsString::from(value))
        .or_else(|| std::env::var_os("PATH"));
    if let Some(path) = path {
        for directory in std::env::split_paths(&path) {
            if let Some(program) = executable(cwd.join(directory).join(&profile.program)) {
                return Ok(program);
            }
        }
    }
    Err(LocalPtyError::InvalidProfile(
        "configured program was not found on PATH",
    ))
}

pub fn home_directory() -> Option<PathBuf> {
    #[cfg(windows)]
    let path = std::env::var_os("USERPROFILE").map(PathBuf::from);
    #[cfg(unix)]
    let path = std::env::var_os("HOME").map(PathBuf::from);
    path.filter(|path| path.is_absolute() && path.is_dir())
}

#[cfg(windows)]
fn find_on_path(program: &str) -> Option<PathBuf> {
    let paths = std::env::var_os("PATH")?;
    std::env::split_paths(&paths)
        .map(|directory| directory.join(program))
        .find(|candidate| candidate.is_file())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
#[allow(clippy::expect_used, clippy::field_reassign_with_default)]
mod tests {
    use super::{LocalProfile, PtySession, WorkingDirectoryPolicy};
    use cshell_domain::TerminalSize;
    use cshell_terminal::{AlacrittyTerminalEngine, TerminalEngine};
    use std::collections::BTreeMap;
    use std::io::{Read, Write};
    use std::path::PathBuf;
    use std::sync::mpsc;
    use std::time::Duration;

    #[test]
    fn platform_default_has_a_program() {
        let profile = LocalProfile::platform_default();
        assert!(!profile.name.is_empty());
        assert!(!profile.program.as_os_str().is_empty());
        assert_eq!(profile.cwd_policy, WorkingDirectoryPolicy::Home);
    }

    #[test]
    fn default_pty_starts_in_the_current_users_home() {
        let home = super::home_directory().expect("test user has a home directory");
        let mut profile = LocalProfile::platform_default();
        #[cfg(windows)]
        {
            profile.program = PathBuf::from("cmd.exe");
            profile.args = vec!["/D".into(), "/C".into(), "cd".into()];
        }
        #[cfg(unix)]
        {
            profile.program = PathBuf::from("/bin/pwd");
            profile.args = vec!["-P".into()];
        }
        let size = TerminalSize::cells(24, 512);
        let mut session = PtySession::spawn(&profile, size).unwrap();
        let mut reader = session.take_reader().unwrap();
        let (sender, receiver) = mpsc::channel();
        std::thread::spawn(move || {
            let mut buffer = [0; 4096];
            while let Ok(count) = reader.read(&mut buffer) {
                if count == 0 || sender.send(buffer[..count].to_vec()).is_err() {
                    break;
                }
            }
        });
        let mut terminal = AlacrittyTerminalEngine::new(size);
        let expected = std::fs::canonicalize(home).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            for chunk in receiver.try_iter() {
                for response in terminal.feed(&chunk).terminal_responses {
                    session.write_all(&response).unwrap();
                }
            }
            if let Some(status) = session.try_wait().unwrap() {
                assert!(status.success(), "directory command failed: {status}");
                let snapshot = terminal.snapshot();
                let found = (0..snapshot.rows).any(|row| {
                    let text: String = snapshot
                        .row(row)
                        .unwrap()
                        .iter()
                        .flat_map(cshell_terminal::Cell::characters)
                        .collect();
                    std::fs::canonicalize(text.trim()).ok().as_ref() == Some(&expected)
                });
                if found {
                    break;
                }
            }
            assert!(
                std::time::Instant::now() < deadline,
                "cwd probe did not exit"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn pty_runs_a_short_command_and_captures_output() {
        #[cfg(windows)]
        let profile = LocalProfile {
            name: "PTY probe".to_owned(),
            program: PathBuf::from("whoami.exe"),
            args: Vec::new(),
            cwd_policy: WorkingDirectoryPolicy::Inherit,
            env_overrides: BTreeMap::new(),
        };

        #[cfg(not(windows))]
        let profile = LocalProfile {
            name: "PTY probe".to_owned(),
            program: PathBuf::from("/bin/sh"),
            args: vec!["-lc".to_owned(), "printf CSHELL_PTY_OK".to_owned()],
            cwd_policy: WorkingDirectoryPolicy::Inherit,
            env_overrides: BTreeMap::new(),
        };

        let mut session = PtySession::spawn(&profile, TerminalSize::cells(24, 80)).unwrap();
        let reader = session.take_reader().unwrap();

        let (sender, receiver) = mpsc::channel();
        std::thread::spawn(move || {
            let mut reader = reader;
            let mut buffer = vec![0_u8; 4096];
            loop {
                match reader.read(&mut buffer) {
                    Ok(0) => {
                        let _send_result = sender.send(Ok(Vec::new()));
                        break;
                    }
                    Ok(count) => {
                        if sender.send(Ok(buffer[..count].to_vec())).is_err() {
                            break;
                        }
                    }
                    Err(error) => {
                        let _send_result = sender.send(Err(error));
                        break;
                    }
                }
            }
        });

        let mut terminal = AlacrittyTerminalEngine::new(TerminalSize::cells(24, 80));
        let mut output = Vec::new();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let status = loop {
            while let Ok(chunk) = receiver.try_recv() {
                let chunk = chunk.unwrap();
                if chunk.is_empty() {
                    continue;
                }
                output.extend_from_slice(&chunk);
                let delta = terminal.feed(&chunk);
                for response in delta.terminal_responses {
                    session.write_all(&response).unwrap();
                }
            }
            if let Some(status) = session.try_wait().unwrap() {
                break status;
            }
            if std::time::Instant::now() >= deadline {
                session.kill().unwrap();
                panic!("PTY child did not exit within five seconds");
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        session.close_input();
        drop(session);
        while let Ok(chunk) = receiver.recv_timeout(Duration::from_millis(50)) {
            let chunk = chunk.unwrap();
            if chunk.is_empty() {
                break;
            }
            output.extend_from_slice(&chunk);
        }
        let output = String::from_utf8_lossy(&output);
        assert!(status.success(), "PTY status: {status}; output: {output:?}");
        #[cfg(windows)]
        assert!(!output.trim().is_empty(), "PTY output was empty");
        #[cfg(not(windows))]
        assert!(output.contains("CSHELL_PTY_OK"), "PTY output: {output:?}");
    }

    #[test]
    fn killing_a_pty_session_terminates_descendants() {
        let directory = tempfile::tempdir().unwrap();
        let heartbeat = directory.path().join("descendant-heartbeat");
        let profile = LocalProfile {
            name: "PTY process tree probe".to_owned(),
            program: std::env::current_exe().unwrap(),
            args: vec![
                "--ignored".to_owned(),
                "--exact".to_owned(),
                "tests::process_tree_helper".to_owned(),
                "--nocapture".to_owned(),
            ],
            cwd_policy: WorkingDirectoryPolicy::Inherit,
            env_overrides: BTreeMap::from([
                ("TEST_PROCESS_TREE_HELPER".to_owned(), "parent".to_owned()),
                (
                    "TEST_PROCESS_TREE_HEARTBEAT".to_owned(),
                    heartbeat.to_string_lossy().into_owned(),
                ),
            ]),
        };
        let mut session = PtySession::spawn(&profile, TerminalSize::cells(24, 80)).unwrap();
        let reader = session.take_reader().unwrap();
        let (sender, receiver) = mpsc::channel();
        std::thread::spawn(move || {
            let mut reader = reader;
            let mut buffer = [0_u8; 4096];
            while let Ok(count) = reader.read(&mut buffer) {
                if count == 0 || sender.send(buffer[..count].to_vec()).is_err() {
                    break;
                }
            }
        });

        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        let mut output = Vec::new();
        let mut answered_cursor_query = false;
        loop {
            if let Ok(chunk) = receiver.recv_timeout(Duration::from_millis(50)) {
                output.extend_from_slice(&chunk);
            }
            if !answered_cursor_query && output.windows(4).any(|window| window == b"\x1b[6n") {
                session.write_all(b"\x1b[1;1R").unwrap();
                answered_cursor_query = true;
            }
            let descendant_started =
                String::from_utf8_lossy(&output).contains("CSHELL_DESCENDANT_STARTED");
            let heartbeat_started = heartbeat
                .metadata()
                .is_ok_and(|metadata| metadata.len() >= 3);
            if descendant_started && heartbeat_started {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "descendant did not start: {:?}",
                String::from_utf8_lossy(&output)
            );
        }

        session.kill().unwrap();
        std::thread::sleep(Duration::from_millis(200));
        let settled_length = heartbeat.metadata().unwrap().len();
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(
            heartbeat.metadata().unwrap().len(),
            settled_length,
            "descendant continued writing after the PTY process tree was terminated"
        );
    }

    #[test]
    #[ignore = "invoked as a subprocess by the process-tree test"]
    fn process_tree_helper() {
        let Some(mode) = std::env::var_os("TEST_PROCESS_TREE_HELPER") else {
            return;
        };
        let heartbeat = std::env::var_os("TEST_PROCESS_TREE_HEARTBEAT").unwrap();
        if mode == "parent" {
            let mut child = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--ignored",
                    "--exact",
                    "tests::process_tree_helper",
                    "--nocapture",
                ])
                .env("TEST_PROCESS_TREE_HELPER", "descendant")
                .env("TEST_PROCESS_TREE_HEARTBEAT", &heartbeat)
                .spawn()
                .unwrap();
            println!("CSHELL_DESCENDANT_STARTED={}", child.id());
            std::io::stdout().flush().unwrap();
            child.wait().unwrap();
            return;
        }

        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(heartbeat)
            .unwrap();
        #[cfg(unix)]
        crate::unix_process_tree::make_self_foreground().unwrap();
        loop {
            file.write_all(b"x").unwrap();
            file.flush().unwrap();
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn reap_child_falls_back_to_synchronous_wait_when_reaper_thread_spawn_fails() {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };

        #[derive(Debug)]
        struct FakeKiller;
        impl portable_pty::ChildKiller for FakeKiller {
            fn kill(&mut self) -> std::io::Result<()> {
                Ok(())
            }
            fn clone_killer(&self) -> Box<dyn portable_pty::ChildKiller + Send + Sync> {
                Box::new(Self)
            }
        }

        #[derive(Debug)]
        struct FakeChild {
            waits: Arc<AtomicUsize>,
        }
        impl portable_pty::ChildKiller for FakeChild {
            fn kill(&mut self) -> std::io::Result<()> {
                Ok(())
            }
            fn clone_killer(&self) -> Box<dyn portable_pty::ChildKiller + Send + Sync> {
                Box::new(FakeKiller)
            }
        }
        impl portable_pty::Child for FakeChild {
            fn try_wait(&mut self) -> std::io::Result<Option<portable_pty::ExitStatus>> {
                Ok(None)
            }
            fn wait(&mut self) -> std::io::Result<portable_pty::ExitStatus> {
                self.waits.fetch_add(1, Ordering::AcqRel);
                Ok(portable_pty::ExitStatus::with_exit_code(0))
            }
            fn process_id(&self) -> Option<u32> {
                Some(42)
            }
            #[cfg(windows)]
            fn as_raw_handle(&self) -> Option<std::os::windows::io::RawHandle> {
                None
            }
        }

        let waits = Arc::new(AtomicUsize::new(0));
        super::reap_child_with(
            Box::new(FakeChild {
                waits: Arc::clone(&waits),
            }),
            |_task| {
                Err(std::io::Error::other(
                    "injected EAGAIN reaper spawn failure",
                ))
            },
        );
        assert_eq!(
            waits.load(Ordering::Acquire),
            1,
            "failed reaper thread spawn must reclaim the child handle and wait synchronously"
        );
    }

    #[cfg(unix)]
    #[test]
    fn unguarded_terminate_kills_same_pgid_descendant_after_group_leader_exits() {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("bg.pid");
        let command = format!(
            "sleep 30 </dev/null >/dev/null 2>&1 & echo $! > '{}'; exit 0",
            pid_file.display()
        );
        let profile = LocalProfile {
            program: "/bin/sh".into(),
            args: vec!["-c".into(), command],
            ..LocalProfile::platform_default()
        };
        let mut session = PtySession::spawn(&profile, TerminalSize::cells(24, 80)).unwrap();

        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let bg_pid: libc::pid_t = loop {
            if let Ok(raw) = std::fs::read_to_string(&pid_file)
                && let Ok(parsed) = raw.trim().parse::<libc::pid_t>()
                && parsed > 0
            {
                break parsed;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for background child PID"
            );
            std::thread::sleep(Duration::from_millis(20));
        };

        // Give the direct `/bin/sh` leader time to exit as a zombie while `sleep` stays alive
        // in the same PGID; do NOT call `try_wait()` before `terminate()`.
        std::thread::sleep(Duration::from_millis(100));
        session.terminate().unwrap();

        let kill_deadline = std::time::Instant::now() + Duration::from_secs(2);
        loop {
            if !crate::unix_process_tree::pid_alive(bg_pid) {
                break;
            }
            assert!(
                std::time::Instant::now() < kill_deadline,
                "same-PGID background process {bg_pid} survived terminate() after leader exit"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}
