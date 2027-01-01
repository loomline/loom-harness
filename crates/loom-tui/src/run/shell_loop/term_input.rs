//! Unified terminal event stream bridging the Unix `StdinBuffer` (with
//! `SIGWINCH` resize delivery) and the `crossterm` fallback on Windows/non-TTY.

use std::io;
use std::time::Duration;

use crossterm::event::EventStream as CrosstermEventStream;
use futures::StreamExt;

use crate::input::convert_event;
use crate::term::stdin_buffer::RawTermEvent;

#[cfg(unix)]
use crate::input::TermInput;
#[cfg(unix)]
use crate::term::stdin_buffer::{UnixStdinStream, default_esc_timeout};

const EXIT_DRAIN_TIMEOUT: Duration = Duration::from_millis(20);

pub(in crate::run) enum TermInputStream {
    #[cfg(unix)]
    Unix {
        stdin: Option<UnixStdinStream>,
        sigwinch: Option<tokio::signal::unix::Signal>,
    },
    Crossterm(CrosstermEventStream),
}

impl TermInputStream {
    /// Open the platform terminal input stream, seeding any type-ahead bytes
    /// preserved by the startup capability probe.
    pub(super) fn open(replayed_input: &[u8]) -> Self {
        #[cfg(unix)]
        {
            if let Ok(stdin) = UnixStdinStream::new(default_esc_timeout(), replayed_input) {
                let sigwinch =
                    tokio::signal::unix::signal(tokio::signal::unix::SignalKind::window_change())
                        .ok();
                return Self::Unix {
                    stdin: Some(stdin),
                    sigwinch,
                };
            }
        }
        #[cfg(not(unix))]
        let _ = replayed_input;
        Self::Crossterm(CrosstermEventStream::new())
    }

    /// Stop reading stdin before handing the terminal to an external editor or
    /// `SIGTSTP` job control so the child process owns `STDIN_FILENO` cleanly.
    pub(super) fn pause(&mut self) {
        #[cfg(unix)]
        if let Self::Unix { stdin, .. } = self {
            stdin.take();
        }
    }

    /// Resume reading stdin after returning from an external editor or suspend.
    pub(super) fn resume(&mut self) -> io::Result<()> {
        #[cfg(unix)]
        {
            self.resume_with(|| UnixStdinStream::new(default_esc_timeout(), &[]))?;
        }
        Ok(())
    }

    #[cfg(unix)]
    fn resume_with<F>(&mut self, reopen: F) -> io::Result<()>
    where
        F: FnOnce() -> io::Result<UnixStdinStream>,
    {
        if let Self::Unix { stdin, .. } = self
            && stdin.is_none()
        {
            *stdin = Some(reopen()?);
        }
        Ok(())
    }

    /// Receive the next decoded terminal event.
    pub(super) async fn next(&mut self) -> Option<io::Result<RawTermEvent>> {
        match self {
            #[cfg(unix)]
            Self::Unix { stdin, sigwinch } => {
                let stdin = stdin.as_mut()?;
                if let Some(winch) = sigwinch.as_mut() {
                    tokio::select! {
                        ev = stdin.next_event() => ev.transpose(),
                        Some(()) = winch.recv() => {
                            let (width, height) = crossterm::terminal::size().unwrap_or((80, 24));
                            Some(Ok(RawTermEvent::Input(TermInput::Resize { width, height })))
                        }
                    }
                } else {
                    stdin.next_event().await.transpose()
                }
            }
            Self::Crossterm(stream) => loop {
                match stream.next().await {
                    Some(Ok(event)) => {
                        if let Some(input) = convert_event(event) {
                            return Some(Ok(RawTermEvent::Input(input)));
                        }
                    }
                    Some(Err(err)) => return Some(Err(err)),
                    None => return None,
                }
            },
        }
    }

    /// Drain stray late escape/release bytes on exit (e.g. over high-latency SSH).
    pub(super) fn drain_on_exit(&mut self) {
        #[cfg(unix)]
        if let Self::Unix {
            stdin: Some(stdin), ..
        } = self
        {
            stdin.drain_input(EXIT_DRAIN_TIMEOUT);
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn resume_propagates_stdin_reopen_error() {
        let mut stream = TermInputStream::Unix {
            stdin: None,
            sigwinch: None,
        };
        let err = stream
            .resume_with(|| Err(io::Error::new(io::ErrorKind::BrokenPipe, "stdin closed")))
            .expect_err("reopen failure must propagate Err");
        assert_eq!(err.kind(), io::ErrorKind::BrokenPipe);
        assert!(matches!(stream, TermInputStream::Unix { stdin: None, .. }));
    }
}
