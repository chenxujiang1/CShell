//! Minimal Unix PTY guardian used before any async runtime is initialized.

#![allow(unsafe_code)]

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::io;
use std::mem::MaybeUninit;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::process::{Child, Command};
use std::thread;
use std::time::{Duration, Instant};

pub const PTY_GUARDIAN_MODE_ARG: &str = "--cshell-pty-guardian-v1";
const POLL_INTERVAL: Duration = Duration::from_millis(20);
const TERM_GRACE: Duration = Duration::from_millis(150);

#[derive(Clone, Copy, Debug)]
struct ProcessEntry {
    pid: libc::pid_t,
    parent: libc::pid_t,
    session: libc::pid_t,
    birth: (u64, u64),
}

/// Runs guardian mode when the first argument is the private mode marker.
///
/// The remaining arguments are the owner PID, local profile program, and argv.
/// Call this before starting tracing, threads, or an async runtime.
pub fn run_pty_guardian_from_args() -> io::Result<Option<i32>> {
    let mut arguments = std::env::args_os();
    let _executable = arguments.next();
    if arguments.next().as_deref() != Some(OsStr::new(PTY_GUARDIAN_MODE_ARG)) {
        return Ok(None);
    }
    let owner_pid = arguments
        .next()
        .and_then(|value| value.to_str().and_then(|value| value.parse().ok()))
        .ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "guardian owner PID is invalid")
        })?;
    let program = arguments.next().ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "guardian program is missing")
    })?;
    run_guardian(owner_pid, program, arguments.collect()).map(Some)
}

fn run_guardian(
    owner_pid: libc::pid_t,
    program: OsString,
    arguments: Vec<OsString>,
) -> io::Result<i32> {
    let guardian_pid = current_pid();
    if session_id(0)? != guardian_pid {
        return Err(io::Error::other("PTY guardian is not its session leader"));
    }
    configure_guardian_signals()?;

    let mut command = Command::new(program);
    command.args(arguments);
    // SAFETY: guardian mode is deliberately single-threaded. The callback only
    // invokes async-signal-safe libc functions before exec.
    unsafe {
        command.pre_exec(|| {
            if libc::setpgid(0, 0) == -1 {
                return Err(io::Error::last_os_error());
            }
            // Guardian ignores SIGTTOU before we reset signal dispositions below,
            // so switching the PTY foreground process group cannot stop the child.
            if libc::tcsetpgrp(libc::STDIN_FILENO, libc::getpid()) == -1 {
                let err = io::Error::last_os_error();
                if err.raw_os_error() != Some(libc::ENOTTY) {
                    return Err(err);
                }
            }
            for sig in [
                libc::SIGHUP,
                libc::SIGINT,
                libc::SIGQUIT,
                libc::SIGTSTP,
                libc::SIGTTIN,
                libc::SIGTTOU,
            ] {
                if libc::signal(sig, libc::SIG_DFL) == libc::SIG_ERR {
                    return Err(io::Error::last_os_error());
                }
            }
            let mut empty = MaybeUninit::<libc::sigset_t>::zeroed().assume_init();
            if libc::sigemptyset(&mut empty) == -1
                || libc::sigprocmask(libc::SIG_SETMASK, &raw const empty, std::ptr::null_mut())
                    == -1
            {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = command.spawn()?;
    let child_pid = libc::pid_t::try_from(child.id())
        .map_err(|_| io::Error::other("guarded child PID exceeds pid_t"))?;

    loop {
        if parent_pid() != owner_pid || termination_requested()? {
            terminate_descendants(Some((child, child_pid)), guardian_pid, process_snapshot)?;
            return Ok(1);
        }
        if let Some(status) = child.try_wait()? {
            terminate_descendants(None, guardian_pid, process_snapshot)?;
            return Ok(status
                .code()
                .unwrap_or_else(|| 128 + status.signal().unwrap_or(1)));
        }
        thread::sleep(POLL_INTERVAL);
    }
}

fn configure_guardian_signals() -> io::Result<()> {
    // SAFETY: guardian mode is single-threaded and changes only its own dispositions/mask.
    unsafe {
        for sig in [
            libc::SIGHUP,
            libc::SIGINT,
            libc::SIGQUIT,
            libc::SIGTSTP,
            libc::SIGTTIN,
            libc::SIGTTOU,
        ] {
            if libc::signal(sig, libc::SIG_IGN) == libc::SIG_ERR {
                return Err(io::Error::last_os_error());
            }
        }
        let mut blocked = MaybeUninit::<libc::sigset_t>::zeroed().assume_init();
        if libc::sigemptyset(&mut blocked) == -1
            || libc::sigaddset(&mut blocked, libc::SIGTERM) == -1
            || libc::sigprocmask(libc::SIG_BLOCK, &raw const blocked, std::ptr::null_mut()) == -1
        {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

fn termination_requested() -> io::Result<bool> {
    // SAFETY: sigpending writes a complete signal set and sigismember reads it.
    unsafe {
        let mut pending = MaybeUninit::<libc::sigset_t>::zeroed().assume_init();
        if libc::sigpending(&mut pending) == -1 {
            return Err(io::Error::last_os_error());
        }
        Ok(libc::sigismember(&pending, libc::SIGTERM) == 1)
    }
}

fn terminate_descendants(
    mut child: Option<(Child, libc::pid_t)>,
    guardian_session: libc::pid_t,
    snapshot: impl Fn() -> io::Result<Vec<ProcessEntry>>,
) -> io::Result<()> {
    let mut first_error = None;
    // Capture descendants before SIGTERM can reparent them. Enumeration
    // errors never prevent signalling the directly owned child.
    let mut targets = scan_targets(&snapshot, &child, guardian_session, &mut first_error);
    if let Some((_, pid)) = &child {
        // The guardian alone waits on this child. Its PID is still reserved
        // until the first successful reap, even if it has already exited.
        keep_first_error(&mut first_error, send_signal(*pid, libc::SIGTERM));
    }
    keep_first_error(&mut first_error, signal_targets(&targets, libc::SIGTERM));

    let deadline = Instant::now() + TERM_GRACE;
    while Instant::now() < deadline {
        reap_if_exited(&mut child, &mut first_error);
        if child.is_none()
            && !targets
                .iter()
                .any(|(pid, birth)| same_process(*pid, *birth))
        {
            // Still rescan before returning to catch newly reparented children.
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }

    reap_if_exited(&mut child, &mut first_error);
    targets.extend(scan_targets(
        &snapshot,
        &child,
        guardian_session,
        &mut first_error,
    ));
    if let Some((direct, _)) = &mut child {
        keep_first_error(&mut first_error, direct.kill());
    }
    keep_first_error(&mut first_error, signal_targets(&targets, libc::SIGKILL));

    for _ in 0..10 {
        reap_if_exited(&mut child, &mut first_error);
        if child.is_none() {
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    if child.is_some() {
        first_error.get_or_insert_with(|| {
            io::Error::new(
                io::ErrorKind::TimedOut,
                "direct PTY child did not exit after SIGKILL",
            )
        });
    }
    first_error.map_or(Ok(()), Err)
}

fn reap_if_exited(child: &mut Option<(Child, libc::pid_t)>, first_error: &mut Option<io::Error>) {
    let Some((direct, _)) = child else { return };
    match direct.try_wait() {
        Ok(Some(_)) => {
            child.take();
        }
        Ok(None) => {}
        Err(error) => {
            if error.raw_os_error() == Some(libc::ECHILD) {
                // No waitable child remains. Do not reuse the numeric PID.
                child.take();
            }
            keep_first_error(first_error, Err(error));
        }
    }
}

fn scan_targets(
    snapshot: &impl Fn() -> io::Result<Vec<ProcessEntry>>,
    child: &Option<(Child, libc::pid_t)>,
    guardian_session: libc::pid_t,
    first_error: &mut Option<io::Error>,
) -> BTreeMap<libc::pid_t, (u64, u64)> {
    match snapshot() {
        Ok(entries) => collect_targets(
            entries,
            child.as_ref().map(|(_, pid)| *pid),
            guardian_session,
        ),
        Err(error) => {
            keep_first_error(first_error, Err(error));
            BTreeMap::new()
        }
    }
}

fn collect_targets(
    entries: Vec<ProcessEntry>,
    root: Option<libc::pid_t>,
    guardian_session: libc::pid_t,
) -> BTreeMap<libc::pid_t, (u64, u64)> {
    // Never allow kernel (PID 0) or init/launchd (PID 1) to enter the transitive
    // closure, even for synthetic or privileged snapshots.
    let entries: Vec<_> = entries.into_iter().filter(|entry| entry.pid > 1).collect();
    let mut targets: BTreeSet<_> = root.filter(|pid| *pid > 1).into_iter().collect();
    loop {
        let before = targets.len();
        for entry in &entries {
            if entry.session == guardian_session || targets.contains(&entry.parent) {
                targets.insert(entry.pid);
            }
        }
        if targets.len() == before {
            break;
        }
    }
    let own_pid = current_pid();
    entries
        .into_iter()
        .filter(|entry| {
            entry.pid > 1
                && entry.pid != own_pid
                && Some(entry.pid) != root
                && targets.contains(&entry.pid)
        })
        .map(|entry| (entry.pid, entry.birth))
        .collect()
}

#[cfg(target_os = "linux")]
fn process_snapshot() -> io::Result<Vec<ProcessEntry>> {
    Ok(std::fs::read_dir("/proc")?
        .filter_map(Result::ok)
        .filter_map(|entry| entry.file_name().to_str()?.parse().ok())
        .filter(|pid: &libc::pid_t| *pid > 1)
        .filter_map(process_entry)
        .collect())
}

#[cfg(target_os = "linux")]
fn process_entry(pid: libc::pid_t) -> Option<ProcessEntry> {
    if pid <= 1 {
        return None;
    }
    let bytes = std::fs::read(format!("/proc/{pid}/stat")).ok()?;
    let stat = String::from_utf8_lossy(&bytes);
    // The parenthesized program name may contain whitespace and parentheses.
    let mut fields = stat.rsplit_once(')')?.1.split_whitespace();
    fields.next()?; // process state
    let parent = fields.next()?.parse().ok()?;
    fields.next()?; // process group ID
    let session = fields.next()?.parse().ok()?;
    let start_ticks = fields.nth(15)?.parse().ok()?;
    Some(ProcessEntry {
        pid,
        parent,
        session,
        birth: (start_ticks, 0),
    })
}

#[cfg(target_os = "macos")]
fn process_snapshot() -> io::Result<Vec<ProcessEntry>> {
    // SAFETY: passing a null buffer requests the process count only.
    let count = unsafe { libc::proc_listallpids(std::ptr::null_mut(), 0) };
    if count <= 0 {
        return Err(io::Error::last_os_error());
    }
    let mut pids = vec![0 as libc::pid_t; count as usize + 64];
    let capacity = libc::c_int::try_from(std::mem::size_of_val(pids.as_slice()))
        .map_err(|_| io::Error::other("PTY process list exceeds libproc limits"))?;
    // SAFETY: the buffer can hold capacity bytes and is initialized.
    let written = unsafe { libc::proc_listallpids(pids.as_mut_ptr().cast(), capacity) };
    if written <= 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(pids
        .into_iter()
        .take(written as usize)
        .filter(|pid| *pid > 1)
        .filter_map(process_entry)
        .collect())
}

#[cfg(target_os = "macos")]
fn process_entry(pid: libc::pid_t) -> Option<ProcessEntry> {
    if pid <= 1 {
        return None;
    }
    let mut info = MaybeUninit::<libc::proc_bsdinfo>::uninit();
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    // SAFETY: the buffer has the correct size for PROC_PIDTBSDINFO.
    let written = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTBSDINFO,
            0,
            info.as_mut_ptr().cast(),
            size,
        )
    };
    if written != size {
        return None;
    }
    // SAFETY: libproc reported that it initialized the complete structure.
    let info = unsafe { info.assume_init() };
    Some(ProcessEntry {
        pid,
        parent: libc::pid_t::try_from(info.pbi_ppid).ok()?,
        session: session_id(pid).ok()?,
        birth: (info.pbi_start_tvsec, info.pbi_start_tvusec),
    })
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn process_snapshot() -> io::Result<Vec<ProcessEntry>> {
    // Direct-child cleanup still works on Unix systems without an enumerator.
    Ok(Vec::new())
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn process_entry(_: libc::pid_t) -> Option<ProcessEntry> {
    None
}

fn signal_targets(
    targets: &BTreeMap<libc::pid_t, (u64, u64)>,
    signal: libc::c_int,
) -> io::Result<()> {
    let mut first_error = None;
    for (pid, birth) in targets {
        if same_process(*pid, *birth) {
            keep_first_error(&mut first_error, send_signal(*pid, signal));
        }
    }
    first_error.map_or(Ok(()), Err)
}

fn send_signal(pid: libc::pid_t, signal: libc::c_int) -> io::Result<()> {
    // SAFETY: callers supply a positively identified child or descendant PID.
    if unsafe { libc::kill(pid, signal) } == 0 {
        return Ok(());
    }
    let error = io::Error::last_os_error();
    if error.raw_os_error() == Some(libc::ESRCH) {
        Ok(())
    } else {
        Err(error)
    }
}

fn keep_first_error(first: &mut Option<io::Error>, result: io::Result<()>) {
    if let Err(error) = result {
        first.get_or_insert(error);
    }
}

fn same_process(pid: libc::pid_t, birth: (u64, u64)) -> bool {
    process_entry(pid).is_some_and(|entry| entry.birth == birth)
}

fn session_id(pid: libc::pid_t) -> io::Result<libc::pid_t> {
    // SAFETY: getsid is read-only.
    let session = unsafe { libc::getsid(pid) };
    if session == -1 {
        Err(io::Error::last_os_error())
    } else {
        Ok(session)
    }
}

fn current_pid() -> libc::pid_t {
    // SAFETY: getpid has no preconditions.
    unsafe { libc::getpid() }
}

fn parent_pid() -> libc::pid_t {
    // SAFETY: getppid has no preconditions.
    unsafe { libc::getppid() }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn direct_child_is_reaped_when_snapshot_fails() -> io::Result<()> {
        let child = Command::new("/bin/sh")
            .args(["-c", "exec sleep 20"])
            .spawn()?;
        let pid = child.id() as libc::pid_t;
        let result = terminate_descendants(Some((child, pid)), session_id(0)?, || {
            Err(io::ErrorKind::PermissionDenied.into())
        });
        assert!(matches!(result, Err(error) if error.kind() == io::ErrorKind::PermissionDenied));
        // SAFETY: pid was our direct child. No wait status should remain.
        assert_eq!(
            unsafe { libc::waitpid(pid, std::ptr::null_mut(), libc::WNOHANG) },
            -1
        );
        assert_eq!(
            io::Error::last_os_error().raw_os_error(),
            Some(libc::ECHILD)
        );
        Ok(())
    }

    #[test]
    fn snapshot_without_live_root_does_not_follow_a_reused_pid() {
        let entries = vec![
            ProcessEntry {
                pid: 301,
                parent: 1,
                session: 301,
                birth: (10, 0),
            },
            ProcessEntry {
                pid: 302,
                parent: 301,
                session: 301,
                birth: (11, 0),
            },
            ProcessEntry {
                pid: 401,
                parent: 1,
                session: 88,
                birth: (12, 0),
            },
        ];
        let targets = collect_targets(entries, None, 88);
        assert!(!targets.contains_key(&301));
        assert!(!targets.contains_key(&302));
        if current_pid() != 401 {
            assert!(targets.contains_key(&401));
        }
    }

    #[test]
    fn collect_targets_never_propagates_through_kernel_or_init_pids() {
        let entries = vec![
            ProcessEntry {
                pid: 0,
                parent: 0,
                session: 88,
                birth: (1, 0),
            },
            ProcessEntry {
                pid: 1,
                parent: 0,
                session: 1,
                birth: (2, 0),
            },
            ProcessEntry {
                pid: 500,
                parent: 1,
                session: 500,
                birth: (3, 0),
            },
            ProcessEntry {
                pid: 501,
                parent: 500,
                session: 500,
                birth: (4, 0),
            },
            ProcessEntry {
                pid: 600,
                parent: 1,
                session: 88,
                birth: (5, 0),
            },
        ];
        let targets = collect_targets(entries, None, 88);
        assert!(!targets.contains_key(&0));
        assert!(!targets.contains_key(&1));
        assert!(!targets.contains_key(&500));
        assert!(!targets.contains_key(&501));
        if current_pid() != 600 {
            assert!(targets.contains_key(&600));
        }
    }
}
