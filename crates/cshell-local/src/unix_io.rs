//! Interruptible Unix PTY I/O for the daemon's paired transport workers.
#![allow(unsafe_code)]

use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::fd::{AsRawFd, BorrowedFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::sync::Arc;

#[derive(Debug)]
pub struct PtyIoShutdown(UnixStream);

impl Drop for PtyIoShutdown {
    fn drop(&mut self) {
        // Leave EOF readable, so both pollers observe it independently.
        let _ = self.0.shutdown(Shutdown::Write);
    }
}

struct Wait {
    master: OwnedFd,
    wake: UnixStream,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Readiness {
    Ready,
    Closed,
    Drain,
    Error,
}

impl Wait {
    fn ready(&self, events: libc::c_short) -> io::Result<Readiness> {
        let mut fds = [
            libc::pollfd {
                fd: self.master.as_raw_fd(),
                events,
                revents: 0,
            },
            libc::pollfd {
                fd: self.wake.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        loop {
            // SAFETY: the descriptors remain owned by self and fds contains
            // the two initialized entries passed to poll.
            if unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, -1) } >= 0 {
                if let Some(readiness) = classify(events, fds[0].revents, fds[1].revents)? {
                    return Ok(readiness);
                }
                continue;
            }
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                return Err(error);
            }
        }
    }
}

fn classify(
    events: libc::c_short,
    master: libc::c_short,
    wake: libc::c_short,
) -> io::Result<Option<Readiness>> {
    if (master | wake) & libc::POLLNVAL != 0 {
        return Err(io::Error::from_raw_os_error(libc::EBADF));
    }
    if wake != 0 || master & libc::POLLHUP != 0 {
        // Finish any readable tail while stopping the writer immediately.
        return Ok(Some(
            if events == libc::POLLIN && master & libc::POLLIN != 0 {
                Readiness::Drain
            } else {
                Readiness::Closed
            },
        ));
    }
    if master & libc::POLLERR != 0 {
        return Ok(Some(Readiness::Error));
    }
    Ok((master & events != 0).then_some(Readiness::Ready))
}

fn transfer(
    mut operation: impl FnMut() -> io::Result<usize>,
    mut wait: impl FnMut() -> io::Result<Readiness>,
    closed: io::Result<usize>,
) -> io::Result<usize> {
    loop {
        match operation() {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => match wait()? {
                Readiness::Ready => continue,
                Readiness::Closed => return closed,
                Readiness::Drain => {
                    return match operation() {
                        Err(error) if error.kind() == io::ErrorKind::WouldBlock => closed,
                        result => result,
                    };
                }
                Readiness::Error => {
                    // POLLERR carries no errno. Probe once to obtain the real
                    // I/O result without looping on a persistent error event.
                    return match operation() {
                        Err(error)
                            if matches!(
                                error.kind(),
                                io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                            ) =>
                        {
                            Err(io::Error::other("PTY poll reported an I/O error"))
                        }
                        result => result,
                    };
                }
            },
            result => return result,
        }
    }
}

struct Reader(Box<dyn Read + Send>, Arc<Wait>);
struct Writer(Box<dyn Write + Send>, Arc<Wait>);

impl Read for Reader {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        transfer(|| self.0.read(buffer), || self.1.ready(libc::POLLIN), Ok(0))
    }
}

impl Write for Writer {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        transfer(
            || self.0.write(bytes),
            || self.1.ready(libc::POLLOUT),
            Err(io::ErrorKind::BrokenPipe.into()),
        )
        .map_err(|error| {
            if error.raw_os_error() == Some(libc::EIO) {
                io::ErrorKind::BrokenPipe.into()
            } else {
                error
            }
        })
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

pub(super) type Transport = (Box<dyn Read + Send>, Box<dyn Write + Send>, PtyIoShutdown);

pub(super) fn interruptible(
    fd: RawFd,
    reader: Box<dyn Read + Send>,
    writer: Box<dyn Write + Send>,
) -> io::Result<Transport> {
    let (shutdown, wake) = UnixStream::pair()?;
    // SAFETY: the caller is borrowing its live PTY master, and this clone
    // owns the descriptor polled by the workers.
    let master = unsafe { BorrowedFd::borrow_raw(fd) }.try_clone_to_owned()?;
    let fd = master.as_raw_fd();
    // SAFETY: fcntl reads the status flags of the live master descriptor.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: both PTY workers are prepared to handle WouldBlock on this shared
    // open file description. No worker has started yet.
    if unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(io::Error::last_os_error());
    }
    let wait = Arc::new(Wait { master, wake });
    Ok((
        Box::new(Reader(reader, Arc::clone(&wait))),
        Box::new(Writer(writer, wait)),
        PtyIoShutdown(shutdown),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::time::Duration;

    #[test]
    fn hanging_up_stops_writes_and_allows_buffered_reads() -> io::Result<()> {
        let (master, mut peer) = UnixStream::pair()?;
        let (_shutdown, wake) = UnixStream::pair()?;
        peer.write_all(b"tail")?;
        drop(peer);
        let wait = Wait {
            master: master.try_clone()?.into(),
            wake,
        };
        assert_eq!(wait.ready(libc::POLLOUT)?, Readiness::Closed);
        assert_eq!(wait.ready(libc::POLLIN)?, Readiness::Drain);
        let mut output = [0; 4];
        (&master).read_exact(&mut output)?;
        assert_eq!(&output, b"tail");
        Ok(())
    }

    #[test]
    fn simultaneous_shutdown_allows_buffered_reads_and_stops_writes() -> io::Result<()> {
        let (master, mut peer) = UnixStream::pair()?;
        let (shutdown, wake) = UnixStream::pair()?;
        peer.write_all(b"tail")?;
        drop(PtyIoShutdown(shutdown));
        let wait = Wait {
            master: master.try_clone()?.into(),
            wake,
        };
        assert_eq!(wait.ready(libc::POLLIN)?, Readiness::Drain);
        assert_eq!(wait.ready(libc::POLLOUT)?, Readiness::Closed);
        let mut output = [0; 4];
        (&master).read_exact(&mut output)?;
        assert_eq!(&output, b"tail");
        assert_eq!(wait.ready(libc::POLLIN)?, Readiness::Closed);
        Ok(())
    }

    #[test]
    fn poll_errors_are_probed_once_and_preserve_the_io_result() -> io::Result<()> {
        for events in [libc::POLLIN, libc::POLLOUT] {
            assert_eq!(classify(events, libc::POLLERR, 0)?, Some(Readiness::Error));
            assert_eq!(
                classify(events, libc::POLLERR | libc::POLLNVAL, 0)
                    .err()
                    .and_then(|error| error.raw_os_error()),
                Some(libc::EBADF)
            );
        }
        for (outcome, expected) in [
            (Ok(0), Ok(0)),
            (
                Err(io::Error::from_raw_os_error(libc::EACCES)),
                Err((io::ErrorKind::PermissionDenied, Some(libc::EACCES))),
            ),
            (
                Err(io::ErrorKind::WouldBlock.into()),
                Err((io::ErrorKind::Other, None)),
            ),
            (
                Err(io::ErrorKind::Interrupted.into()),
                Err((io::ErrorKind::Other, None)),
            ),
        ] {
            let mut operations = [Err(io::ErrorKind::WouldBlock.into()), outcome].into_iter();
            let mut waits = 0;
            let result = transfer(
                || {
                    operations
                        .next()
                        .ok_or_else(|| io::Error::other("extra operation"))?
                },
                || {
                    waits += 1;
                    Ok(Readiness::Error)
                },
                Ok(0),
            );
            assert_eq!(waits, 1);
            assert!(operations.next().is_none());
            assert_eq!(
                result.map_err(|error| (error.kind(), error.raw_os_error())),
                expected
            );
        }
        Ok(())
    }

    #[test]
    fn shutdown_releases_a_reader_while_the_peer_is_still_open() -> io::Result<()> {
        let (master, mut peer) = UnixStream::pair()?;
        let (mut reader, mut writer, shutdown) = interruptible(
            master.as_raw_fd(),
            Box::new(master.try_clone()?),
            Box::new(master.try_clone()?),
        )?;
        writer.write_all(b"x")?;
        let mut byte = [0];
        peer.read_exact(&mut byte)?;
        assert_eq!(byte, *b"x");
        peer.write_all(b"y")?;
        reader.read_exact(&mut byte)?;
        assert_eq!(byte, *b"y");

        let (send, receive) = mpsc::channel();
        let worker = std::thread::spawn(move || send.send(reader.read(&mut byte)));
        drop(shutdown);
        let result = receive
            .recv_timeout(Duration::from_secs(2))
            .map_err(io::Error::other)??;
        assert_eq!(result, 0);
        assert!(worker.join().is_ok());
        Ok(())
    }
}
