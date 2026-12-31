//! Async Unix stdin reader thread backing [`super::StdinParser`].

use std::io;
use std::time::{Duration, Instant};

use super::{MAX_DRAIN_BYTES, RawTermEvent, StdinParser};

pub(super) struct OwnedFd(pub(super) i32);

impl Drop for OwnedFd {
    fn drop(&mut self) {
        if self.0 >= 0 {
            unsafe {
                libc::close(self.0);
            }
        }
    }
}

fn set_cloexec_nonblock(fd: i32) {
    unsafe {
        let fd_flags = libc::fcntl(fd, libc::F_GETFD, 0);
        if fd_flags >= 0 {
            libc::fcntl(fd, libc::F_SETFD, fd_flags | libc::FD_CLOEXEC);
        }
        let fl_flags = libc::fcntl(fd, libc::F_GETFL, 0);
        if fl_flags >= 0 {
            libc::fcntl(fd, libc::F_SETFL, fl_flags | libc::O_NONBLOCK);
        }
    }
}

/// Async Unix stdin reader backed by a dedicated `poll()` thread and
/// [`StdinParser`].
///
/// Uses a duplicated stdin descriptor and a self-pipe wake handle rather than
/// `tokio::io::unix::AsyncFd` so it works reliably on macOS/BSD ttys and
/// requires no `tokio/net` feature.
pub struct UnixStdinStream {
    rx: Option<tokio::sync::mpsc::Receiver<io::Result<Vec<u8>>>>,
    drain_fd: Option<OwnedFd>,
    wake_tx: Option<OwnedFd>,
    reader: Option<std::thread::JoinHandle<()>>,
    parser: StdinParser,
    pending: std::collections::VecDeque<RawTermEvent>,
    eof: bool,
}

impl UnixStdinStream {
    /// Open a duplicated stdin reader thread and seed any startup type-ahead.
    pub fn new(esc_timeout: Duration, replayed_input: &[u8]) -> io::Result<Self> {
        let thread_fd = unsafe { libc::fcntl(libc::STDIN_FILENO, libc::F_DUPFD_CLOEXEC, 0) };
        if thread_fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let thread_fd = OwnedFd(thread_fd);

        let drain_fd = unsafe { libc::fcntl(libc::STDIN_FILENO, libc::F_DUPFD_CLOEXEC, 0) };
        if drain_fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let drain_fd = OwnedFd(drain_fd);

        Self::from_fds(thread_fd, Some(drain_fd), esc_timeout, replayed_input)
    }

    pub(super) fn from_fds(
        thread_fd: OwnedFd,
        drain_fd: Option<OwnedFd>,
        esc_timeout: Duration,
        replayed_input: &[u8],
    ) -> io::Result<Self> {
        let mut pipe_fds = [0i32; 2];
        if unsafe { libc::pipe(pipe_fds.as_mut_ptr()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        set_cloexec_nonblock(pipe_fds[0]);
        set_cloexec_nonblock(pipe_fds[1]);
        let wake_rx = OwnedFd(pipe_fds[0]);
        let wake_tx = OwnedFd(pipe_fds[1]);

        let (tx, rx) = tokio::sync::mpsc::channel::<io::Result<Vec<u8>>>(64);
        let reader = std::thread::Builder::new()
            .name("loom-stdin".into())
            .spawn(move || stdin_reader_loop(thread_fd, wake_rx, tx))?;

        let mut parser = StdinParser::new(esc_timeout);
        let pending = parser.seed(replayed_input, Instant::now()).into();
        Ok(Self {
            rx: Some(rx),
            drain_fd,
            wake_tx: Some(wake_tx),
            reader: Some(reader),
            parser,
            pending,
            eof: false,
        })
    }

    /// Receive the next parsed terminal event, or `None` on EOF.
    pub async fn next_event(&mut self) -> io::Result<Option<RawTermEvent>> {
        loop {
            if let Some(ev) = self.pending.pop_front() {
                return Ok(Some(ev));
            }
            if self.eof {
                let flushed = self.parser.flush_all();
                if flushed.is_empty() {
                    return Ok(None);
                }
                self.pending.extend(flushed);
                continue;
            }
            let Some(rx) = self.rx.as_mut() else {
                self.eof = true;
                continue;
            };
            let received = if let Some(deadline) = self.parser.next_deadline() {
                let sleep_target = tokio::time::Instant::from_std(deadline);
                tokio::select! {
                    _ = tokio::time::sleep_until(sleep_target) => {
                        let flushed = self.parser.flush_expired(Instant::now());
                        self.pending.extend(flushed);
                        continue;
                    }
                    msg = rx.recv() => msg,
                }
            } else {
                rx.recv().await
            };
            match received {
                Some(Ok(bytes)) if bytes.is_empty() => self.eof = true,
                Some(Ok(bytes)) => {
                    let parsed = self.parser.push(&bytes, Instant::now());
                    self.pending.extend(parsed);
                }
                Some(Err(err)) => return Err(err),
                None => self.eof = true,
            }
        }
    }

    /// Stop the reader thread and briefly drain unread bytes on stdin so
    /// trailing terminal replies do not leak into the parent shell prompt.
    pub fn drain_input(&mut self, duration: Duration) {
        self.stop_reader();
        if duration.is_zero() {
            return;
        }
        let Some(fd) = self.drain_fd.as_ref().map(|f| f.0) else {
            return;
        };
        let orig_flags = unsafe { libc::fcntl(fd, libc::F_GETFL, 0) };
        if orig_flags >= 0 {
            unsafe {
                libc::fcntl(fd, libc::F_SETFL, orig_flags | libc::O_NONBLOCK);
            }
        }
        struct FlagsGuard {
            fd: i32,
            orig_flags: i32,
        }
        impl Drop for FlagsGuard {
            fn drop(&mut self) {
                if self.orig_flags >= 0 {
                    unsafe {
                        libc::fcntl(self.fd, libc::F_SETFL, self.orig_flags);
                    }
                }
            }
        }
        let _guard = FlagsGuard { fd, orig_flags };

        let deadline = Instant::now() + duration;
        let mut buf = [0u8; 4096];
        let mut total = 0usize;
        while total < MAX_DRAIN_BYTES {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let remaining_ms = deadline
                .saturating_duration_since(now)
                .as_millis()
                .min(i32::MAX as u128) as i32;
            let mut pfd = libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            };
            let ready = unsafe { libc::poll(&mut pfd, 1, remaining_ms) };
            if ready <= 0 || pfd.revents & libc::POLLIN == 0 {
                break;
            }
            let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast::<libc::c_void>(), buf.len()) };
            if n <= 0 {
                break;
            }
            total += n as usize;
        }
    }

    pub(super) fn stop_reader(&mut self) {
        // Close, drain, and drop the receiver before joining so any reader
        // thread blocked in `tx.blocking_send` wakes immediately with `Err`
        // instead of deadlocking with `handle.join()`.
        if let Some(mut rx) = self.rx.take() {
            rx.close();
            while rx.try_recv().is_ok() {}
        }
        if let Some(wake) = self.wake_tx.take() {
            let byte = [1u8; 1];
            unsafe {
                libc::write(wake.0, byte.as_ptr().cast::<libc::c_void>(), 1);
            }
        }
        if let Some(handle) = self.reader.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for UnixStdinStream {
    fn drop(&mut self) {
        self.stop_reader();
    }
}

fn stdin_reader_loop(
    stdin_fd: OwnedFd,
    wake_rx: OwnedFd,
    tx: tokio::sync::mpsc::Sender<io::Result<Vec<u8>>>,
) {
    let mut buf = [0u8; 4096];
    loop {
        let mut pfds = [
            libc::pollfd {
                fd: stdin_fd.0,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: wake_rx.0,
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        let ready = unsafe { libc::poll(pfds.as_mut_ptr(), 2, -1) };
        if ready < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            let _ = tx.blocking_send(Err(err));
            return;
        }
        if pfds[1].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0 {
            return;
        }
        if pfds[0].revents & (libc::POLLIN | libc::POLLHUP) != 0 {
            let n = unsafe {
                libc::read(
                    stdin_fd.0,
                    buf.as_mut_ptr().cast::<libc::c_void>(),
                    buf.len(),
                )
            };
            if n > 0 {
                if tx.blocking_send(Ok(buf[..n as usize].to_vec())).is_err() {
                    return;
                }
            } else if n == 0 {
                let _ = tx.blocking_send(Ok(Vec::new()));
                return;
            } else {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted
                    || err.kind() == io::ErrorKind::WouldBlock
                {
                    continue;
                }
                let _ = tx.blocking_send(Err(err));
                return;
            }
        } else if pfds[0].revents & libc::POLLERR != 0 {
            let _ = tx.blocking_send(Ok(Vec::new()));
            return;
        }
    }
}
