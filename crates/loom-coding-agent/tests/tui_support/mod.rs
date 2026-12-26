#![allow(dead_code)]

use std::io::{Read, Write};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

use portable_pty::{CommandBuilder, MasterPty, NativePtySystem, PtySize, PtySystem};
use tempfile::tempdir;
use vt100::Parser;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const ROWS: u16 = 30;
const COLS: u16 = 100;
const WAIT_TIMEOUT: Duration = Duration::from_secs(20);

fn sse_text(text: &str) -> ResponseTemplate {
    let content = serde_json::to_string(text).unwrap();
    let body = format!(
        "data: {{\"id\":\"chatcmpl-1\",\"choices\":[{{\"index\":0,\"delta\":{{\"content\":{content}}},\"finish_reason\":null}}]}}\n\ndata: {{\"id\":\"chatcmpl-1\",\"choices\":[{{\"index\":0,\"delta\":{{}},\"finish_reason\":\"stop\"}}]}}\n\ndata: [DONE]\n\n"
    );
    ResponseTemplate::new(200).set_body_raw(body.into_bytes(), "text/event-stream")
}

async fn mount_server(text: &str, delay: Duration) -> MockServer {
    let server = MockServer::start().await;
    let template = if delay.is_zero() {
        sse_text(text)
    } else {
        sse_text(text).set_delay(delay)
    };
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(template)
        .mount(&server)
        .await;
    server
}

pub struct PtyHarness {
    _dir: tempfile::TempDir,
    home: std::path::PathBuf,
    config_dir: std::path::PathBuf,
    pub workspace: std::path::PathBuf,
}

impl PtyHarness {
    pub async fn new(assistant_text: &str) -> (Self, MockServer) {
        Self::new_delayed(assistant_text, Duration::ZERO).await
    }

    pub async fn new_delayed(assistant_text: &str, delay: Duration) -> (Self, MockServer) {
        Self::new_with_notifications(assistant_text, delay, "").await
    }

    /// Build a harness whose user config carries `ui_extra` verbatim under the
    /// `[ui]` table, so callers can inject `[ui]` keys or sub-tables.
    pub async fn new_with_notifications(
        assistant_text: &str,
        delay: Duration,
        ui_extra: &str,
    ) -> (Self, MockServer) {
        let server = mount_server(assistant_text, delay).await;
        Self::with_server(server, ui_extra)
    }

    /// Build a harness backed by a dynamic responder for `/chat/completions`.
    pub async fn new_with_responder<R>(responder: R, ui_extra: &str) -> (Self, MockServer)
    where
        R: wiremock::Respond + 'static,
    {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(responder)
            .mount(&server)
            .await;
        Self::with_server(server, ui_extra)
    }

    fn with_server(server: MockServer, ui_extra: &str) -> (Self, MockServer) {
        let dir = tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let home = root.join("home");
        let config_dir = home.join(".config/loom");
        let workspace = root.join("ws");
        std::fs::create_dir_all(&config_dir).unwrap();
        std::fs::create_dir_all(&workspace).unwrap();
        let config = format!(
            r#"
model = "mock-model"
permission_mode = "bypass"

[ui]
theme = "dark"
{ui_extra}

[providers.mock]
kind = "openai-compatible"
base_url = "{}"
api_key_env = "TEST_API_KEY"

[[providers.mock.models]]
id = "mock-model"
"#,
            server.uri()
        );
        std::fs::write(config_dir.join("config.toml"), config).unwrap();
        (
            Self {
                _dir: dir,
                home,
                config_dir,
                workspace,
            },
            server,
        )
    }

    /// Create a directory next to the main workspace under the shared temp
    /// root and return its path.
    pub fn create_sibling_workspace(&self, name: &str) -> std::path::PathBuf {
        let parent = self.workspace.parent().expect("workspace parent directory");
        let path = parent.join(name);
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    pub fn command(&self, args: &[&str]) -> CommandBuilder {
        let mut cmd = CommandBuilder::new(env!("CARGO_BIN_EXE_loom"));
        cmd.args(args);
        cmd.cwd(&self.workspace);
        cmd.env("HOME", &self.home);
        cmd.env("LOOM_CONFIG_DIR", &self.config_dir);
        cmd.env("TERM", "xterm-256color");
        cmd.env("TEST_API_KEY", "test-key");
        for key in [
            "ANTHROPIC_API_KEY",
            "OPENAI_API_KEY",
            "LOOM_MODEL",
            "LOOM_PROVIDER",
            "LOOM_BASE_URL",
            "TERM_PROGRAM",
            "WT_SESSION",
            "TMUX",
            "STY",
            "ZELLIJ",
            "ZELLIJ_SESSION_NAME",
            "SSH_CONNECTION",
            "SSH_CLIENT",
            "SSH_TTY",
        ] {
            cmd.env_remove(key);
        }
        cmd
    }
}

pub struct PtyChild {
    child: Box<dyn portable_pty::Child + Send + Sync>,
    master: Box<dyn MasterPty + Send>,
    writer: Box<dyn Write + Send>,
    rx: Receiver<Vec<u8>>,
    pub raw: Vec<u8>,
    parser: Parser,
}

impl PtyChild {
    pub fn spawn(harness: &PtyHarness, args: &[&str]) -> Self {
        let pty_system = NativePtySystem::default();
        let pair = pty_system
            .openpty(PtySize {
                rows: ROWS,
                cols: COLS,
                pixel_width: 0,
                pixel_height: 0,
            })
            .unwrap();
        let child = pair.slave.spawn_command(harness.command(args)).unwrap();
        drop(pair.slave);
        let master = pair.master;
        let mut reader = master.try_clone_reader().unwrap();
        let writer = master.take_writer().unwrap();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let mut buffer = [0_u8; 4096];
            loop {
                match reader.read(&mut buffer) {
                    Ok(0) => break,
                    Ok(read) => {
                        if tx.send(buffer[..read].to_vec()).is_err() {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            child,
            master,
            writer,
            rx,
            raw: Vec::new(),
            parser: Parser::new(ROWS, COLS, 2000),
        }
    }

    pub fn send(&mut self, bytes: &[u8]) {
        self.writer.write_all(bytes).unwrap();
        self.writer.flush().unwrap();
    }

    pub fn drain(&mut self, timeout: Duration) {
        match self.rx.recv_timeout(timeout) {
            Ok(chunk) => self.feed(chunk),
            Err(RecvTimeoutError::Timeout) | Err(RecvTimeoutError::Disconnected) => {}
        }
    }

    fn feed(&mut self, chunk: Vec<u8>) {
        self.parser.process(&chunk);
        self.raw.extend_from_slice(&chunk);
    }

    pub fn resize(&mut self, rows: u16, cols: u16) {
        self.master
            .resize(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .unwrap();
        self.parser.set_size(rows, cols);
    }

    pub fn screen_text(&self) -> String {
        self.parser.screen().contents()
    }

    pub fn raw_text(&self) -> String {
        String::from_utf8_lossy(&self.raw).into_owned()
    }

    pub fn is_running(&mut self) -> bool {
        self.child.try_wait().unwrap().is_none()
    }

    pub fn wait_for_raw(&mut self, needle: &str) {
        let deadline = Instant::now() + WAIT_TIMEOUT;
        while Instant::now() < deadline {
            if self.raw_text().contains(needle) {
                return;
            }
            self.drain(Duration::from_millis(50));
        }
        panic!(
            "timed out waiting for raw `{needle}`:\n{}\nraw tail:\n{}",
            self.screen_text(),
            String::from_utf8_lossy(&self.raw)
        );
    }

    /// True when `needle` appears in the emulated terminal scrollback or
    /// visible screen. Steps across the full configured scrollback window and
    /// stops as soon as vt100 clamps the offset to the actual scrollback depth.
    pub fn history_contains(&mut self, needle: &str) -> bool {
        let mut found = false;
        let mut offset = 0usize;
        while offset <= 2000 {
            self.parser.set_scrollback(offset);
            if self.screen_text().contains(needle) {
                found = true;
                break;
            }
            if self.parser.screen().scrollback() < offset {
                break;
            }
            offset += 5;
        }
        self.parser.set_scrollback(0);
        found
    }

    pub fn wait_for_screen(&mut self, needle: &str) {
        let deadline = Instant::now() + WAIT_TIMEOUT;
        while Instant::now() < deadline {
            if self.screen_text().contains(needle) {
                return;
            }
            self.drain(Duration::from_millis(50));
        }
        panic!(
            "timed out waiting for `{needle}` on screen:\n{}\nraw tail:\n{}",
            self.screen_text(),
            String::from_utf8_lossy(&self.raw)
        );
    }

    pub fn wait_for_screen_absent(&mut self, needle: &str) {
        let deadline = Instant::now() + WAIT_TIMEOUT;
        while Instant::now() < deadline {
            if !self.screen_text().contains(needle) {
                return;
            }
            self.drain(Duration::from_millis(50));
        }
        panic!(
            "timed out waiting for `{needle}` to leave screen:\n{}\nraw tail:\n{}",
            self.screen_text(),
            String::from_utf8_lossy(&self.raw)
        );
    }

    /// Wait until the footer shows context usage and remains free of busy
    /// activity labels across a brief settle window so split PTY reads during
    /// a spinner redraw cannot masquerade as idle.
    pub fn wait_for_idle(&mut self) {
        let deadline = Instant::now() + WAIT_TIMEOUT;
        let mut idle_since: Option<Instant> = None;
        while Instant::now() < deadline {
            let screen = self.screen_text();
            let footer = screen
                .lines()
                .rev()
                .find(|line| !line.trim().is_empty())
                .unwrap_or("");
            let idle = footer.contains("ctx ")
                && !footer.contains("working")
                && !footer.contains("compacting")
                && !footer.contains("retrying");
            if idle {
                let since = *idle_since.get_or_insert_with(Instant::now);
                if since.elapsed() >= Duration::from_millis(200) {
                    return;
                }
            } else {
                idle_since = None;
            }
            self.drain(Duration::from_millis(50));
        }
        panic!(
            "timed out waiting for idle footer:\n{}\nraw tail:\n{}",
            self.screen_text(),
            String::from_utf8_lossy(&self.raw)
        );
    }

    pub fn wait_until(&mut self, description: &str, mut check: impl FnMut(&str) -> bool) {
        let deadline = Instant::now() + WAIT_TIMEOUT;
        while Instant::now() < deadline {
            if check(&self.screen_text()) {
                return;
            }
            self.drain(Duration::from_millis(50));
        }
        panic!(
            "timed out waiting for {description}:\n{}\nraw tail:\n{}",
            self.screen_text(),
            String::from_utf8_lossy(&self.raw)
        );
    }

    pub fn wait_for_exit(&mut self) -> portable_pty::ExitStatus {
        let deadline = Instant::now() + WAIT_TIMEOUT;
        while Instant::now() < deadline {
            self.drain(Duration::from_millis(50));
            if let Some(status) = self.child.try_wait().unwrap() {
                // Collect any remaining output flushed before exit.
                while let Ok(chunk) = self.rx.recv_timeout(Duration::from_millis(100)) {
                    self.feed(chunk);
                }
                return status;
            }
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
        panic!(
            "timed out waiting for loom to exit:\n{}\nraw tail:\n{}",
            self.screen_text(),
            String::from_utf8_lossy(&self.raw)
        );
    }
}

impl Drop for PtyChild {
    fn drop(&mut self) {
        let _ = self.child.kill();
    }
}
