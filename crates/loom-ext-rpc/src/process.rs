//! Shared process-group and bounded-buffering helpers for the async RPC
//! transport.

use std::time::Duration;

/// Default time to wait for a child to exit after stdin closes before kill.
pub const DEFAULT_SHUTDOWN_GRACE: Duration = Duration::from_millis(1000);
/// Default cap for one buffered stderr line before excess bytes are discarded.
pub const DEFAULT_MAX_STDERR_LINE_BYTES: usize = 64 * 1024;

/// Observed child exit state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RpcExit {
    pub code: Option<i32>,
    pub success: bool,
}

/// Appends up to `cap - buffer.len()` bytes from `chunk` into `buffer`,
/// setting `truncated` if any bytes are discarded.
pub(crate) fn append_capped(buffer: &mut Vec<u8>, chunk: &[u8], cap: usize, truncated: &mut bool) {
    let remaining = cap.saturating_sub(buffer.len());
    if remaining == 0 {
        if !chunk.is_empty() {
            *truncated = true;
        }
        return;
    }
    if chunk.len() <= remaining {
        buffer.extend_from_slice(chunk);
    } else {
        buffer.extend_from_slice(&chunk[..remaining]);
        *truncated = true;
    }
}

#[cfg(unix)]
pub(crate) fn kill_process_group(pgid: u32, signal: libc::c_int) {
    if let Ok(pgid) = libc::pid_t::try_from(pgid)
        && pgid > 0
    {
        // SAFETY: pgid is the positive process group id created via setpgid(0, 0).
        unsafe {
            libc::killpg(pgid, signal);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn append_capped_truncates_and_tracks_overflow() {
        let mut buf = Vec::new();
        let mut truncated = false;

        append_capped(&mut buf, b"hello", 8, &mut truncated);
        assert_eq!(buf, b"hello");
        assert!(!truncated);

        append_capped(&mut buf, b"world", 8, &mut truncated);
        assert_eq!(buf, b"hellowor");
        assert!(truncated);

        // Appending an empty chunk when already full does not change state.
        let mut full = b"abcd".to_vec();
        let mut full_truncated = false;
        append_capped(&mut full, b"", 4, &mut full_truncated);
        assert!(!full_truncated);
        append_capped(&mut full, b"x", 4, &mut full_truncated);
        assert_eq!(full, b"abcd");
        assert!(full_truncated);
    }

    #[cfg(unix)]
    #[test]
    fn kill_process_group_terminates_isolated_child() {
        use std::os::unix::process::CommandExt;
        use std::process::{Command, Stdio};
        use std::time::Instant;

        let mut command = Command::new("sleep");
        command
            .arg("30")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        // SAFETY: setpgid(0, 0) is async-signal-safe and isolates the child.
        unsafe {
            command.pre_exec(|| {
                if libc::setpgid(0, 0) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut child = command.spawn().unwrap();
        let pid = child.id();
        kill_process_group(pid, libc::SIGKILL);
        let deadline = Instant::now() + Duration::from_secs(2);
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            assert!(Instant::now() < deadline, "child was not terminated");
            std::thread::sleep(Duration::from_millis(10));
        };
        assert!(!status.success());
    }
}
