//! Shared scaffolding for aterm integration tests.
//!
//! Each test spawns the release binary under an existing X display (typically
//! Xvfb provided by the caller via $DISPLAY), connects to the binary's debug
//! IPC socket, and drives it from Rust. Tests are skipped with a clear log
//! line when DISPLAY is not set, so `cargo test` still passes on a developer
//! laptop without an X server.

#![allow(dead_code)]

use std::fs::File;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

/// Check whether the test environment has an X display available. Tests
/// requiring a window should early-return when this is false.
pub fn has_display() -> bool {
    std::env::var("DISPLAY")
        .map(|s| !s.is_empty())
        .unwrap_or(false)
}

/// Serialize tests that touch the OS clipboard.
///
/// The X clipboard is one global resource shared by every aterm this suite
/// spawns, and there is no clipboard manager under Xvfb — whichever process
/// last claimed the selection owns it, so two clipboard tests running at once
/// clobber each other. cargo runs a test binary's tests as threads in a single
/// process, so a plain mutex is enough to keep them apart. Hold the guard for
/// the whole test: dropping the owning aterm drops the clipboard contents with
/// it.
pub fn clipboard_guard() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    // A panicking clipboard test poisons the lock; the next one still wants
    // exclusive access, not a failure of its own.
    LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

/// Macro that turns a test into a no-op (with a printed reason) if no display
/// is available. Use at the top of every test that calls AtermTest::spawn.
#[macro_export]
macro_rules! require_display {
    () => {
        if !$crate::common::has_display() {
            eprintln!("DISPLAY not set — skipping {}", module_path!());
            return;
        }
    };
}

fn aterm_binary() -> PathBuf {
    // Built by the test harness (cargo test depends on the bin).
    let exe = env!("CARGO_BIN_EXE_aterm");
    PathBuf::from(exe)
}

/// Directory where screenshots from failed tests are written. Override with
/// `ATERM_TEST_ARTIFACTS=/some/path` if you want a different location (e.g.
/// to bind-mount it out of a Docker container).
fn artifacts_dir() -> PathBuf {
    let p = std::env::var("ATERM_TEST_ARTIFACTS")
        .unwrap_or_else(|_| "target/test-artifacts".to_string());
    let pb = PathBuf::from(p);
    let _ = std::fs::create_dir_all(&pb);
    pb
}

/// A running aterm process exposed via its debug IPC socket.
///
/// Drop kills the child and removes the socket. Each test gets its own
/// socket path so they don't collide. If the test was panicking when this
/// struct was dropped, a screenshot of the window is captured to
/// `target/test-artifacts/<test_name>.png` before the child is killed.
pub struct AtermTest {
    child: Child,
    sock_path: PathBuf,
    stream: UnixStream,
    reader: BufReader<UnixStream>,
    /// Filled in by `spawn()` so Drop can name the artifact after the test
    /// that owned this handle.
    test_name: String,
    /// Path where the child's stderr is being tee'd. Surface this in failure
    /// messages so crash logs are one `cat` away.
    log_path: PathBuf,
    /// Buffer the log thread keeps appending stderr lines into. We can read
    /// from it on demand to embed recent lines in panic messages without
    /// reopening the log file.
    log_buf: Arc<Mutex<String>>,
    /// Handle for the background stderr-pump thread so Drop can join it.
    log_thread: Option<JoinHandle<()>>,
    /// Tempdir backing `$XDG_CONFIG_HOME` for tests that spawn with a config.
    /// Held only so it is removed when the test ends.
    _config_dir: tempfile::TempDir,
}

impl AtermTest {
    /// Spawn aterm and wait for its debug socket to come up. Panics on
    /// timeout or spawn failure.
    #[track_caller]
    pub fn spawn() -> Self {
        Self::spawn_named(
            std::thread::current()
                .name()
                .unwrap_or("aterm_test")
                .to_string(),
        )
    }

    /// Same as `spawn`, but lets the caller pick the test name used in
    /// failure-screenshot filenames.
    pub fn spawn_named(test_name: String) -> Self {
        Self::spawn_inner(test_name, None)
    }

    /// Spawn aterm with `config_toml` as its alacritty config.
    ///
    /// The file is written into a throwaway `$XDG_CONFIG_HOME`, which aterm
    /// checks first, so the test is isolated from whatever config the machine
    /// running it happens to have. Pass `""` to test the built-in defaults
    /// with that same isolation.
    #[track_caller]
    pub fn spawn_with_config(config_toml: &str) -> Self {
        let name = std::thread::current()
            .name()
            .unwrap_or("aterm_test")
            .to_string();
        Self::spawn_inner(name, Some(config_toml))
    }

    fn spawn_inner(test_name: String, config_toml: Option<&str>) -> Self {
        let dir = tempfile::tempdir().expect("mktemp");
        let sock_path = dir.path().join("aterm.sock");
        // Leak the tempdir handle: we want the directory to outlive this fn
        // so the socket path stays valid while the child runs. Drop removes
        // the socket file explicitly.
        let _ = dir.keep();
        // Separate tempdir for a per-test config, kept alive by the handle we
        // hand to the AtermTest below — aterm re-reads nothing after startup,
        // but the directory must still exist while the process boots.
        let config_dir = tempfile::tempdir().expect("mktemp config");

        let log_path = artifacts_dir().join(format!("{test_name}.log"));
        // Truncate any log from a previous run so we don't read stale output
        // if this test crashes during startup.
        let _ = std::fs::write(&log_path, "");

        let mut cmd = Command::new(aterm_binary());
        cmd.env("ATERM_DEBUG_SOCK", &sock_path);
        if let Some(toml) = config_toml {
            let cfg_home = config_dir.path().join("config");
            let alacritty_dir = cfg_home.join("alacritty");
            std::fs::create_dir_all(&alacritty_dir).expect("mkdir config");
            std::fs::write(alacritty_dir.join("alacritty.toml"), toml).expect("write config");
            cmd.env("XDG_CONFIG_HOME", &cfg_home);
        }
        // Verbose by default — these logs are what you read when a test
        // fails. Override with ATERM_LOG to e.g. trim to "warn" if a noisy
        // test floods the file.
        // Info-level is detailed enough to debug a real failure (it shows
        // PTY exits, surface errors, config loading) but quiet enough not to
        // bury the interesting lines under glyphon/cosmic-text trace spam.
        // Override per-run with ATERM_LOG=debug if you need verbose detail.
        cmd.env(
            "RUST_LOG",
            std::env::var("ATERM_LOG")
                .unwrap_or_else(|_| "info,wgpu_core=warn,wgpu_hal=warn".into()),
        );
        cmd.env("RUST_BACKTRACE", "1");
        cmd.stdout(Stdio::null());
        cmd.stderr(Stdio::piped());
        let mut child = cmd.spawn().expect("spawn aterm");

        // Tee the child's stderr into both the on-disk log and an in-memory
        // buffer, so panic messages can quote the last N lines without
        // needing to reopen the file from a panic handler.
        let stderr = child.stderr.take().expect("piped stderr");
        let log_buf = Arc::new(Mutex::new(String::new()));
        let log_path_thread = log_path.clone();
        let log_buf_thread = log_buf.clone();
        let log_thread = std::thread::Builder::new()
            .name(format!("aterm-log-{test_name}"))
            .spawn(move || {
                let mut file = File::create(&log_path_thread).ok();
                let reader = BufReader::new(stderr);
                for line in reader.lines() {
                    let Ok(line) = line else { break };
                    if let Some(f) = file.as_mut() {
                        let _ = writeln!(f, "{line}");
                    }
                    if let Ok(mut buf) = log_buf_thread.lock() {
                        buf.push_str(&line);
                        buf.push('\n');
                        // Keep memory bounded — anything beyond the last
                        // ~64 KiB is unlikely to help debug a recent crash.
                        if buf.len() > 64 * 1024 {
                            let trim = buf.len() - 64 * 1024;
                            buf.drain(..trim);
                        }
                    }
                }
            })
            .expect("spawn log thread");

        // Poll for the socket to appear and accept connections.
        let deadline = Instant::now() + Duration::from_secs(15);
        let stream = loop {
            if let Ok(s) = UnixStream::connect(&sock_path) {
                break s;
            }
            if Instant::now() > deadline {
                let _ = child.kill();
                // Give the stderr pump a moment to flush before we read
                // what it captured.
                std::thread::sleep(Duration::from_millis(100));
                let captured = log_buf.lock().map(|s| s.clone()).unwrap_or_default();
                panic!(
                    "aterm debug socket did not appear at {sock_path:?}\n\
                     full log: {}\n\
                     last stderr:\n{captured}",
                    log_path.display()
                );
            }
            std::thread::sleep(Duration::from_millis(100));
        };
        stream
            .set_read_timeout(Some(Duration::from_secs(15)))
            .unwrap();
        let reader_stream = stream.try_clone().expect("clone stream");
        let reader = BufReader::new(reader_stream);

        let mut t = AtermTest {
            child,
            sock_path,
            stream,
            reader,
            test_name,
            log_path,
            log_buf,
            log_thread: Some(log_thread),
            _config_dir: config_dir,
        };
        // Wait for the shell to print its initial prompt before handing back
        // control. Tests can then issue commands and trust that the PTY is
        // alive.
        t.wait_for_prompt();
        t
    }

    /// Recent stderr from the aterm child. Useful when a test's expected
    /// state never materializes and you want to see what aterm logged.
    pub fn recent_log(&self) -> String {
        self.log_buf.lock().map(|s| s.clone()).unwrap_or_default()
    }

    /// Path where the full stderr log is being written for this test.
    pub fn log_path(&self) -> &Path {
        &self.log_path
    }

    /// Save a screenshot of the X root window — most useful when a test fails
    /// and you want to see what was on screen. Requires ImageMagick's `import`
    /// to be on PATH and a DISPLAY pointing at an X server we can read.
    /// Returns the path written, or None if the capture failed.
    pub fn screenshot(&self, label: &str) -> Option<PathBuf> {
        let dir = artifacts_dir();
        let path = dir.join(format!("{}_{label}.png", self.test_name));
        let status = Command::new("import")
            .args([
                "-window",
                "root",
                "-silent",
                path.to_str().unwrap_or("/tmp/aterm-snap.png"),
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        match status {
            Ok(s) if s.success() => Some(path),
            _ => None,
        }
    }

    /// Send a JSON request and parse the response. Panics on transport
    /// error, including the recent log in the message so a crashed child is
    /// easy to diagnose, and on a request aterm rejected.
    pub fn request(&mut self, req: Value) -> Value {
        match self.try_request(req) {
            Ok(v) => v,
            Err(e) => panic!("{e}"),
        }
    }

    /// Like [`request`](Self::request), but hands back a request aterm
    /// rejected as `Err(message)` instead of panicking. Transport errors
    /// still panic. Used by startup waits that need to tell "the event loop
    /// hasn't started serving yet" apart from a real failure.
    pub fn try_request(&mut self, req: Value) -> Result<Value, String> {
        let line = serde_json::to_string(&req).expect("serialize");
        if let Err(e) = writeln!(self.stream, "{line}") {
            panic!(
                "writing to aterm debug socket failed: {e}\n\
                 log: {}\n\
                 recent stderr:\n{}",
                self.log_path.display(),
                self.recent_log()
            );
        }
        let mut buf = String::new();
        if let Err(e) = self.reader.read_line(&mut buf) {
            panic!(
                "reading from aterm debug socket failed: {e}\n\
                 log: {}\n\
                 recent stderr:\n{}",
                self.log_path.display(),
                self.recent_log()
            );
        }
        if buf.is_empty() {
            // EOF — the child likely died.
            panic!(
                "aterm closed the debug socket (child likely crashed)\n\
                 log: {}\n\
                 recent stderr:\n{}",
                self.log_path.display(),
                self.recent_log()
            );
        }
        let resp: Value = serde_json::from_str(buf.trim()).expect("parse response");
        if !resp.get("ok").and_then(Value::as_bool).unwrap_or(false) {
            return Err(format!(
                "request {req} failed: {}",
                resp.get("error").and_then(Value::as_str).unwrap_or("?")
            ));
        }
        Ok(resp.get("data").cloned().unwrap_or(Value::Null))
    }

    pub fn snapshot_text(&mut self) -> Vec<String> {
        let data = self.request(json!({ "cmd": "snapshot_text" }));
        data["lines"]
            .as_array()
            .expect("lines array")
            .iter()
            .map(|v| v.as_str().unwrap_or("").to_string())
            .collect()
    }

    pub fn tabs(&mut self) -> Vec<TabInfo> {
        let data = self.request(json!({ "cmd": "tabs" }));
        data["tabs"]
            .as_array()
            .expect("tabs array")
            .iter()
            .map(|v| TabInfo {
                index: v["index"].as_u64().unwrap_or(0) as usize,
                title: v["title"].as_str().unwrap_or("").to_string(),
                active: v["active"].as_bool().unwrap_or(false),
            })
            .collect()
    }

    pub fn title(&mut self) -> String {
        let data = self.request(json!({ "cmd": "title" }));
        data["title"].as_str().unwrap_or("").to_string()
    }

    pub fn type_bytes(&mut self, bytes: &[u8]) {
        self.request(json!({
            "cmd": "type_bytes",
            "bytes": bytes,
        }));
    }

    pub fn type_str(&mut self, s: &str) {
        self.type_bytes(s.as_bytes());
    }

    /// Type s followed by carriage return — typical "enter the command" call.
    pub fn type_line(&mut self, s: &str) {
        let mut v = s.as_bytes().to_vec();
        v.push(b'\r');
        self.type_bytes(&v);
    }

    pub fn create_tab(&mut self) {
        self.request(json!({ "cmd": "create_tab" }));
    }

    pub fn close_tab(&mut self) {
        self.request(json!({ "cmd": "close_tab" }));
    }

    pub fn select_tab(&mut self, index: usize) {
        self.request(json!({ "cmd": "select_tab", "index": index }));
    }

    pub fn font_size(&mut self, delta: f32) -> f32 {
        let data = self.request(json!({ "cmd": "font_size", "delta": delta }));
        data["font_size"].as_f64().unwrap_or(0.0) as f32
    }

    pub fn font_size_reset(&mut self) -> f32 {
        let data = self.request(json!({ "cmd": "font_size_reset" }));
        data["font_size"].as_f64().unwrap_or(0.0) as f32
    }

    /// Probe the URL detection logic at (row, col). Returns the matched URI
    /// (OSC 8 or plain text) if any. With `ctrl=false` nothing is reported:
    /// links only surface while the open-url modifier is held.
    pub fn hover_url(&mut self, row: usize, col: usize, ctrl: bool) -> Option<String> {
        let data = self.request(json!({
            "cmd": "hover_url",
            "row": row,
            "col": col,
            "ctrl": ctrl,
        }));
        data.get("uri").and_then(Value::as_str).map(str::to_string)
    }

    pub fn hover_url_raw(&mut self, row: usize, col: usize, ctrl: bool) -> Value {
        self.request(json!({
            "cmd": "hover_url",
            "row": row,
            "col": col,
            "ctrl": ctrl,
        }))
    }

    /// Move the pointer to the center of cell (row, col) through aterm's real
    /// `CursorMoved` handler (mouse reporting, hover refresh and all).
    pub fn pointer_move(&mut self, row: usize, col: usize) {
        self.request(json!({ "cmd": "pointer_move", "row": row, "col": col }));
    }

    /// The pointer left the window (`CursorLeft`).
    pub fn pointer_leave(&mut self) {
        self.request(json!({ "cmd": "pointer_leave" }));
    }

    /// Report a modifier change, as `ModifiersChanged` would. `link` is the
    /// open-url modifier (Cmd on macOS, Ctrl elsewhere).
    pub fn set_modifiers(&mut self, link: bool, shift: bool) {
        self.request(json!({ "cmd": "set_modifiers", "link": link, "shift": shift }));
    }

    /// The URI of the link aterm is currently previewing (the live hover
    /// state, not a fresh lookup), or None.
    pub fn hover_state(&mut self) -> Option<String> {
        let data = self.request(json!({ "cmd": "hover_state" }));
        data.get("uri").and_then(Value::as_str).map(str::to_string)
    }

    /// Select the word at (row, col), as a double-click would, and return the
    /// resulting selection text (None if nothing was selected).
    pub fn select_word(&mut self, row: usize, col: usize) -> Option<String> {
        let data = self.request(json!({
            "cmd": "select_word",
            "row": row,
            "col": col,
        }));
        data.get("text").and_then(Value::as_str).map(str::to_string)
    }

    /// Read the OS clipboard through aterm (the same handle OSC 52 writes
    /// to). None when aterm has no clipboard handle.
    pub fn clipboard(&mut self) -> Option<String> {
        let data = self.request(json!({ "cmd": "clipboard" }));
        data.get("text").and_then(Value::as_str).map(str::to_string)
    }

    /// Seed the OS clipboard with a known value.
    pub fn set_clipboard(&mut self, text: &str) {
        self.request(json!({ "cmd": "set_clipboard", "text": text }));
    }

    /// Poll the clipboard until it equals `want`, or panic with what it
    /// actually held. OSC 52 copies land asynchronously: the PTY read, the
    /// parse and the clipboard write all happen on different threads.
    #[track_caller]
    pub fn wait_for_clipboard(&mut self, want: &str) {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let got = self.clipboard();
            if got.as_deref() == Some(want) {
                return;
            }
            if Instant::now() > deadline {
                panic!("clipboard never became {want:?}; last value was {got:?}");
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// The cursor's `{shape, line, col, visible}` as reported by aterm.
    pub fn cursor(&mut self) -> CursorInfo {
        let data = self.request(json!({ "cmd": "cursor" }));
        CursorInfo {
            shape: data["shape"].as_str().unwrap_or("").to_string(),
            line: data["line"].as_u64().unwrap_or(0) as usize,
            col: data["col"].as_u64().unwrap_or(0) as usize,
            visible: data["visible"].as_bool().unwrap_or(false),
        }
    }

    /// Poll until the cursor's shape is `want`, or panic with what it is.
    /// A shape change arrives through the PTY, so it lands asynchronously.
    #[track_caller]
    pub fn wait_for_cursor_shape(&mut self, want: &str) {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let got = self.cursor();
            if got.shape == want {
                return;
            }
            if Instant::now() > deadline {
                panic!("cursor shape never became {want:?}; last was {got:?}");
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// The background the grid is currently painted with, as `#rrggbb`. This
    /// tracks OSC 11 / OSC 4 overrides, unlike `theme_background`, which
    /// reports what the config resolved to.
    pub fn terminal_background(&mut self) -> String {
        let data = self.request(json!({ "cmd": "theme" }));
        data.get("terminal_background")
            .and_then(Value::as_str)
            .expect("terminal_background")
            .to_string()
    }

    /// Poll until the rendered background is `want` (`#rrggbb`).
    #[track_caller]
    pub fn wait_for_terminal_background(&mut self, want: &str) {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let got = self.terminal_background();
            if got == want {
                return;
            }
            if Instant::now() > deadline {
                panic!("terminal background never became {want}; last was {got}");
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Return the active theme's background color as `#rrggbb`.
    pub fn theme_background(&mut self) -> String {
        let data = self.request(json!({ "cmd": "theme" }));
        data.get("background")
            .and_then(Value::as_str)
            .expect("theme background")
            .to_string()
    }

    /// Whether aterm is configured to follow the OS light/dark appearance.
    pub fn follows_system_theme(&mut self) -> bool {
        let data = self.request(json!({ "cmd": "theme" }));
        data.get("follow_system_theme")
            .and_then(Value::as_bool)
            .expect("follow_system_theme")
    }

    /// Force the active palette to light or dark, as a system appearance
    /// change would. Returns the resulting background color as `#rrggbb`.
    pub fn set_theme(&mut self, light: bool) -> String {
        let data = self.request(json!({ "cmd": "set_theme", "light": light }));
        data.get("background")
            .and_then(Value::as_str)
            .expect("set_theme background")
            .to_string()
    }

    /// Block until the visible grid contains `needle`. Useful for waiting on
    /// shell output without sleeping a fixed duration. Polls every 50ms.
    /// Where each glyph of viewport row `row` was drawn in the last frame, in
    /// cell units. Pixel-level truth the text snapshot can't provide: a glyph
    /// whose font advance isn't one cell shows up here as later glyphs whose
    /// `x` no longer equals their `col`.
    pub fn row_layout(&mut self, row: usize) -> Vec<GlyphPos> {
        let data = self.request(json!({ "cmd": "row_layout", "row": row }));
        data["glyphs"]
            .as_array()
            .expect("glyphs array")
            .iter()
            .map(|v| GlyphPos {
                col: v["col"].as_u64().expect("col") as usize,
                x: v["x"].as_f64().expect("x") as f32,
                w: v["w"].as_f64().expect("w") as f32,
                overlay: v["overlay"].as_bool().expect("overlay"),
            })
            .collect()
    }

    pub fn wait_for_text(&mut self, needle: &str) {
        self.wait_for_text_within(needle, Duration::from_secs(5));
    }

    pub fn wait_for_text_within(&mut self, needle: &str, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        loop {
            let lines = self.snapshot_text();
            if lines.iter().any(|l| l.contains(needle)) {
                return;
            }
            if Instant::now() > deadline {
                panic!(
                    "wait_for_text({needle:?}) timed out after {:?}; last grid was:\n{}",
                    timeout,
                    lines.join("\n")
                );
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Wait until the shell's first prompt has appeared. The first prompt is
    /// the one printed before the user has typed anything; we detect it by
    /// looking for a line ending in '$' or '#' (the standard sh/bash markers).
    ///
    /// The budget covers aterm's whole cold start, not just the shell: the
    /// debug socket comes up before the renderer, and the first frame on a
    /// software-Vulkan CI runner (llvmpipe shader JIT, a full system font
    /// scan) can take several seconds — more when cargo's default test
    /// parallelism launches one aterm per core at once, all cold. A healthy
    /// prompt still arrives well inside this; the budget only decides how
    /// long a genuinely dead shell takes to be reported.
    pub fn wait_for_prompt(&mut self) {
        let deadline = Instant::now() + Duration::from_secs(45);
        loop {
            let lines = match self.try_request(json!({ "cmd": "snapshot_text" })) {
                Ok(data) => data["lines"]
                    .as_array()
                    .expect("lines array")
                    .iter()
                    .map(|v| v.as_str().unwrap_or("").to_string())
                    .collect::<Vec<String>>(),
                // The socket thread gave up waiting for the main loop, which
                // is still inside renderer setup. Not a failure yet — keep
                // waiting until our own deadline.
                Err(e) if e.contains("timed out waiting for event loop") => {
                    if Instant::now() > deadline {
                        panic!("wait_for_prompt: aterm event loop never became responsive: {e}");
                    }
                    continue;
                }
                Err(e) => panic!("{e}"),
            };
            if lines.iter().any(|l| {
                let t = l.trim_end();
                t.ends_with('$') || t.ends_with('#') || t.ends_with("$ ") || t.ends_with("# ")
            }) {
                return;
            }
            if Instant::now() > deadline {
                panic!(
                    "wait_for_prompt timed out; visible grid:\n{}",
                    lines.join("\n")
                );
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

impl Drop for AtermTest {
    fn drop(&mut self) {
        // If the test is unwinding from a panic, capture a screenshot and
        // surface the log path before tearing things down. The assertion
        // failure has already printed by this point, but eprintln! gets
        // captured by cargo's test runner and shown together with the
        // failure body, so it's easy to follow the links from CI output.
        if std::thread::panicking() {
            if let Some(p) = self.screenshot("failure") {
                eprintln!("aterm failure screenshot: {}", p.display());
            } else {
                eprintln!(
                    "aterm failure: screenshot capture failed (no `import` on PATH \
                     or DISPLAY unset?)"
                );
            }
            eprintln!("aterm log: {}", self.log_path.display());
            // Inline tail of the log so a quick scroll-back sees the crash
            // without leaving the test output.
            let tail = self.recent_log();
            if !tail.is_empty() {
                let tail_lines: Vec<&str> = tail.lines().rev().take(20).collect();
                eprintln!("--- last 20 lines of aterm stderr ---");
                for l in tail_lines.into_iter().rev() {
                    eprintln!("{l}");
                }
                eprintln!("--- end log tail ---");
            }
        }
        // SIGKILL keeps teardown fast; aterm doesn't write any state that
        // needs a graceful shutdown. Closing stderr unblocks the log thread.
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(h) = self.log_thread.take() {
            let _ = h.join();
        }
        let _ = std::fs::remove_file(&self.sock_path);
        // Best-effort: remove the parent tempdir we kept earlier.
        if let Some(parent) = Path::new(&self.sock_path).parent() {
            let _ = std::fs::remove_dir_all(parent);
        }
    }
}

#[derive(Debug, Clone)]
pub struct CursorInfo {
    /// `block`, `hollow_block`, `beam` or `underline`.
    pub shape: String,
    pub line: usize,
    pub col: usize,
    pub visible: bool,
}

#[derive(Debug, Clone)]
pub struct TabInfo {
    pub index: usize,
    pub title: String,
    pub active: bool,
}

/// One glyph's placement from the `row_layout` debug command. Positions are
/// in cell units relative to the grid's left edge.
#[derive(Debug, Clone, PartialEq)]
pub struct GlyphPos {
    pub col: usize,
    pub x: f32,
    pub w: f32,
    pub overlay: bool,
}
