//! Integration tests that drive a real aterm process via the debug IPC.
//!
//! These tests require an X display (typically Xvfb). If $DISPLAY is unset,
//! each test logs and returns early instead of panicking, so `cargo test`
//! still passes on machines without an X server.

mod common;

use common::AtermTest;

#[test]
fn boots_and_shows_prompt() {
    require_display!();
    let mut t = AtermTest::spawn();
    // wait_for_prompt is already called by spawn(); double-check the snapshot
    // exposes a non-empty grid that contains a prompt-looking line.
    let lines = t.snapshot_text();
    assert!(
        lines
            .iter()
            .any(|l| l.trim_end().ends_with('$') || l.trim_end().ends_with('#')),
        "no shell prompt in initial grid:\n{}",
        lines.join("\n")
    );
}

#[test]
fn type_bytes_lands_in_pty() {
    require_display!();
    let mut t = AtermTest::spawn();
    t.type_line("echo hello-from-ipc");
    t.wait_for_text("hello-from-ipc");
    let lines = t.snapshot_text();
    // The string appears twice: once as the typed command echoed by the
    // shell, once as the echo's stdout. We just need at least one match.
    assert!(
        lines.iter().any(|l| l.contains("hello-from-ipc")),
        "expected 'hello-from-ipc' in:\n{}",
        lines.join("\n")
    );
}

#[test]
fn create_close_and_select_tabs() {
    require_display!();
    let mut t = AtermTest::spawn();

    assert_eq!(t.tabs().len(), 1, "should start with one tab");
    assert!(t.tabs()[0].active);

    t.create_tab();
    let tabs = t.tabs();
    assert_eq!(tabs.len(), 2);
    assert!(tabs[1].active, "new tab should be active");

    t.create_tab();
    assert_eq!(t.tabs().len(), 3);

    // Switch back to tab 0 and verify activation flips.
    t.select_tab(0);
    let tabs = t.tabs();
    assert_eq!(tabs.len(), 3);
    assert!(tabs[0].active);
    assert!(!tabs[1].active);
    assert!(!tabs[2].active);

    // Close the active tab.
    t.close_tab();
    assert_eq!(t.tabs().len(), 2);
}

#[test]
fn new_tab_opens_to_right_of_active() {
    require_display!();
    let mut t = AtermTest::spawn();

    // Build up three tabs: [0, 1, 2], active on 2.
    t.create_tab();
    t.create_tab();
    assert_eq!(t.tabs().len(), 3);

    // Activate the leftmost tab, then open a new one. It should be inserted
    // immediately to the right of tab 0 (index 1), not appended at the end.
    t.select_tab(0);
    t.create_tab();

    let tabs = t.tabs();
    assert_eq!(tabs.len(), 4);
    let active = tabs
        .iter()
        .find(|tb| tb.active)
        .expect("a tab should be active");
    assert_eq!(
        active.index, 1,
        "new tab should open to the right of the active tab, got index {}",
        active.index
    );
}

#[test]
fn follows_system_theme_without_config() {
    require_display!();
    let mut t = AtermTest::spawn();

    // With no config file, aterm should still follow the OS appearance out of
    // the box — otherwise `WindowEvent::ThemeChanged` is ignored and live
    // light/dark switching silently never fires.
    assert!(
        t.follows_system_theme(),
        "default (no config file) should follow the system theme"
    );
}

#[test]
fn theme_switches_between_light_and_dark() {
    require_display!();
    let mut t = AtermTest::spawn();

    // Force the dark scheme, then light, and confirm the active background
    // tracks the swap. The built-in defaults are the alacritty dark scheme
    // (#181818) and the base16 light scheme (#f8f8f8).
    let dark = t.set_theme(false);
    assert_eq!(
        dark, "#181818",
        "dark background should be the alacritty default"
    );

    let light = t.set_theme(true);
    assert_eq!(
        light, "#f8f8f8",
        "light background should be the base16 light default"
    );
    assert_eq!(
        t.theme_background(),
        "#f8f8f8",
        "query should reflect the live swap"
    );

    // And back to dark.
    let dark_again = t.set_theme(false);
    assert_eq!(dark_again, "#181818");
}

#[test]
fn font_size_clamped_and_resettable() {
    require_display!();
    let mut t = AtermTest::spawn();

    let initial = t.font_size(0.0);
    assert!(initial > 0.0);

    let larger = t.font_size(3.0);
    assert!(larger > initial, "increasing delta should grow font");

    let huge = t.font_size(200.0);
    assert!(huge <= 72.0, "font size must clamp to 72.0, got {huge}");

    let reset = t.font_size_reset();
    assert!(
        (reset - initial).abs() < 0.001,
        "reset should restore initial"
    );
}

#[test]
fn url_regex_matches_printed_url() {
    require_display!();
    let mut t = AtermTest::spawn();

    t.type_line("echo \"see https://example.com/foo for docs\"");
    t.wait_for_text("https://example.com/foo");

    // Find the row + column where the URL starts in the rendered grid.
    let lines = t.snapshot_text();
    let (row, col) = lines
        .iter()
        .enumerate()
        .find_map(|(r, l)| l.find("https://").map(|c| (r, c)))
        .expect("URL not found in snapshot");

    // Without ctrl, only OSC 8 hyperlinks are reported — plain text URLs
    // should NOT match (the regex is gated on the modifier).
    assert_eq!(t.hover_url(row, col, false), None);

    // With ctrl, the URL regex sweep runs and should hit the printed URI.
    let uri = t.hover_url(row, col, true);
    assert_eq!(uri.as_deref(), Some("https://example.com/foo"));
}

#[test]
fn url_regex_highlights_wrapped_rows() {
    require_display!();
    let mut t = AtermTest::spawn();

    // A URL long enough to wrap onto a second row when printed at column 0.
    let url = "https://example.com/a/very/long/path/that/keeps/going/and/going/and/going/until/it/definitely/wraps/across/two/rows/foobarbaz";
    t.type_line(&format!("printf '%s\\n' {url}"));
    t.wait_for_text("until/it/definitely");

    // The printed URL (not the echoed command) is the last `https://` row.
    let lines = t.snapshot_text();
    let (row, col) = lines
        .iter()
        .enumerate()
        .rev()
        .find_map(|(r, l)| l.find("https://").map(|c| (r, c)))
        .expect("printed URL not found");

    // The regex sweep (ctrl held) must report the full URI and underline every
    // row it wraps onto, not just the first.
    let data = t.hover_url_raw(row, col, true);
    assert_eq!(data["uri"].as_str(), Some(url));
    let span_rows = span_lines(&data);
    assert!(
        span_rows.len() >= 2 && span_rows.contains(&row) && span_rows.contains(&(row + 1)),
        "wrapped URL should span the first row and its continuation; got {span_rows:?}"
    );

    // The continuation row is clickable too: hovering it resolves the same URI.
    assert_eq!(t.hover_url(row + 1, 0, true).as_deref(), Some(url));
}

#[test]
fn osc8_link_highlights_wrapped_rows() {
    require_display!();
    let mut t = AtermTest::spawn();

    // An OSC 8 hyperlink whose display text is long enough to wrap.
    let uri = "https://osc8.example.com/target";
    let text = "CLICKHERE-this-is-a-very-long-hyperlink-display-text-that-will-definitely-wrap-across-two-rows-in-the-terminal-windowEND";
    t.type_line(&format!(
        "printf '\\033]8;;{uri}\\033\\\\%s\\033]8;;\\033\\\\\\n' {text}"
    ));
    t.wait_for_text("wrap-across");

    // The hyperlink OUTPUT is the last row carrying the display text's head.
    let lines = t.snapshot_text();
    let (row, col) = lines
        .iter()
        .enumerate()
        .rev()
        .find_map(|(r, l)| l.find("CLICKHERE").map(|c| (r, c)))
        .expect("hyperlink output not found");

    // Like plain URLs, OSC 8 links only surface with the modifier held.
    assert_eq!(t.hover_url(row, col, false), None);

    // Hovering the first row must underline both the row and its wrapped
    // continuation.
    let data = t.hover_url_raw(row, col, true);
    assert_eq!(data["uri"].as_str(), Some(uri));
    let span_rows = span_lines(&data);
    assert!(
        span_rows.len() >= 2 && span_rows.contains(&row) && span_rows.contains(&(row + 1)),
        "wrapped OSC 8 link should span both rows; got {span_rows:?}"
    );

    // Hovering the continuation row resolves the same link and also spans both
    // rows (the walk is symmetric).
    let data2 = t.hover_url_raw(row + 1, 0, true);
    assert_eq!(data2["uri"].as_str(), Some(uri));
    assert_eq!(span_lines(&data2), span_rows);
}

/// Sorted viewport rows touched by a `hover_url` response's spans.
fn span_lines(data: &serde_json::Value) -> Vec<usize> {
    let mut rows: Vec<usize> = data["spans"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|s| s["line"].as_u64().map(|n| n as usize))
                .collect()
        })
        .unwrap_or_default();
    rows.sort_unstable();
    rows.dedup();
    rows
}

/// Print an OSC 8 link and a plain URL on separate output rows and return
/// `((osc8_row, osc8_col), (plain_row, plain_col))`.
fn print_two_links(t: &mut AtermTest) -> ((usize, usize), (usize, usize)) {
    t.type_line(
        "printf '\\033]8;;https://osc8.example.com/x\\033\\\\OSC8LINK\\033]8;;\\033\\\\\\nPLAIN https://plain.example.com/y\\n'",
    );
    t.wait_for_text("PLAIN https://plain");
    let lines = t.snapshot_text();
    let find = |needle: &str| {
        lines
            .iter()
            .enumerate()
            .rev()
            .find_map(|(r, l)| l.find(needle).map(|c| (r, c)))
            .unwrap_or_else(|| panic!("{needle} not in grid: {lines:#?}"))
    };
    let osc8 = find("OSC8LINK");
    let (pr, pc) = find("https://plain");
    (osc8, (pr, pc))
}

#[test]
fn link_preview_follows_modifier_press_and_release() {
    require_display!();
    let mut t = AtermTest::spawn();
    let ((or, oc), (pr, pc)) = print_two_links(&mut t);

    // Resting on either link without the modifier shows nothing — not even
    // the OSC 8 one, so releasing the key always hides the preview.
    t.pointer_move(or, oc);
    assert_eq!(t.hover_state(), None);
    t.pointer_move(pr, pc);
    assert_eq!(t.hover_state(), None);

    // Pressing the modifier over a stationary pointer shows it immediately.
    t.set_modifiers(true, false);
    assert_eq!(
        t.hover_state().as_deref(),
        Some("https://plain.example.com/y")
    );

    // Moving with it held follows the pointer, OSC 8 included.
    t.pointer_move(or, oc);
    assert_eq!(
        t.hover_state().as_deref(),
        Some("https://osc8.example.com/x")
    );

    // Releasing hides it, OSC 8 included.
    t.set_modifiers(false, false);
    assert_eq!(t.hover_state(), None);
}

#[test]
fn link_preview_survives_pointer_leaving_with_modifier_held() {
    require_display!();
    let mut t = AtermTest::spawn();
    let (_, (pr, pc)) = print_two_links(&mut t);

    t.set_modifiers(true, false);
    t.pointer_move(pr, pc);
    assert_eq!(
        t.hover_state().as_deref(),
        Some("https://plain.example.com/y")
    );

    // Leaving the window drops the preview, but the key is still down: when
    // the pointer comes back the link must show again without a re-press
    // (winit sends no new ModifiersChanged because nothing changed).
    t.pointer_leave();
    assert_eq!(t.hover_state(), None);
    t.pointer_move(pr, pc);
    assert_eq!(
        t.hover_state().as_deref(),
        Some("https://plain.example.com/y")
    );
}

#[test]
fn link_preview_tracks_pointer_under_any_motion_mouse_reporting() {
    require_display!();
    let mut t = AtermTest::spawn();
    let ((or, oc), (pr, pc)) = print_two_links(&mut t);

    // Turn on any-motion SGR mouse reporting the way a full-screen TUI does
    // (Claude Code's fullscreen renderer, vim mouse=a). Every pointer move is
    // then forwarded to the program, and must still drive the link hover.
    t.type_line("printf '\\033[?1003h\\033[?1006h'; cat > /dev/null");
    t.wait_for_text("cat > /dev/null");
    std::thread::sleep(std::time::Duration::from_millis(200));

    t.set_modifiers(true, false);
    t.pointer_move(pr, pc);
    assert_eq!(
        t.hover_state().as_deref(),
        Some("https://plain.example.com/y")
    );
    t.pointer_move(or, oc);
    assert_eq!(
        t.hover_state().as_deref(),
        Some("https://osc8.example.com/x")
    );
    t.pointer_move(or + 1, 0);
    // Row below the OSC 8 link holds the plain URL line's "PLAIN" text.
    assert_eq!(t.hover_state(), None);
}

#[test]
fn shell_env_advertises_aterm_and_hyperlinks() {
    require_display!();
    let mut t = AtermTest::spawn();
    t.type_line("echo \"tp=$TERM_PROGRAM fh=$FORCE_HYPERLINK\"");
    t.wait_for_text("tp=aterm fh=1");
}

#[test]
fn double_click_selects_word() {
    require_display!();
    let mut t = AtermTest::spawn();

    t.type_line("echo lemon:melon kiwi");
    t.wait_for_text("lemon:melon kiwi");

    // Target the echo *output* line, not the echoed command: it sits at
    // column 0 with no prompt prefix, so it never wraps and the column math
    // is independent of the CI shell's prompt length.
    let lines = t.snapshot_text();
    let (row, line) = lines
        .iter()
        .enumerate()
        .find_map(|(r, l)| (l.trim_end() == "lemon:melon kiwi").then(|| (r, l.clone())))
        .expect("echo output line not found in snapshot");

    // Space bounds the word: clicking "kiwi" selects just "kiwi".
    let kiwi_col = line.find("kiwi").expect("kiwi column");
    assert_eq!(t.select_word(row, kiwi_col).as_deref(), Some("kiwi"));

    // ':' is a semantic escape char (alacritty default), so it bounds the
    // word too: clicking "lemon" selects "lemon", not "lemon:melon".
    let lemon_col = line.find("lemon").expect("lemon column");
    assert_eq!(t.select_word(row, lemon_col).as_deref(), Some("lemon"));
}

#[test]
fn url_regex_trims_trailing_punctuation() {
    require_display!();
    let mut t = AtermTest::spawn();

    // URL wrapped in parentheses and followed by a period, as it would appear
    // in prose. The regex greedily includes the trailing `).`, which must be
    // trimmed so the click target is the bare URL.
    t.type_line("echo \"(see https://example.com/foo).\"");
    t.wait_for_text("https://example.com/foo");

    let lines = t.snapshot_text();
    let (row, col) = lines
        .iter()
        .enumerate()
        .find_map(|(r, l)| l.find("https://").map(|c| (r, c)))
        .expect("URL not found in snapshot");

    let uri = t.hover_url(row, col, true);
    assert_eq!(uri.as_deref(), Some("https://example.com/foo"));
}

#[test]
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn new_tab_inherits_cwd_from_active() {
    require_display!();
    use std::time::Duration;
    let mut t = AtermTest::spawn();

    // Pick a directory the active tab definitely isn't already in. We use
    // /tmp + a unique suffix so two parallel test runs don't race.
    let dir = format!("/tmp/aterm-cwd-{}-{}", std::process::id(), rand_suffix());
    std::fs::create_dir_all(&dir).expect("mkdir target");

    // cd in the active tab and confirm the shell has applied the change.
    // Echoing a sentinel after `cd` lets us wait without racing on the
    // prompt repaint, which on slow CI can lag the actual chdir.
    t.type_line(&format!("cd {dir}"));
    t.type_line("echo CWD_READY_TAG");
    t.wait_for_text("CWD_READY_TAG");

    // Spawn a new tab — it should be parented at `dir`.
    t.create_tab();
    t.type_line("pwd");
    // Allow extra time on the very first PTY spawn in a CI container.
    t.wait_for_text_within(&dir, Duration::from_secs(8));

    let lines = t.snapshot_text();
    assert!(
        lines.iter().any(|l| l.contains(&dir)),
        "new tab did not inherit cwd {dir:?}; grid was:\n{}",
        lines.join("\n")
    );

    let _ = std::fs::remove_dir(&dir);
}

#[test]
#[cfg(target_os = "linux")]
fn tab_title_shows_cwd_of_foreground_process() {
    require_display!();
    use std::time::{Duration, Instant};
    let mut t = AtermTest::spawn();

    let dir = format!("/tmp/aterm-fgcwd-{}-{}", std::process::id(), rand_suffix());
    std::fs::create_dir_all(&dir).expect("mkdir target");

    // cd into the target dir, then launch a foreground process that just
    // blocks (cat with no args reads stdin forever). Its cwd is `dir`, so
    // the tab label should become "cat (<dir>)" while it runs.
    t.type_line(&format!("cd {dir}"));
    t.type_line("echo FG_READY_TAG");
    t.wait_for_text("FG_READY_TAG");
    t.type_line("cat");

    // We match on the parenthesised cwd specifically because the shell's
    // own OSC-set title may also include the cwd path (bash sets
    // "user@host: <cwd>"); we only want to assert on what *we* add for the
    // foreground process.
    let suffix = format!("({dir})");

    // tabs() recomputes the label live (reads /proc), so poll it directly.
    let deadline = Instant::now() + Duration::from_secs(8);
    let mut last = String::new();
    let mut seen = false;
    while Instant::now() < deadline {
        last = t.tabs()[0].title.clone();
        if last.contains(&suffix) {
            seen = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(
        seen,
        "tab title did not show foreground cwd suffix {suffix:?}; last title was {last:?}"
    );

    // Quit the foreground process; the label should drop the cwd suffix
    // once the shell is back in the foreground.
    t.type_bytes(&[0x04]); // Ctrl-D closes cat's stdin
    t.type_line("echo FG_DONE_TAG");
    t.wait_for_text("FG_DONE_TAG");

    let deadline = Instant::now() + Duration::from_secs(8);
    let mut cleared = false;
    while Instant::now() < deadline {
        if !t.tabs()[0].title.contains(&suffix) {
            cleared = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(
        cleared,
        "tab title kept cwd suffix after foreground process exited"
    );

    let _ = std::fs::remove_dir(&dir);
}

#[test]
#[cfg(target_os = "linux")]
fn foreground_cwd_overrides_program_osc_title() {
    // A program setting its own OSC title must NOT suppress the synthesised
    // "name (cwd)". We can't attribute a title to the program that set it: a
    // shell's preexec title (zsh sets one per command) is written just before
    // it hands the tty to the job, so it races the handoff and looks identical
    // to a title the job set itself. So every non-ssh foreground program shows
    // name (cwd) regardless of any title it (or the shell) emitted. This is the
    // regression test for the bug where the cwd suffix vanished for all
    // commands under a title-setting shell.
    require_display!();
    use std::time::Duration;
    let mut t = AtermTest::spawn();

    let dir = format!("/tmp/aterm-osc-{}-{}", std::process::id(), rand_suffix());
    std::fs::create_dir_all(&dir).expect("mkdir target");

    t.type_line(&format!("cd {dir}"));
    t.type_line("echo OSC_READY_TAG");
    t.wait_for_text("OSC_READY_TAG");

    // Launch a foreground subprocess that sets an OSC 0 title and then blocks.
    // Despite the title, tab_label should show "sh (<dir>)".
    t.type_line("sh -c 'printf \"\\033]0;OSC_TITLE_TAG\\007\"; sleep 60'");

    let suffix = format!("({dir})");
    let seen = wait_until(Duration::from_secs(8), || {
        t.tabs()[0].title.contains(&suffix)
    });
    let last = t.tabs()[0].title.clone();
    assert!(
        seen,
        "foreground cwd suffix {suffix:?} should override the program's OSC \
         title; last title was {last:?}"
    );
    assert!(
        last != "OSC_TITLE_TAG",
        "the program's OSC title should not win for a non-ssh program: {last:?}"
    );

    let _ = std::fs::remove_dir(&dir);
}

#[test]
#[cfg(target_os = "linux")]
fn ssh_keeps_its_own_title() {
    // ssh is the one exception: its local cwd is meaningless, so we honour the
    // title forwarded from the remote shell verbatim instead of annotating it
    // with the local cwd. We stand in for the ssh binary with a copy of /bin/sh
    // named "ssh" so process_name() reports "ssh".
    require_display!();
    use std::time::Duration;
    let mut t = AtermTest::spawn();

    let dir = format!("/tmp/aterm-ssh-{}-{}", std::process::id(), rand_suffix());
    std::fs::create_dir_all(&dir).expect("mkdir target");
    let fake_ssh = format!("{dir}/ssh");
    std::fs::copy("/bin/sh", &fake_ssh).expect("copy sh -> ssh");
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&fake_ssh, std::fs::Permissions::from_mode(0o755))
            .expect("chmod ssh");
    }

    t.type_line(&format!("cd {dir}"));
    t.type_line("echo SSH_READY_TAG");
    t.wait_for_text("SSH_READY_TAG");

    // Run our "ssh" so it sets a title (as a remote shell would, forwarded
    // through ssh) and then blocks while in the foreground.
    t.type_line("./ssh -c 'printf \"\\033]0;user@remote:~/proj\\007\"; sleep 60'");

    let seen = wait_until(Duration::from_secs(8), || {
        t.tabs()[0].title == "user@remote:~/proj"
    });
    let last = t.tabs()[0].title.clone();
    assert!(
        seen,
        "ssh's forwarded title should be shown verbatim, got {last:?}"
    );
    // The local cwd must not be appended for ssh.
    assert!(
        !last.contains(&dir) && !last.contains('('),
        "ssh title should not be annotated with the local cwd: {last:?}"
    );

    let _ = std::fs::remove_file(&fake_ssh);
    let _ = std::fs::remove_dir(&dir);
}

/// Poll `cond` every 100ms until it returns true or `timeout` elapses.
/// Returns whether the condition was observed true.
#[cfg(target_os = "linux")]
fn wait_until(timeout: std::time::Duration, mut cond: impl FnMut() -> bool) -> bool {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        if cond() {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn rand_suffix() -> String {
    // Tiny non-crypto entropy source: the low bits of the monotonic clock
    // are plenty to avoid collisions inside one test run.
    use std::time::{SystemTime, UNIX_EPOCH};
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    format!("{nanos:08x}")
}

#[test]
fn snapshot_reflects_typed_command_before_enter() {
    require_display!();
    let mut t = AtermTest::spawn();

    // Type without sending CR. The shell should echo each char as we type so
    // it appears in the grid before the command runs.
    t.type_str("ls -la");
    // Give the PTY a moment to echo back.
    t.wait_for_text("ls -la");

    let lines = t.snapshot_text();
    assert!(
        lines.iter().any(|l| l.contains("ls -la")),
        "typed command not visible before Enter:\n{}",
        lines.join("\n")
    );
}

/// Regression test for the opencode busy indicator. Its TUI animates an
/// 8-cell "Knight Rider" sweep of `■` (U+25A0) over `⬝` (U+2B1D) at the
/// bottom left of the prompt, and the agent/model labels follow on the same
/// row. Neither glyph is guaranteed to advance exactly one cell (`⬝` is
/// missing from most monospace fonts, so it comes from a fallback), and with
/// the row flowed as one text run every later cell drifted by the accumulated
/// difference — a different amount per frame, so the whole status line
/// wobbled sideways while the sweep ran. The fix draws the squares
/// procedurally and pins any other misfit symbol to its column as an
/// overlay. Here we print three frames of the sweep, plus a frame of
/// opencode's alternative "diamonds" style (`⬥◆⬩⬪` over `·`, whose U+2B2x
/// glyphs take the overlay path rather than the procedural one), each
/// followed by a marker, and check that every flowed glyph in each row still
/// sits at its own column.
#[test]
fn symbol_glyphs_keep_later_cells_on_grid() {
    require_display!();
    let mut t = AtermTest::spawn();
    t.type_line(
        "printf '%s\\n' '\u{25A0}\u{2B1D}\u{2B1D}\u{2B1D}\u{2B1D}\u{2B1D}\u{2B1D}\u{2B1D}|grid-marker' \
         '\u{2B1D}\u{2B1D}\u{2B1D}\u{25A0}\u{25A0}\u{25A0}\u{2B1D}\u{2B1D}|grid-marker' \
         '\u{2B1D}\u{2B1D}\u{2B1D}\u{2B1D}\u{2B1D}\u{2B1D}\u{2B1D}\u{25A0}|grid-marker' \
         '\u{2B25}\u{25C6}\u{2B29}\u{2B2A}\u{B7}\u{B7}\u{B7}\u{B7}|grid-marker'",
    );
    t.wait_for_text("\u{B7}|grid-marker");
    let lines = t.snapshot_text();
    let mut checked = 0;
    for (row, line) in lines.iter().enumerate() {
        // Output rows only: the echoed command ends in a quote.
        if !line.ends_with("|grid-marker") {
            continue;
        }
        let marker_col = line.chars().position(|c| c == '|').expect("marker");
        assert_eq!(
            marker_col, 8,
            "spinner should occupy exactly 8 columns: {line:?}"
        );
        let layout = t.row_layout(row);
        let marker = layout
            .iter()
            .find(|g| g.col == marker_col && !g.overlay)
            .unwrap_or_else(|| panic!("no flowed glyph at marker col {marker_col}: {layout:?}"));
        assert!(
            (marker.x - marker_col as f32).abs() < 0.05,
            "row {row} {line:?}: marker at col {marker_col} drawn at x={} cells\n{layout:#?}",
            marker.x
        );
        for g in layout.iter().filter(|g| !g.overlay) {
            assert!(
                (g.x - g.col as f32).abs() < 0.05,
                "row {row} {line:?}: glyph at col {} drawn at x={} cells\n{layout:#?}",
                g.col,
                g.x
            );
        }
        checked += 1;
    }
    assert_eq!(
        checked,
        4,
        "expected four spinner rows; grid was:\n{}",
        lines.join("\n")
    );
}

/// Programs that probe the terminal at startup (neovim sends DA1, OSC 11 and a
/// DSR 6 cursor-position query, then waits for the DSR reply as a sentinel)
/// need the replies alacritty_terminal formats for us to actually reach the
/// PTY. Regression test for "did not detect DSR response from terminal".
#[test]
#[cfg(unix)]
fn answers_dsr_and_background_color_queries() {
    require_display!();
    let mut t = AtermTest::spawn();

    // A script file sidesteps nested quoting through the IPC + shell. `read
    // -d` needs bash, so invoke it explicitly rather than relying on $SHELL.
    let dir = tempfile::tempdir().expect("mktemp");
    let script = dir.path().join("probe.sh");
    std::fs::write(
        &script,
        concat!(
            "printf '\\033[6n'\n",
            "IFS= read -r -s -d R reply\n",
            "printf 'dsr=<%s>\\n' \"${reply#*[}\"\n",
            // BEL terminator so the reply is BEL-terminated too and `read`
            // can stop on it without leaving a stray ESC in the output.
            "printf '\\033]11;?\\a'\n",
            "IFS= read -r -s -d $'\\a' reply\n",
            "printf 'bg=<%s>\\n' \"${reply#*;}\"\n",
        ),
    )
    .expect("write probe script");

    t.type_line(&format!("bash {}", script.display()));
    t.wait_for_text("bg=<");
    let lines = t.snapshot_text();

    let dsr = lines
        .iter()
        .find_map(|l| l.split_once("dsr=<").map(|(_, rest)| rest))
        .unwrap_or_else(|| panic!("no dsr line in:\n{}", lines.join("\n")));
    let dsr = dsr.split('>').next().unwrap_or("");
    let (row, col) = dsr
        .split_once(';')
        .unwrap_or_else(|| panic!("malformed DSR reply {dsr:?} in:\n{}", lines.join("\n")));
    assert!(
        row.parse::<u16>().map(|r| r >= 1).unwrap_or(false)
            && col.parse::<u16>().map(|c| c >= 1).unwrap_or(false),
        "DSR reply should be 1-based row;col, got {dsr:?} in:\n{}",
        lines.join("\n")
    );

    let bg = lines
        .iter()
        .find_map(|l| l.split_once("bg=<").map(|(_, rest)| rest))
        .unwrap_or_else(|| panic!("no bg line in:\n{}", lines.join("\n")));
    let bg = bg.split('>').next().unwrap_or("");
    // xterm-style `rgb:rrrr/gggg/bbbb` with 16-bit-per-channel hex.
    let parts: Vec<&str> = bg
        .strip_prefix("rgb:")
        .unwrap_or_else(|| panic!("OSC 11 reply should start with rgb:, got {bg:?}"))
        .split('/')
        .collect();
    assert!(
        parts.len() == 3
            && parts
                .iter()
                .all(|p| p.len() == 4 && u16::from_str_radix(p, 16).is_ok()),
        "malformed OSC 11 reply {bg:?} in:\n{}",
        lines.join("\n")
    );
}

/// Color-scheme reporting (contour's extension, used by neovim 0.11+ to keep
/// `'background'` in sync with the OS): `CSI ? 996 n` asks dark-or-light,
/// DECRQM `?2031` says whether update notifications are on, and with mode
/// 2031 set a palette swap is announced unprompted as `CSI ? 997 ; 1|2 n`.
#[test]
#[cfg(unix)]
fn reports_color_scheme_and_mode_2031_updates() {
    require_display!();
    let mut t = AtermTest::spawn();
    t.set_theme(false);

    // `read -d` stops on each reply's final byte (`n` for the scheme report,
    // `y` for DECRPM); `${r#*[}` drops the leading ESC [ so the rest prints.
    let _dir = run_bash_script(
        &mut t,
        concat!(
            "printf '\\033[?996n'; IFS= read -r -s -t 3 -d n r\n",
            "printf 'scheme=<%s>\\n' \"${r#*[}\"\n",
            "printf '\\033[?2031$p'; IFS= read -r -s -t 3 -d y r\n",
            "printf 'before=<%s>\\n' \"${r#*[}\"\n",
            "printf '\\033[?2031h\\033[?2031$p'; IFS= read -r -s -t 3 -d y r\n",
            "printf 'after=<%s>\\n' \"${r#*[}\"\n",
            "printf 'waiting\\n'\n",
            "IFS= read -r -s -t 10 -d n r\n",
            "printf 'notify=<%s>\\n' \"${r#*[}\"\n",
            "printf '\\033[?2031l\\033[?2031$p'; IFS= read -r -s -t 3 -d y r\n",
            "printf 'off=<%s>\\n' \"${r#*[}\"\n",
            "printf '\\033[?996n'; IFS= read -r -s -t 3 -d n r\n",
            "printf 'scheme2=<%s>\\n' \"${r#*[}\"\n",
        ),
    );
    t.wait_for_text("waiting");
    t.set_theme(true);
    t.wait_for_text("scheme2=<");

    let lines = t.snapshot_text();
    let field = |name: &str| -> String {
        let tag = format!("{name}=<");
        lines
            .iter()
            .find_map(|l| l.split_once(tag.as_str()).map(|(_, rest)| rest))
            .and_then(|rest| rest.split('>').next())
            .unwrap_or_else(|| panic!("no {name} line in:\n{}", lines.join("\n")))
            .to_string()
    };
    assert_eq!(field("scheme"), "?997;1", "dark scheme should report 1");
    assert_eq!(field("before"), "?2031;2$", "mode 2031 starts reset");
    assert_eq!(field("after"), "?2031;1$", "DECSET 2031 should stick");
    assert_eq!(
        field("notify"),
        "?997;2",
        "switching to light should notify"
    );
    assert_eq!(field("off"), "?2031;2$", "DECRST 2031 should clear it");
    assert_eq!(
        field("scheme2"),
        "?997;2",
        "query should see the light scheme"
    );
}

/// Write `script` to a temp file and run it under bash in the active tab.
/// Returns the tempdir, which the caller must keep alive for the run.
fn run_bash_script(t: &mut AtermTest, script: &str) -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("mktemp");
    let path = dir.path().join("osc52.sh");
    std::fs::write(&path, script).expect("write script");
    // A script file sidesteps nested quoting through the IPC + shell, and
    // `read -d` needs bash, so invoke it explicitly rather than via $SHELL.
    t.type_line(&format!("bash {}", path.display()));
    dir
}

/// `OSC 52 ; c ; <base64>` is how a program running inside the terminal —
/// typically over ssh, where it has no access to the local clipboard —
/// asks the terminal to copy on its behalf. tmux's `set-clipboard on`,
/// neovim's osc52 provider and `yank` all speak it.
#[test]
fn osc52_copies_program_text_to_the_system_clipboard() {
    require_display!();
    let _clipboard = common::clipboard_guard();
    // Empty config: aterm's defaults (copy allowed) under a config dir the
    // developer's own alacritty.toml can't reach into.
    let mut t = AtermTest::spawn_with_config("");
    t.set_clipboard("clipboard-before-osc52");

    let _dir = run_bash_script(
        &mut t,
        concat!(
            "payload='hello from osc52 ✓'\n",
            "printf '\\033]52;c;%s\\a' \"$(printf '%s' \"$payload\" | base64)\"\n",
            "echo OSC52_COPY_SENT\n",
        ),
    );
    t.wait_for_text("OSC52_COPY_SENT");
    t.wait_for_clipboard("hello from osc52 ✓");
}

/// The selection byte `p` (primary) has nowhere else to go on a terminal with
/// a single clipboard, so it lands there too rather than being dropped.
#[test]
fn osc52_primary_selection_target_also_reaches_the_clipboard() {
    require_display!();
    let _clipboard = common::clipboard_guard();
    let mut t = AtermTest::spawn_with_config("");
    t.set_clipboard("clipboard-before-osc52");

    let _dir = run_bash_script(
        &mut t,
        concat!(
            "printf '\\033]52;p;%s\\a' \"$(printf '%s' 'primary-target' | base64)\"\n",
            "echo OSC52_COPY_SENT\n",
        ),
    );
    t.wait_for_text("OSC52_COPY_SENT");
    t.wait_for_clipboard("primary-target");
}

/// `[terminal].osc52 = "Disabled"` turns the whole protocol off, for users who
/// don't want a remote program touching their clipboard at all.
#[test]
fn osc52_copy_can_be_disabled_by_config() {
    require_display!();
    let _clipboard = common::clipboard_guard();
    let mut t = AtermTest::spawn_with_config("[terminal]\nosc52 = \"Disabled\"\n");
    t.set_clipboard("clipboard-before-osc52");

    let _dir = run_bash_script(
        &mut t,
        concat!(
            "printf '\\033]52;c;%s\\a' \"$(printf '%s' 'should-not-copy' | base64)\"\n",
            "echo OSC52_COPY_SENT\n",
        ),
    );
    t.wait_for_text("OSC52_COPY_SENT");
    // The sequence has been parsed by the time the following echo renders;
    // the short grace period covers the clipboard write that a regression
    // would queue behind it.
    std::thread::sleep(std::time::Duration::from_millis(500));
    assert_eq!(
        t.clipboard().as_deref(),
        Some("clipboard-before-osc52"),
        "OSC 52 copy should be ignored when the config disables it"
    );
}

/// `OSC 52 ; c ; ?` asks the terminal to hand the clipboard's contents *back*
/// to the program. Run the query and report what (if anything) came back.
fn osc52_query_reply(t: &mut AtermTest) -> String {
    let _dir = run_bash_script(
        t,
        concat!(
            "printf '\\033]52;c;?\\a'\n",
            // BEL terminator in the query means the reply is BEL-terminated,
            // so `read -d` can stop on it. -t bounds the wait for the case
            // where the terminal (correctly) never answers.
            "IFS= read -r -s -t 3 -d $'\\a' reply\n",
            "printf 'osc52=<%s>\\n' \"$(printf '%s' \"${reply#*;c;}\" | base64 -d 2>/dev/null)\"\n",
        ),
    );
    t.wait_for_text_within("osc52=<", std::time::Duration::from_secs(10));
    let lines = t.snapshot_text();
    let reply = lines
        .iter()
        .find_map(|l| l.split_once("osc52=<").map(|(_, rest)| rest))
        .unwrap_or_else(|| panic!("no osc52 line in:\n{}", lines.join("\n")));
    reply.split('>').next().unwrap_or("").to_string()
}

/// Reads are denied out of the box (alacritty's default, and the reason the
/// default isn't simply "on"): a program that can read the clipboard can
/// exfiltrate whatever you last copied, which OSC 52's copy direction gains
/// nothing from.
#[test]
fn osc52_clipboard_read_is_denied_by_default() {
    require_display!();
    let _clipboard = common::clipboard_guard();
    let mut t = AtermTest::spawn_with_config("");
    t.set_clipboard("secret-clip-42");
    assert_eq!(
        osc52_query_reply(&mut t),
        "",
        "the terminal should not answer an OSC 52 clipboard query by default"
    );
}

/// ...but a user who opts in with `CopyPaste` gets the reply.
#[test]
fn osc52_clipboard_read_works_when_configured() {
    require_display!();
    let _clipboard = common::clipboard_guard();
    let mut t = AtermTest::spawn_with_config("[terminal]\nosc52 = \"CopyPaste\"\n");
    t.set_clipboard("secret-clip-42");
    assert_eq!(osc52_query_reply(&mut t), "secret-clip-42");
}

/// DECSCUSR (`CSI n SP q`) is how vim, fish and zsh's vi-mode switch the
/// cursor between a block and a bar. `n` pairs a shape with a blink state;
/// aterm doesn't blink, so 5/6 land on the same beam as 4/3's underline.
#[test]
fn cursor_shape_follows_decscusr() {
    require_display!();
    let mut t = AtermTest::spawn_with_config("");
    assert_eq!(t.cursor().shape, "block", "default shape");

    for (param, want) in [
        ("6", "beam"),
        ("5", "beam"),
        ("4", "underline"),
        ("3", "underline"),
        ("2", "block"),
        // 0 means "reset to the terminal's configured default".
        ("0", "block"),
    ] {
        t.type_line(&format!("printf '\\033[{param} q'"));
        t.wait_for_cursor_shape(want);
    }
}

/// `OSC 50 ; CursorShape=n` is the same request in OSC form (Konsole's, also
/// emitted by some tmux configs and by `zsh-vi-mode`).
#[test]
fn cursor_shape_follows_osc_50() {
    require_display!();
    let mut t = AtermTest::spawn_with_config("");

    for (shape, want) in [("1", "beam"), ("2", "underline"), ("0", "block")] {
        t.type_line(&format!("printf '\\033]50;CursorShape={shape}\\a'"));
        t.wait_for_cursor_shape(want);
    }
}

/// `[cursor].style` picks the shape aterm starts with — and the one a
/// program's `CSI 0 SP q` reset returns to, which is the whole reason it has
/// to reach alacritty_terminal's config rather than just the renderer.
#[test]
fn cursor_shape_default_comes_from_config() {
    require_display!();
    let mut t = AtermTest::spawn_with_config("[cursor]\nstyle = \"Beam\"\n");
    assert_eq!(t.cursor().shape, "beam", "configured default shape");

    t.type_line("printf '\\033[2 q'");
    t.wait_for_cursor_shape("block");
    t.type_line("printf '\\033[0 q'");
    t.wait_for_cursor_shape("beam");
}

/// DECTCEM (`CSI ? 25 l/h`) hides and shows the cursor — every full-screen
/// program does this while repainting.
#[test]
fn cursor_visibility_follows_dectcem() {
    require_display!();
    let mut t = AtermTest::spawn_with_config("");
    assert!(t.cursor().visible, "cursor starts visible");

    t.type_line("printf '\\033[?25l'");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while t.cursor().visible {
        assert!(
            std::time::Instant::now() < deadline,
            "cursor never hid after DECTCEM reset"
        );
        std::thread::sleep(std::time::Duration::from_millis(50));
    }

    t.type_line("printf '\\033[?25h'");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while !t.cursor().visible {
        assert!(
            std::time::Instant::now() < deadline,
            "cursor never came back after DECTCEM set"
        );
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

/// `OSC 11` repoints the background; `OSC 111` puts it back. The reported
/// value is what the grid — and the padding around it — is painted with.
#[test]
fn osc11_changes_the_rendered_background() {
    require_display!();
    let mut t = AtermTest::spawn_with_config("[colors.primary]\nbackground = \"#101010\"\n");
    assert_eq!(t.terminal_background(), "#101010");

    t.type_line("printf '\\033]11;#3a1f5d\\a'");
    t.wait_for_terminal_background("#3a1f5d");

    t.type_line("printf '\\033]111\\a'");
    t.wait_for_terminal_background("#101010");
}

/// `OSC 4` repoints a palette slot, and `OSC 104` resets it. Slot 1 (red) is
/// what `\033[31m` text renders with.
#[test]
fn osc4_repoints_a_palette_slot() {
    require_display!();
    let mut t = AtermTest::spawn_with_config("[colors.normal]\nred = \"#aa0000\"\n");

    // Ask the terminal what slot 1 is, before and after changing it: the
    // reply is generated from the same table the renderer reads.
    assert_eq!(query_color(&mut t, "4;1"), "#aa0000");
    t.type_line("printf '\\033]4;1;#00cc44\\a'");
    wait_for_color(&mut t, "4;1", "#00cc44");
    t.type_line("printf '\\033]104;1\\a'");
    wait_for_color(&mut t, "4;1", "#aa0000");
}

/// Ask the terminal for a color with `OSC <spec> ; ?` and return the reply as
/// `#rrggbb`. `spec` is e.g. `"4;1"` for palette slot 1 or `"11"` for the
/// background.
fn query_color(t: &mut AtermTest, spec: &str) -> String {
    let dir = tempfile::tempdir().expect("mktemp");
    let path = dir.path().join("query.sh");
    std::fs::write(
        &path,
        format!(
            "printf '\\033]{spec};?\\a'\n\
             IFS= read -r -s -t 3 -d $'\\a' reply\n\
             printf 'color=<%s>\\n' \"${{reply#*;rgb:}}\"\n"
        ),
    )
    .expect("write query script");
    t.type_line(&format!("bash {}", path.display()));
    t.wait_for_text_within("color=<", std::time::Duration::from_secs(10));
    let lines = t.snapshot_text();
    let raw = lines
        .iter()
        .rev()
        .find_map(|l| l.split_once("color=<").map(|(_, rest)| rest))
        .unwrap_or_else(|| panic!("no color line in:\n{}", lines.join("\n")));
    let raw = raw.split('>').next().unwrap_or("");
    // xterm replies with 16 bits per channel (`rgb:aaaa/0000/0000`); take the
    // high byte of each so the test can compare against the config's #rrggbb.
    let parts: Vec<&str> = raw.split('/').collect();
    assert_eq!(parts.len(), 3, "malformed color reply {raw:?}");
    format!("#{}{}{}", &parts[0][..2], &parts[1][..2], &parts[2][..2])
}

fn wait_for_color(t: &mut AtermTest, spec: &str, want: &str) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let got = query_color(t, spec);
        if got == want {
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "color {spec} never became {want}; last was {got}"
        );
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}
