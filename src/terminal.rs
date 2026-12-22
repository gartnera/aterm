use std::sync::Arc;

use alacritty_terminal::event::{Event as TermEvent, EventListener, Notify, WindowSize};
use alacritty_terminal::event_loop::{EventLoop as PtyLoop, Msg, Notifier};

use winit::event_loop::EventLoopProxy;

use crate::config::{Colors as ConfigColors, Config};
use crate::theme_mode::{self, FilteredPty, ThemeState};
use crate::WakeEvent;
use alacritty_terminal::grid::{Dimensions, Scroll};
use alacritty_terminal::index::{Column, Direction, Line, Point, Side};
use alacritty_terminal::selection::{Selection, SelectionType};
use alacritty_terminal::sync::FairMutex;
use alacritty_terminal::term::cell::Flags;
use alacritty_terminal::term::search::{RegexIter, RegexSearch};
use alacritty_terminal::term::test::TermSize;
use alacritty_terminal::term::Config as TermConfig;
use alacritty_terminal::term::{point_to_viewport, viewport_to_point, TermMode};
use alacritty_terminal::tty::{self, Options as PtyOptions, Shell};
use alacritty_terminal::vte::ansi::{
    Color as AnsiColor, CursorShape, CursorStyle, NamedColor, Rgb,
};
use alacritty_terminal::Term;
use crossbeam_channel::{unbounded, Receiver, Sender};

#[derive(Clone)]
pub struct ChannelListener {
    tx: Sender<TermEvent>,
    proxy: EventLoopProxy<WakeEvent>,
}

#[derive(Clone, Copy, Default)]
pub struct SnapCell {
    pub ch: char,
    pub fg: [u8; 3],
    pub bg: [u8; 3],
    pub bold: bool,
    pub italic: bool,
    /// True for cells with SGR underline *or* an OSC 8 hyperlink — the latter
    /// are conventionally rendered underlined so the user can see they're
    /// clickable without holding a modifier.
    pub underline: bool,
}

#[derive(Default)]
pub struct GridSnapshot {
    pub cells: Vec<Vec<SnapCell>>,
    pub cursor_line: usize,
    pub cursor_col: usize,
    pub cursor_visible: bool,
    /// Shape the program asked for via `OSC 50 ; CursorShape=n` or DECSCUSR
    /// (`CSI n SP q`), falling back to the configured default. `Hidden` is
    /// folded into `cursor_visible` instead of appearing here.
    pub cursor_shape: CursorShapeView,
    pub fg: [u8; 3],
    /// Terminal's default background — cells with this bg are not drawn so
    /// they fall through to the surface clear color.
    pub bg: [u8; 3],
    /// Active selection translated to viewport coordinates, if any. `end` is
    /// inclusive. For non-block selections, rows between start.line and
    /// end.line are fully selected across their entire width.
    pub selection: Option<SelectionView>,
}

/// The cursor shapes aterm draws. A narrower version of alacritty's
/// [`CursorShape`] — `Hidden` lives in `GridSnapshot::cursor_visible`, so the
/// renderer never has to consider a shape that draws nothing.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CursorShapeView {
    /// Filled block covering the whole cell; the glyph under it is inverted.
    #[default]
    Block,
    /// Outline of the cell, leaving the glyph visible.
    HollowBlock,
    /// Vertical bar at the cell's left edge (vim insert mode, `CSI 6 q`).
    Beam,
    /// Horizontal bar along the cell's bottom edge (`CSI 4 q`).
    Underline,
}

impl CursorShapeView {
    /// Stable lowercase name, used by the debug IPC so tests can assert on
    /// the shape a program asked for.
    pub fn name(self) -> &'static str {
        match self {
            Self::Block => "block",
            Self::HollowBlock => "hollow_block",
            Self::Beam => "beam",
            Self::Underline => "underline",
        }
    }
}

impl GridSnapshot {
    /// The column a *filled block* cursor covers on `row`, if any.
    ///
    /// Only the block shape hides the cell underneath, so it alone suppresses
    /// the cell's own background and inverts the glyph drawn there. A beam or
    /// underline sits beside the glyph and must leave both alone.
    pub fn block_cursor_col(&self, row: usize) -> Option<usize> {
        (self.cursor_visible
            && self.cursor_line == row
            && self.cursor_shape == CursorShapeView::Block)
            .then_some(self.cursor_col)
    }
}

#[derive(Clone, Copy)]
pub struct SelectionView {
    pub start_line: usize,
    pub start_col: usize,
    pub end_line: usize,
    pub end_col: usize,
    pub is_block: bool,
}

/// One inclusive horizontal span of a URL in viewport coordinates. URLs that
/// wrap across rows produce multiple spans.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UrlSpan {
    pub line: usize,
    pub start_col: usize,
    pub end_col: usize,
}

#[derive(Clone, Debug)]
pub struct UrlMatch {
    pub uri: String,
    pub spans: Vec<UrlSpan>,
}

/// Application's mouse-reporting preference, sampled from TermMode at the
/// moment of a winit mouse event. The input layer decides whether to
/// forward to the PTY or handle locally (selection / scroll) based on this.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MouseMode {
    pub reporting: MouseReporting,
    /// SGR encoding (DECSET 1006). When false, legacy X10 encoding applies.
    /// We only emit SGR — the legacy encoding can't represent cells past
    /// column 223 and is effectively obsolete.
    pub sgr: bool,
    /// DECSET 1007 — when true and no reporting mode is active, the app
    /// wants wheel scrolls translated into arrow keys (tmux/less idiom).
    pub alternate_scroll: bool,
    pub alt_screen: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MouseReporting {
    None,
    /// Press + release only (DECSET 1000).
    Click,
    /// Press + release + motion while a button is held (DECSET 1002).
    Drag,
    /// Press + release + all motion (DECSET 1003).
    AnyMotion,
}

#[cfg(target_os = "macos")]
fn default_shell() -> &'static str {
    "/bin/zsh"
}
#[cfg(not(target_os = "macos"))]
fn default_shell() -> &'static str {
    // /bin/sh is mandated by POSIX and present on every Linux distro and BSD.
    // We avoid hardcoding bash/zsh because not every minimal install has them.
    "/bin/sh"
}

/// Decide which `LANG` value to seed into the child environment.
///
/// `LC_ALL`, `LC_CTYPE`, and `LANG` form the precedence chain that determines
/// the ctype locale; if any is already present and non-empty the charset is
/// decided and we return `None` so the user's setting is left untouched.
/// Otherwise we return a UTF-8 locale the platform reliably provides: macOS
/// ships `en_US.UTF-8` but not `C.UTF-8`, while most Linux systems always have
/// `C.UTF-8` but may not have generated `en_US.UTF-8`. A locale that isn't
/// installed silently falls back to C, which would defeat the purpose.
fn default_lang(lookup: impl Fn(&str) -> Option<String>) -> Option<&'static str> {
    let has_locale = ["LC_ALL", "LC_CTYPE", "LANG"]
        .iter()
        .any(|k| lookup(k).map(|v| !v.is_empty()).unwrap_or(false));
    if has_locale {
        return None;
    }
    Some(if cfg!(target_os = "macos") {
        "en_US.UTF-8"
    } else {
        "C.UTF-8"
    })
}

/// Variables that tell programs which terminal they're in and what it can
/// do, seeded into every tab's environment.
///
/// `TERM_PROGRAM`/`TERM_PROGRAM_VERSION` name aterm. They're always
/// overwritten: when aterm is started from another terminal it inherits that
/// terminal's values, which would describe the wrong program.
///
/// `FORCE_HYPERLINK=1` tells programs that OSC 8 hyperlinks work here. There
/// is no query a program can send to ask, so tools guess from an allowlist of
/// `TERM_PROGRAM`/`TERM` values (the `supports-hyperlinks` npm package, which
/// Claude Code and much of the Node ecosystem use) that aterm isn't on, and
/// would otherwise print bare text where a link was meant. It's the override
/// that package documents. A value already in aterm's environment is kept, so
/// launching aterm with `FORCE_HYPERLINK=0` opts back out.
fn terminal_env(lookup: impl Fn(&str) -> Option<String>) -> Vec<(&'static str, String)> {
    let mut env = vec![
        ("TERM_PROGRAM", "aterm".to_string()),
        (
            "TERM_PROGRAM_VERSION",
            env!("CARGO_PKG_VERSION").to_string(),
        ),
    ];
    if lookup("FORCE_HYPERLINK").is_none() {
        env.push(("FORCE_HYPERLINK", "1".to_string()));
    }
    env
}

/// Render a path with `$HOME` collapsed to `~`, falling back to the
/// lossy display form when the path isn't UTF-8.
fn abbreviate_home(path: &std::path::Path) -> String {
    if let Some(home) = dirs::home_dir() {
        if let Ok(rest) = path.strip_prefix(&home) {
            if rest.as_os_str().is_empty() {
                return "~".to_string();
            }
            return format!("~/{}", rest.display());
        }
    }
    path.display().to_string()
}

/// URL regex borrowed from alacritty's hint mode defaults.
const URL_REGEX_PATTERN: &str =
    "(ipfs:|ipns:|magnet:|mailto:|gemini://|gopher://|https://|http://|news:|file:|git://|ssh:|ftp://)\
     [^\u{0000}-\u{001F}\u{007F}-\u{009F}<>\"\\s{-}\\^⟨⟩`\\\\]+";

/// Bound the regex sweep across linewraps. Without a cap, a URL stretched
/// across the whole scrollback would force us to scan it all.
const URL_MAX_SEARCH_LINES: i32 = 100;

/// Compile the URL regex used by `url_at`. Returns `None` only if the
/// hardcoded pattern fails to build, which is a programmer error.
pub fn compile_url_regex() -> Option<RegexSearch> {
    match RegexSearch::new(URL_REGEX_PATTERN) {
        Ok(r) => Some(r),
        Err(e) => {
            log::warn!("failed to compile URL regex: {e}");
            None
        }
    }
}

/// Trim trailing characters that commonly abut a URL in prose but aren't part
/// of it: sentence punctuation (`https://x.com.` → `https://x.com`) and
/// unbalanced closing brackets (`(see https://x.com)` matches `https://x.com)`
/// → `https://x.com`). A closing bracket is kept when an opening bracket
/// inside the URL balances it, so Wikipedia-style links like
/// `https://en.wikipedia.org/wiki/Foo_(bar)` survive intact. Returns the byte
/// length of the trimmed (kept) prefix.
fn trim_url_end(url: &str) -> usize {
    let mut end = url.len();
    loop {
        let kept = &url[..end];
        let Some(last) = kept.chars().next_back() else {
            break;
        };
        let keep = match last {
            '.' | ',' | ';' | ':' | '!' | '?' => false,
            ')' | ']' | '}' => {
                let (open, close) = match last {
                    ')' => ('(', ')'),
                    ']' => ('[', ']'),
                    _ => ('{', '}'),
                };
                kept.matches(open).count() >= kept.matches(close).count()
            }
            _ => true,
        };
        if keep {
            break;
        }
        end -= last.len_utf8();
    }
    end
}

/// Move `point` left by `n` cells, wrapping to the previous row's last column
/// at row boundaries. Used to pull a regex match's end back over trailing
/// punctuation. Trailing punctuation is single-width ASCII, so one trimmed
/// character is one cell.
fn move_point_left(mut point: Point, n: usize, cols: usize) -> Point {
    for _ in 0..n {
        if point.column.0 > 0 {
            point.column.0 -= 1;
        } else if cols > 0 {
            point.line -= 1;
            point.column = Column(cols - 1);
        }
    }
    point
}

enum Role {
    Fg,
    Bg,
}

fn rgb_to_arr(rgb: Rgb) -> [u8; 3] {
    [rgb.r, rgb.g, rgb.b]
}

fn dim([r, g, b]: [u8; 3]) -> [u8; 3] {
    // SGR 2 (dim) renders at ~66% intensity. Matches alacritty's fallback
    // when no explicit dim color is configured.
    [
        (r as f32 * 0.66).round() as u8,
        (g as f32 * 0.66).round() as u8,
        (b as f32 * 0.66).round() as u8,
    ]
}

fn named_from_palette(name: NamedColor, palette: &ConfigColors) -> Option<[u8; 3]> {
    use NamedColor as N;
    Some(match name {
        N::Foreground => palette.foreground,
        N::Background => palette.background,
        N::Cursor => palette.cursor,
        N::Black => palette.normal.black,
        N::Red => palette.normal.red,
        N::Green => palette.normal.green,
        N::Yellow => palette.normal.yellow,
        N::Blue => palette.normal.blue,
        N::Magenta => palette.normal.magenta,
        N::Cyan => palette.normal.cyan,
        N::White => palette.normal.white,
        N::BrightBlack => palette.bright.black,
        N::BrightRed => palette.bright.red,
        N::BrightGreen => palette.bright.green,
        N::BrightYellow => palette.bright.yellow,
        N::BrightBlue => palette.bright.blue,
        N::BrightMagenta => palette.bright.magenta,
        N::BrightCyan => palette.bright.cyan,
        N::BrightWhite => palette.bright.white,
        N::BrightForeground => palette.foreground,
        N::DimForeground => dim(palette.foreground),
        N::DimBlack => dim(palette.normal.black),
        N::DimRed => dim(palette.normal.red),
        N::DimGreen => dim(palette.normal.green),
        N::DimYellow => dim(palette.normal.yellow),
        N::DimBlue => dim(palette.normal.blue),
        N::DimMagenta => dim(palette.normal.magenta),
        N::DimCyan => dim(palette.normal.cyan),
        N::DimWhite => dim(palette.normal.white),
    })
}

fn indexed_from_palette(idx: u8, palette: &ConfigColors) -> [u8; 3] {
    // 0..16: configured normal / bright palette.
    if idx < 16 {
        let bright = idx >= 8;
        let pal = if bright {
            &palette.bright
        } else {
            &palette.normal
        };
        return match idx % 8 {
            0 => pal.black,
            1 => pal.red,
            2 => pal.green,
            3 => pal.yellow,
            4 => pal.blue,
            5 => pal.magenta,
            6 => pal.cyan,
            _ => pal.white,
        };
    }
    // 16..232: 6x6x6 colour cube.
    if (16..=231).contains(&idx) {
        let n = idx - 16;
        let r = n / 36;
        let g = (n / 6) % 6;
        let b = n % 6;
        let scale = |v: u8| if v == 0 { 0 } else { 55 + 40 * v };
        return [scale(r), scale(g), scale(b)];
    }
    // 232..256: 24-step greyscale ramp.
    let gray = 8 + 10 * (idx - 232);
    [gray, gray, gray]
}

/// Inverse of `NamedColor as usize` for the special slots above the 256
/// indexed colours. alacritty_terminal reports colour queries by slot number,
/// so `OSC 11 ; ?` arrives here as `257`.
fn named_color_from_index(index: usize) -> Option<NamedColor> {
    use NamedColor as N;
    const ALL: [NamedColor; 13] = [
        N::Foreground,
        N::Background,
        N::Cursor,
        N::DimBlack,
        N::DimRed,
        N::DimGreen,
        N::DimYellow,
        N::DimBlue,
        N::DimMagenta,
        N::DimCyan,
        N::DimWhite,
        N::BrightForeground,
        N::DimForeground,
    ];
    ALL.into_iter().find(|&n| n as usize == index)
}

fn resolve_color(
    color: AnsiColor,
    colors: &alacritty_terminal::term::color::Colors,
    palette: &ConfigColors,
    role: Role,
) -> [u8; 3] {
    match color {
        AnsiColor::Named(name) => match colors[name] {
            Some(rgb) => rgb_to_arr(rgb),
            None => named_from_palette(name, palette).unwrap_or(match role {
                Role::Fg => palette.foreground,
                Role::Bg => palette.background,
            }),
        },
        AnsiColor::Spec(rgb) => rgb_to_arr(rgb),
        AnsiColor::Indexed(idx) => match colors[idx as usize] {
            Some(rgb) => rgb_to_arr(rgb),
            None => indexed_from_palette(idx, palette),
        },
    }
}

/// Collect the per-row viewport spans of the OSC 8 hyperlink with id `id`
/// that contains `point`. Walks left/right from the point through cells that
/// share the id, stepping onto adjacent rows where the link wraps, so a link
/// whose display text spans several rows is highlighted on every row rather
/// than just the one under the cursor. The walk is clamped to the visible
/// viewport: a run that continues off-screen covers the edge row from column 0
/// (or to the last column), so there's no need to climb into the scrollback.
fn osc8_spans<T>(
    term: &alacritty_terminal::Term<T>,
    point: Point,
    id: &str,
    display_offset: usize,
    vp_lines: usize,
    cols: usize,
) -> Vec<UrlSpan> {
    if cols == 0 || vp_lines == 0 {
        return Vec::new();
    }
    let last_col = cols - 1;
    // Viewport line v maps to grid Line(v - display_offset); invert for bounds.
    let top_line = Line(-(display_offset as i32));
    let bottom_line = top_line + (vp_lines as i32 - 1);

    let same_id = |line: Line, col: usize| match term.grid()[line][Column(col)].hyperlink() {
        Some(h) => h.id() == id,
        None => false,
    };

    // Walk to the start of the run. At column 0, step onto the previous row's
    // last column when the link wraps there.
    let mut start = point;
    loop {
        if start.column.0 > 0 {
            if same_id(start.line, start.column.0 - 1) {
                start.column.0 -= 1;
                continue;
            }
            break;
        }
        if start.line > top_line && same_id(start.line - 1i32, last_col) {
            start.line -= 1i32;
            start.column = Column(last_col);
            continue;
        }
        break;
    }

    // Walk to the end of the run, stepping onto the next row's first column.
    let mut end = point;
    loop {
        if end.column.0 < last_col {
            if same_id(end.line, end.column.0 + 1) {
                end.column.0 += 1;
                continue;
            }
            break;
        }
        if end.line < bottom_line && same_id(end.line + 1i32, 0) {
            end.line += 1i32;
            end.column = Column(0);
            continue;
        }
        break;
    }

    let mut spans = Vec::with_capacity((end.line.0 - start.line.0 + 1).max(0) as usize);
    for line in start.line.0..=end.line.0 {
        let s = if line == start.line.0 {
            start.column.0
        } else {
            0
        };
        let e = if line == end.line.0 {
            end.column.0
        } else {
            last_col
        };
        let vp_line = line + display_offset as i32;
        if vp_line < 0 || vp_line >= vp_lines as i32 {
            continue;
        }
        spans.push(UrlSpan {
            line: vp_line as usize,
            start_col: s,
            end_col: e,
        });
    }
    spans
}

/// Convert a regex `Match` (inclusive grid-line range) into per-row viewport
/// spans, clamped to the visible grid. Returns empty if the entire match is
/// off-screen.
fn match_to_spans(
    start: Point,
    end: Point,
    display_offset: usize,
    vp_lines: usize,
    vp_cols: usize,
) -> Vec<UrlSpan> {
    let start_line = start.line.0 + display_offset as i32;
    let end_line = end.line.0 + display_offset as i32;
    if end_line < 0 || start_line >= vp_lines as i32 || vp_cols == 0 {
        return Vec::new();
    }
    let max_col = vp_cols - 1;
    let lo = start_line.max(0);
    let hi = end_line.min(vp_lines as i32 - 1);
    let mut spans = Vec::with_capacity((hi - lo + 1) as usize);
    for line in lo..=hi {
        let s = if line == start_line {
            start.column.0.min(max_col)
        } else {
            0
        };
        let e = if line == end_line {
            end.column.0.min(max_col)
        } else {
            max_col
        };
        spans.push(UrlSpan {
            line: line as usize,
            start_col: s,
            end_col: e,
        });
    }
    spans
}

/// A clipboard request a program made through OSC 52, handed up to the app
/// layer because the OS clipboard handle lives there (one per window, not one
/// per tab).
///
/// aterm has a single clipboard, so both selections OSC 52 can name — `c`
/// (clipboard) and `p`/`s` (primary selection) — map onto it. That mirrors
/// macOS, where there is no primary selection either, and beats dropping a
/// `p` request on the floor: a program that asked for *a* clipboard gets the
/// only one aterm has.
pub enum ClipboardOp {
    /// `OSC 52 ; c ; <base64>` — store this text on the system clipboard.
    /// Already base64-decoded and UTF-8 validated by alacritty_terminal.
    Store(String),
    /// `OSC 52 ; c ; ?` — the program wants the clipboard's contents. The
    /// payload formats the reply escape sequence, which the caller writes
    /// back to the PTY. Only produced when the config allows clipboard reads
    /// (see [`crate::config::Config::osc52`]).
    Load(Arc<dyn Fn(&str) -> String + Sync + Send>),
}

impl EventListener for ChannelListener {
    fn send_event(&self, event: TermEvent) {
        let _ = self.tx.send(event);
        let _ = self.proxy.send_event(WakeEvent);
    }
}

pub struct TerminalSession {
    term: Arc<FairMutex<Term<ChannelListener>>>,
    notifier: Notifier,
    events: Receiver<TermEvent>,
    title: String,
    cols: u16,
    lines: u16,
    /// Cell pixel size, kept current by [`resize`](Self::resize) so a
    /// `CSI 14 t` (text area size in pixels) query can be answered.
    cell_width: u16,
    cell_height: u16,
    exited: bool,
    palette: ConfigColors,
    /// Dark/light state for `CSI ? 996 n` and mode 2031, shared with the
    /// PTY reader that answers the queries (see [`crate::theme_mode`]).
    theme: Arc<ThemeState>,
    /// When false, OSC 0/1/2 title-change requests from the running program
    /// are ignored — the tab keeps its initial title.
    dynamic_title: bool,
    /// OSC 52 clipboard requests parsed since the last drain. Queued here
    /// rather than handled inline because the OS clipboard handle lives in
    /// the app layer; see [`take_clipboard_ops`](Self::take_clipboard_ops).
    clipboard_ops: Vec<ClipboardOp>,
    /// PID of the shell process spawned for this tab. Used to resolve the
    /// shell's current working directory when the user opens a new tab so
    /// it inherits the cd'd-to location.
    shell_pid: Option<u32>,
    /// A dup of the pty master fd, kept so we can call tcgetpgrp() to find
    /// the tty's foreground process for the tab title. The pty's own Drop
    /// sends SIGHUP explicitly (it doesn't rely on the master fd closing),
    /// so holding this extra fd doesn't change shutdown behaviour.
    #[cfg(unix)]
    tty_fd: Option<std::os::fd::OwnedFd>,
    /// Last resolved tab label. The render path reads this through
    /// [`tab_label`](Self::tab_label) so a repaint never touches the heavy
    /// foreground-process lookup (`sysctl(KERN_PROCARGS2)` on macOS copies the
    /// target's whole args+env blob). The event loop recomputes it on a fixed
    /// cadence via [`refresh_label`](Self::refresh_label), independent of
    /// render cadence, so the title stays fresh even while the foreground
    /// program repaints slowly (htop, ~1 fps) or sits idle (shell at a prompt).
    #[cfg(unix)]
    label_cache: std::cell::RefCell<Option<String>>,
}

impl TerminalSession {
    pub fn spawn(
        cols: u16,
        lines: u16,
        cell_width: u16,
        cell_height: u16,
        proxy: EventLoopProxy<WakeEvent>,
        config: &Config,
        working_directory: Option<std::path::PathBuf>,
    ) -> std::io::Result<Self> {
        let window_size = WindowSize {
            num_lines: lines,
            num_cols: cols,
            cell_width,
            cell_height,
        };
        let term_size = TermSize::new(cols as usize, lines as usize);

        let mut pty_options = PtyOptions::default();
        // On macOS, alacritty defaults to `/usr/bin/login`, which the harness
        // sandbox blocks. Explicitly use $SHELL so we spawn the shell directly
        // without `login`. Fall back to a platform-appropriate shell that is
        // virtually always present.
        let shell_path = std::env::var("SHELL")
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| default_shell().to_string());
        // Spawn a login shell on macOS. The per-user PATH there — Homebrew's
        // `eval "$(brew shellenv)"` and the system `path_helper` — lives in
        // login-only files (/etc/zprofile, ~/.zprofile, ~/.bash_profile) that a
        // non-login shell never sources, so without this `$PATH` is missing
        // /opt/homebrew/bin and friends and `brew` is "command not found".
        // alacritty gets this for free by launching via `/usr/bin/login`; since
        // we bypass `login` (the sandbox blocks it, see above) we pass `-l`
        // ourselves. macOS Terminal and iTerm both default to login shells, so
        // this matches expectations. On Linux the convention is the opposite —
        // interactive non-login shells reading ~/.bashrc — and alacritty doesn't
        // use `login` there either, so we leave the shell non-login.
        #[cfg(target_os = "macos")]
        let shell_args = vec!["-l".to_string()];
        #[cfg(not(target_os = "macos"))]
        let shell_args = Vec::new();
        pty_options.shell = Some(Shell::new(shell_path, shell_args));
        // GUI-spawned processes (Finder/Spotlight/.app, .desktop launchers)
        // inherit an empty TERM, leaving ncurses programs unable to initialize.
        // Set it here so the shell works regardless of how aterm itself was
        // launched.
        pty_options
            .env
            .insert("TERM".into(), "xterm-256color".into());
        pty_options
            .env
            .insert("COLORTERM".into(), "truecolor".into());
        // GUI-launched apps (Finder/Spotlight/.app, .desktop launchers) also
        // inherit no locale, so the shell — and pagers/ncurses programs like
        // `less`, which `git log` pipes through — fall back to the C locale and
        // render every non-ASCII byte as an escape (e.g. "ñ" shows as
        // "<C3><B1>"). Seed a UTF-8 locale, but only when none is already set,
        // so a user's real locale is never clobbered.
        if let Some(lang) = default_lang(|k| std::env::var(k).ok()) {
            pty_options.env.insert("LANG".into(), lang.into());
        }
        for (key, value) in terminal_env(|k| std::env::var(k).ok()) {
            pty_options.env.insert(key.into(), value);
        }
        // Caller-supplied working directory wins (used to inherit the cwd
        // of the active tab on Cmd+T). Fall back to $HOME when aterm's
        // own cwd looks like the launcher default (`/`).
        pty_options.working_directory = working_directory.filter(|p| p.is_dir());
        if pty_options.working_directory.is_none()
            && std::env::current_dir()
                .map(|p| p == std::path::Path::new("/"))
                .unwrap_or(false)
        {
            pty_options.working_directory = dirs::home_dir();
        }
        // window_id is opaque metadata used by alacritty's PTY layer.
        let pty = tty::new(&pty_options, window_size, 0)?;
        // Capture the child PID *before* the pty is moved into PtyLoop —
        // we need it to look up the shell's cwd later via /proc on Linux
        // or proc_pidinfo on macOS.
        let shell_pid = pty.child().id();
        // Dup the master fd while we still hold the pty, so we can poll the
        // tty's foreground process group later (tcgetpgrp) for the title.
        #[cfg(unix)]
        let tty_fd = {
            use std::os::fd::AsFd;
            pty.file().as_fd().try_clone_to_owned().ok()
        };

        let (events_tx, events_rx) = unbounded();
        let listener = ChannelListener {
            tx: events_tx,
            proxy,
        };

        // Everything else stays at alacritty's defaults. `osc52` decides
        // whether a program can reach the local clipboard; the cursor style is
        // what a program's DECSCUSR / OSC 50 reset (`CSI 0 SP q`) falls back
        // to, so it has to be the user's configured shape, not alacritty's.
        let term_config = TermConfig {
            osc52: config.osc52,
            default_cursor_style: CursorStyle {
                shape: config.cursor_shape,
                blinking: false,
            },
            ..TermConfig::default()
        };
        let term = Term::new(term_config, &term_size, listener.clone());
        let term = Arc::new(FairMutex::new(term));

        let theme = ThemeState::new(config.colors.is_dark());
        let pty = FilteredPty::new(pty, theme.clone(), listener.clone());
        let pty_loop = PtyLoop::new(
            term.clone(),
            listener,
            pty,
            pty_options.drain_on_exit,
            false,
        )?;
        let notifier = Notifier(pty_loop.channel());
        let _io_thread = pty_loop.spawn();

        Ok(Self {
            term,
            notifier,
            events: events_rx,
            title: "shell".into(),
            cols,
            lines,
            cell_width,
            cell_height,
            exited: false,
            palette: config.colors.clone(),
            theme,
            dynamic_title: config.dynamic_title,
            clipboard_ops: Vec::new(),
            shell_pid: Some(shell_pid),
            #[cfg(unix)]
            tty_fd,
            #[cfg(unix)]
            label_cache: std::cell::RefCell::new(None),
        })
    }

    /// Best-effort lookup of the shell's current working directory.
    /// Returns None if the platform isn't supported, the shell process
    /// has exited, or the OS denied the read. Used to seed a new tab's
    /// cwd from the active tab.
    pub fn cwd(&self) -> Option<std::path::PathBuf> {
        self.shell_pid.and_then(crate::cwd::cwd_of_pid)
    }

    pub fn is_exited(&self) -> bool {
        self.exited
    }

    /// Whether the terminal is in DECCKM (application cursor) mode. Used by
    /// the keyboard mapper to choose between CSI and SS3 arrow sequences.
    pub fn app_cursor_mode(&self) -> bool {
        self.term.lock().mode().contains(TermMode::APP_CURSOR)
    }

    /// Whether the application has enabled bracketed paste (DEC private 2004).
    /// When true, pasted text should be wrapped in `\x1b[200~ … \x1b[201~`.
    pub fn bracketed_paste(&self) -> bool {
        self.term.lock().mode().contains(TermMode::BRACKETED_PASTE)
    }

    /// Snapshot of the application's mouse-reporting configuration. Used by
    /// the input layer to decide between selection/scrolling (default) and
    /// forwarding mouse events to the PTY (when the app has opted in).
    pub fn mouse_mode(&self) -> MouseMode {
        let mode = *self.term.lock().mode();
        let reporting = if mode.contains(TermMode::MOUSE_MOTION) {
            MouseReporting::AnyMotion
        } else if mode.contains(TermMode::MOUSE_DRAG) {
            MouseReporting::Drag
        } else if mode.contains(TermMode::MOUSE_REPORT_CLICK) {
            MouseReporting::Click
        } else {
            MouseReporting::None
        };
        MouseMode {
            reporting,
            sgr: mode.contains(TermMode::SGR_MOUSE),
            // ALTERNATE_SCROLL is set by tmux/less etc. to convert wheel
            // events into arrow keys when reporting isn't active. Caller
            // checks this when no real reporting mode is in effect.
            alternate_scroll: mode.contains(TermMode::ALTERNATE_SCROLL),
            alt_screen: mode.contains(TermMode::ALT_SCREEN),
        }
    }

    pub fn title(&self) -> &str {
        &self.title
    }

    /// Title to display in the tab strip / OS window. Returns the label last
    /// resolved by [`refresh_label`](Self::refresh_label), computing it once
    /// lazily if the event loop hasn't polled yet. The render path calls this
    /// (twice per tab in the layout pass, once for the OS window title), so it
    /// must stay cheap — the heavy foreground-process lookup lives in
    /// `refresh_label`, which the event loop drives on a fixed cadence rather
    /// than per frame.
    pub fn tab_label(&self) -> String {
        #[cfg(unix)]
        {
            if let Some(label) = self.label_cache.borrow().as_ref() {
                return label.clone();
            }
            let label = self.compute_tab_label();
            *self.label_cache.borrow_mut() = Some(label.clone());
            label
        }
        #[cfg(not(unix))]
        self.compute_tab_label()
    }

    /// Recompute the tab label from the live foreground process and store it
    /// for [`tab_label`](Self::tab_label) to serve. Returns whether the label
    /// changed, so the event loop can repaint only when something visible
    /// moved. This is where the heavy `tcgetpgrp`/`invoked_name`/`cwd_of_pid`
    /// lookups happen; the event loop calls it on a fixed cadence, so their
    /// rate is bounded by the poll interval no matter how fast output flows —
    /// and the title no longer lags a slow- or non-repainting foreground job.
    #[cfg(unix)]
    pub fn refresh_label(&self) -> bool {
        let label = self.compute_tab_label();
        let mut cache = self.label_cache.borrow_mut();
        if cache.as_deref() == Some(label.as_str()) {
            false
        } else {
            *cache = Some(label);
            true
        }
    }

    /// Resolve the tab label from scratch. When a child program (htop, vim,
    /// claude, …) is running in the foreground we show its name and cwd as
    /// `name (cwd)`, since the shell stops updating its own OSC title while a
    /// foreground job runs. When the shell itself is in the foreground we
    /// return its bare title — the prompt already shows the cwd, so there's
    /// nothing useful to add.
    fn compute_tab_label(&self) -> String {
        let base = self.title();
        #[cfg(unix)]
        {
            use std::os::fd::AsRawFd;
            let Some(tty_fd) = self.tty_fd.as_ref() else {
                return base.to_string();
            };
            let Some(fg_pid) = crate::cwd::foreground_pid(tty_fd.as_raw_fd()) else {
                return base.to_string();
            };
            // tcgetpgrp returns the shell's pgid while it's at the prompt;
            // that equals the shell pid for our interactive shell, so skip
            // the suffix in that case — the prompt already shows the cwd.
            if self.shell_pid == Some(fg_pid) {
                return base.to_string();
            }
            // Prefer the name as invoked (argv[0]) over the kernel's comm: a
            // tool installed as a version-named binary behind a symlink
            // (…/versions/2.1.150 with a `claude` symlink) reports "2.1.150"
            // from comm but "claude" from argv[0] — the latter is what the
            // user typed and recognises. Fall back to comm when argv is
            // unreadable (e.g. a setuid program owned by another user).
            let name =
                crate::cwd::invoked_name(fg_pid).or_else(|| crate::cwd::process_name(fg_pid));
            // ssh is the one program whose own title we keep verbatim: its
            // *local* cwd (~ or wherever you launched it) says nothing useful,
            // while the remote shell's title — forwarded through ssh as OSC
            // 0/2 — names the host/path you actually care about. Every other
            // program gets `name (cwd)`; we can't honour a program's own title
            // by attribution because the shell's preexec title (zsh sets one
            // per command) races the tcsetpgrp handoff and gets misattributed
            // to the job, which is why this used to suppress the cwd for *all*
            // commands.
            if name.as_deref() == Some("ssh") {
                return base.to_string();
            }
            // The foreground program's own cwd can be unreadable even though it
            // exists — on macOS proc_pidinfo denies PROC_PIDVNODEPATHINFO for a
            // process whose euid differs from ours, which is the case for
            // setuid-root tools like /usr/bin/top. Fall back to the shell's
            // cwd: the program inherited it on launch and almost never chdirs
            // away, and the shell runs as us so its cwd is always readable.
            let cwd = crate::cwd::cwd_of_pid(fg_pid)
                .or_else(|| self.shell_pid.and_then(crate::cwd::cwd_of_pid))
                .map(|p| abbreviate_home(&p));
            match (name, cwd) {
                (Some(name), Some(cwd)) => format!("{name} ({cwd})"),
                (Some(name), None) => name,
                (None, Some(cwd)) => format!("{base} ({cwd})"),
                (None, None) => base.to_string(),
            }
        }
        #[cfg(not(unix))]
        base.to_string()
    }

    pub fn send_input<B: Into<std::borrow::Cow<'static, [u8]>>>(&self, bytes: B) {
        self.notifier.notify(bytes);
    }

    /// Scroll the viewport. Use `Scroll::Bottom` to snap back to live output.
    pub fn scroll(&self, scroll: Scroll) {
        self.term.lock().scroll_display(scroll);
    }

    /// Begin a new character selection at the given viewport cell.
    pub fn selection_start(&self, vp_line: usize, vp_col: usize, right_half: bool) {
        self.start_selection(SelectionType::Simple, vp_line, vp_col, right_half);
    }

    /// Begin a word (semantic) selection at the given viewport cell. The
    /// selection immediately expands to the surrounding word; dragging then
    /// extends it word-by-word. Used for double-click.
    pub fn selection_start_word(&self, vp_line: usize, vp_col: usize, right_half: bool) {
        self.start_selection(SelectionType::Semantic, vp_line, vp_col, right_half);
    }

    fn start_selection(&self, ty: SelectionType, vp_line: usize, vp_col: usize, right_half: bool) {
        let mut term = self.term.lock();
        let lines = term.screen_lines();
        let cols = term.columns();
        let vp_line = vp_line.min(lines.saturating_sub(1));
        let vp_col = vp_col.min(cols.saturating_sub(1));
        let display_offset = term.grid().display_offset();
        let point = viewport_to_point(display_offset, Point::new(vp_line, Column(vp_col)));
        let side = if right_half { Side::Right } else { Side::Left };
        term.selection = Some(Selection::new(ty, point, side));
    }

    /// Extend the in-progress selection to the given viewport cell.
    pub fn selection_update(&self, vp_line: usize, vp_col: usize, right_half: bool) {
        let mut term = self.term.lock();
        let lines = term.screen_lines();
        let cols = term.columns();
        let vp_line = vp_line.min(lines.saturating_sub(1));
        let vp_col = vp_col.min(cols.saturating_sub(1));
        let display_offset = term.grid().display_offset();
        let point = viewport_to_point(display_offset, Point::new(vp_line, Column(vp_col)));
        let side = if right_half { Side::Right } else { Side::Left };
        if let Some(sel) = term.selection.as_mut() {
            sel.update(point, side);
        }
    }

    pub fn clear_selection(&self) {
        self.term.lock().selection = None;
    }

    /// Resolve an OSC 8 hyperlink at the given viewport cell, if any. Pure
    /// cell-attribute lookup — does not run the URL regex. Used for hover
    /// preview without a modifier, since OSC 8 link text hides its URI.
    pub fn osc8_at(&self, vp_line: usize, vp_col: usize) -> Option<UrlMatch> {
        let term = self.term.lock();
        let lines = term.screen_lines();
        let cols = term.columns();
        if cols == 0 || lines == 0 || vp_line >= lines || vp_col >= cols {
            return None;
        }
        let display_offset = term.grid().display_offset();
        let point = viewport_to_point(display_offset, Point::new(vp_line, Column(vp_col)));
        let link = term.grid()[point].hyperlink()?;
        let full = link.uri();
        // Some emitters fold trailing prose punctuation into the hyperlink
        // target (e.g. a sentence-ending period). Trim it so the opened URL
        // matches what the user sees, the same way we do for regex matches.
        let uri = full[..trim_url_end(full)].to_string();
        let id = link.id().to_string();
        let spans = osc8_spans(&term, point, &id, display_offset, lines, cols);
        Some(UrlMatch { uri, spans })
    }

    /// Resolve the URL (if any) at the given viewport cell. Tries OSC 8
    /// first; falls back to running the URL regex across the visible
    /// viewport (plus a bounded gutter for wrapped long URLs) and returns
    /// the match containing the point.
    pub fn url_at(
        &self,
        regex: &mut RegexSearch,
        vp_line: usize,
        vp_col: usize,
    ) -> Option<UrlMatch> {
        if let Some(m) = self.osc8_at(vp_line, vp_col) {
            return Some(m);
        }

        let term = self.term.lock();
        let lines = term.screen_lines();
        let cols = term.columns();
        if cols == 0 || lines == 0 || vp_line >= lines || vp_col >= cols {
            return None;
        }
        let display_offset = term.grid().display_offset();
        let point = viewport_to_point(display_offset, Point::new(vp_line, Column(vp_col)));

        let viewport_start = Line(-(display_offset as i32));
        let viewport_end = viewport_start + (lines as i32 - 1);
        let mut start = term.line_search_left(Point::new(viewport_start, Column(0)));
        let mut end =
            term.line_search_right(Point::new(viewport_end, Column(cols.saturating_sub(1))));
        start.line = start.line.max(viewport_start - URL_MAX_SEARCH_LINES);
        end.line = end.line.min(viewport_end + URL_MAX_SEARCH_LINES);

        let mat = RegexIter::new(start, end, Direction::Right, &term, regex)
            .skip_while(|rm| rm.end().line < viewport_start)
            .take_while(|rm| rm.start().line <= viewport_end)
            .find(|rm| rm.contains(&point))?;

        let start = *mat.start();
        let full = term.bounds_to_string(start, *mat.end());
        let kept = trim_url_end(&full);
        // Trimmed chars are single-byte ASCII punctuation, so the byte count
        // dropped equals the number of cells to pull the end back.
        let end = move_point_left(*mat.end(), full.len() - kept, cols);
        let uri = full[..kept].to_string();
        let spans = match_to_spans(start, end, display_offset, lines, cols);
        Some(UrlMatch { uri, spans })
    }

    pub fn selection_text(&self) -> Option<String> {
        self.term
            .lock()
            .selection_to_string()
            .filter(|s| !s.is_empty())
    }

    pub fn resize(&mut self, cols: u16, lines: u16, cell_width: u16, cell_height: u16) {
        self.cols = cols;
        self.lines = lines;
        self.cell_width = cell_width;
        self.cell_height = cell_height;
        let window_size = WindowSize {
            num_lines: lines,
            num_cols: cols,
            cell_width,
            cell_height,
        };
        let size = TermSize::new(cols as usize, lines as usize);
        if let Err(e) = self.notifier.0.send(Msg::Resize(window_size)) {
            log::warn!("failed to notify PTY of resize: {e}");
        }
        self.term.lock().resize(size);
    }

    /// Replace the color palette used to resolve named/indexed/default cell
    /// colors when this tab is snapshotted for rendering. Called when the OS
    /// light/dark appearance changes so existing tabs repaint in the new
    /// scheme. A program that turned on mode 2031 is told about the change.
    pub fn set_palette(&mut self, palette: ConfigColors) {
        if palette == self.palette {
            return;
        }
        let dark = palette.is_dark();
        self.palette = palette;
        self.theme.set_dark(dark);
        if self.theme.updates_enabled() {
            self.send_input(theme_mode::scheme_report(dark).into_bytes());
        }
    }

    /// Snapshot the current viewport for rendering. Takes the lock briefly,
    /// then releases it so the renderer can run unsynchronized.
    pub fn snapshot(&self) -> GridSnapshot {
        let mut snap = GridSnapshot::default();
        self.snapshot_into(&mut snap);
        snap
    }

    /// Like [`snapshot`](Self::snapshot), but writes into a caller-owned
    /// buffer so the per-row cell vectors are reused frame to frame instead
    /// of reallocated for every repaint.
    pub fn snapshot_into(&self, out: &mut GridSnapshot) {
        let term = self.term.lock();
        let content = term.renderable_content();
        let display_offset = content.display_offset;
        let cols = term.columns();
        let lines = term.screen_lines();
        let cursor_point = content.cursor.point;
        out.cursor_visible = !matches!(content.cursor.shape, CursorShape::Hidden);
        out.cursor_shape = match content.cursor.shape {
            CursorShape::Beam => CursorShapeView::Beam,
            CursorShape::Underline => CursorShapeView::Underline,
            CursorShape::HollowBlock => CursorShapeView::HollowBlock,
            // Hidden never reaches the renderer (cursor_visible is false).
            CursorShape::Block | CursorShape::Hidden => CursorShapeView::Block,
        };
        out.selection = content.selection.and_then(|range| {
            // Convert to viewport coordinates and clamp to the visible grid so
            // selections that extend into scrollback off-screen render as a
            // partial highlight rather than disappearing.
            let start_line = range.start.line.0 + display_offset as i32;
            let end_line = range.end.line.0 + display_offset as i32;
            if end_line < 0 || start_line >= lines as i32 {
                return None;
            }
            let start_line = start_line.max(0) as usize;
            let end_line = end_line.min(lines as i32 - 1) as usize;
            Some(SelectionView {
                start_line,
                start_col: range.start.column.0.min(cols.saturating_sub(1)),
                end_line,
                end_col: range.end.column.0.min(cols.saturating_sub(1)),
                is_block: range.is_block,
            })
        });

        out.cells.resize_with(lines, Vec::new);
        for row in &mut out.cells {
            row.clear();
            row.resize(cols, SnapCell::default());
        }

        for indexed in content.display_iter {
            let Some(vp) = point_to_viewport(display_offset, indexed.point) else {
                continue;
            };
            if vp.line >= lines || vp.column.0 >= cols {
                continue;
            }
            let cell = &indexed.cell;
            let mut fg = resolve_color(cell.fg, content.colors, &self.palette, Role::Fg);
            let mut bg = resolve_color(cell.bg, content.colors, &self.palette, Role::Bg);
            if cell.flags.contains(Flags::INVERSE) {
                std::mem::swap(&mut fg, &mut bg);
            }
            let ch = if cell.flags.contains(Flags::WIDE_CHAR_SPACER) {
                '\0'
            } else {
                cell.c
            };
            let underline =
                cell.hyperlink().is_some() || cell.flags.intersects(Flags::ALL_UNDERLINES);
            out.cells[vp.line][vp.column.0] = SnapCell {
                ch,
                fg,
                bg,
                bold: cell.flags.contains(Flags::BOLD),
                italic: cell.flags.contains(Flags::ITALIC),
                underline,
            };
        }
        let cursor_vp = point_to_viewport(display_offset, cursor_point);
        out.cursor_line = cursor_vp.map(|p| p.line).unwrap_or(0);
        out.cursor_col = cursor_vp.map(|p| p.column.0).unwrap_or(0);
        out.fg = content.colors[NamedColor::Foreground]
            .map(rgb_to_arr)
            .unwrap_or(self.palette.foreground);
        out.bg = content.colors[NamedColor::Background]
            .map(rgb_to_arr)
            .unwrap_or(self.palette.background);
    }

    /// Snapshot the visible viewport as plain text — one string per row, with
    /// trailing spaces trimmed. Wide-char spacer slots are dropped so two-col
    /// glyphs appear once. Used by the debug IPC for assertions in tests.
    pub fn snapshot_text(&self) -> Vec<String> {
        let snap = self.snapshot();
        snap.cells
            .iter()
            .map(|row| {
                let mut s: String = row
                    .iter()
                    .filter(|c| c.ch != '\0')
                    .map(|c| if c.ch == '\0' { ' ' } else { c.ch })
                    .collect();
                let trimmed = s.trim_end().len();
                s.truncate(trimmed);
                s
            })
            .collect()
    }

    /// Resolve the colour a program would see for palette slot `index`
    /// (0..=255 indexed, 256.. the [`NamedColor`] specials), honouring any
    /// OSC 4/10/11/12 override the program itself has set. Backs the reply
    /// to `OSC 4;<n>;?` / `OSC 10;?` / `OSC 11;?` / `OSC 12;?` queries.
    fn color_at(&self, index: usize) -> Option<Rgb> {
        if let Some(rgb) = self.term.lock().colors()[index] {
            return Some(rgb);
        }
        let arr = match u8::try_from(index) {
            Ok(idx) => indexed_from_palette(idx, &self.palette),
            Err(_) => named_from_palette(named_color_from_index(index)?, &self.palette)?,
        };
        Some(Rgb {
            r: arr[0],
            g: arr[1],
            b: arr[2],
        })
    }

    /// Take the OSC 52 clipboard requests collected by
    /// [`pump_events`](Self::pump_events). The app drains these after every
    /// pump: it owns the OS clipboard handle, and a `Load` reply has to be
    /// written back to this session's PTY.
    pub fn take_clipboard_ops(&mut self) -> Vec<ClipboardOp> {
        std::mem::take(&mut self.clipboard_ops)
    }

    /// Drain any pending alacritty events. Returns whether a redraw is needed.
    ///
    /// Besides bookkeeping (title, exit), this is where terminal *queries*
    /// get their answers: alacritty_terminal parses `CSI 6 n` (cursor
    /// position report), `CSI c` (device attributes), `CSI ? u` (kitty
    /// keyboard flags), `OSC 11 ; ?` (background colour) and friends, but it
    /// only hands us the reply text — writing it back to the PTY is the
    /// embedder's job. Same for OSC 52 clipboard requests, which are queued
    /// for the app layer (see
    /// [`take_clipboard_ops`](Self::take_clipboard_ops)). Programs that probe the terminal at startup (neovim
    /// sends DA1, OSC 11 and DSR 6, then waits for the DSR reply as a
    /// sentinel) hang on a timeout and complain — "did not detect DSR
    /// response from terminal" — if these are dropped.
    pub fn pump_events(&mut self) -> bool {
        let mut wake = false;
        while let Ok(event) = self.events.try_recv() {
            match event {
                TermEvent::Title(t) => {
                    if self.dynamic_title {
                        self.title = t;
                    }
                }
                TermEvent::ResetTitle => {
                    if self.dynamic_title {
                        self.title = "shell".into();
                    }
                }
                TermEvent::PtyWrite(text) => self.send_input(text.into_bytes()),
                TermEvent::ColorRequest(index, format) => match self.color_at(index) {
                    Some(rgb) => self.send_input(format(rgb).into_bytes()),
                    None => log::debug!("ignoring colour query for unknown index {index}"),
                },
                TermEvent::TextAreaSizeRequest(format) => {
                    let size = WindowSize {
                        num_lines: self.lines,
                        num_cols: self.cols,
                        cell_width: self.cell_width,
                        cell_height: self.cell_height,
                    };
                    self.send_input(format(size).into_bytes());
                }
                // OSC 52. alacritty_terminal has already enforced the
                // configured policy (and decoded/validated the payload) by
                // the time either of these is emitted, so anything arriving
                // here is allowed to proceed.
                TermEvent::ClipboardStore(_, text) => {
                    self.clipboard_ops.push(ClipboardOp::Store(text))
                }
                TermEvent::ClipboardLoad(_, format) => {
                    self.clipboard_ops.push(ClipboardOp::Load(format))
                }
                TermEvent::Wakeup => wake = true,
                TermEvent::Exit | TermEvent::ChildExit(_) => {
                    self.exited = true;
                    wake = true;
                }
                other => log::trace!("unhandled terminal event: {other:?}"),
            }
        }
        wake
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn named_color_index_round_trips() {
        use NamedColor as N;
        for n in [N::Foreground, N::Background, N::Cursor, N::DimForeground] {
            assert_eq!(named_color_from_index(n as usize), Some(n));
        }
        // OSC 11 (background) arrives as slot 257.
        assert_eq!(named_color_from_index(257), Some(N::Background));
        // Indexed colours and out-of-range slots are not named colours.
        assert_eq!(named_color_from_index(0), None);
        assert_eq!(named_color_from_index(255), None);
        assert_eq!(named_color_from_index(269), None);
    }

    #[test]
    fn default_lang_skips_when_locale_already_set() {
        // Any of the three vars being set means the charset is already decided.
        assert_eq!(
            default_lang(|k| (k == "LANG").then(|| "fr_FR.UTF-8".into())),
            None
        );
        assert_eq!(
            default_lang(|k| (k == "LC_CTYPE").then(|| "C".into())),
            None
        );
        assert_eq!(
            default_lang(|k| (k == "LC_ALL").then(|| "en_GB.UTF-8".into())),
            None
        );
    }

    #[test]
    fn default_lang_seeds_utf8_when_locale_absent() {
        // No locale present at all → seed a platform-appropriate UTF-8 locale.
        let lang = default_lang(|_| None).expect("should seed a default locale");
        assert!(
            lang.ends_with(".UTF-8"),
            "expected a UTF-8 locale, got {lang:?}"
        );
        // An empty value counts as unset (env vars are often exported empty).
        assert!(default_lang(|_| Some(String::new())).is_some());
    }

    #[test]
    fn terminal_env_names_aterm_and_advertises_hyperlinks() {
        let env = terminal_env(|_| None);
        let get = |k: &str| env.iter().find(|(n, _)| *n == k).map(|(_, v)| v.as_str());
        assert_eq!(get("TERM_PROGRAM"), Some("aterm"));
        assert_eq!(get("TERM_PROGRAM_VERSION"), Some(env!("CARGO_PKG_VERSION")));
        assert_eq!(get("FORCE_HYPERLINK"), Some("1"));

        // An inherited TERM_PROGRAM (aterm launched from iTerm) is replaced.
        let env = terminal_env(|k| (k == "TERM_PROGRAM").then(|| "iTerm.app".into()));
        assert!(env.contains(&("TERM_PROGRAM", "aterm".to_string())));

        // A user's own FORCE_HYPERLINK (e.g. 0 to opt out) is left alone.
        let env = terminal_env(|k| (k == "FORCE_HYPERLINK").then(|| "0".into()));
        assert!(env.iter().all(|(k, _)| *k != "FORCE_HYPERLINK"));
    }

    #[test]
    fn indexed_palette_first_8_match_normal() {
        let p = ConfigColors::default();
        assert_eq!(indexed_from_palette(0, &p), p.normal.black);
        assert_eq!(indexed_from_palette(1, &p), p.normal.red);
        assert_eq!(indexed_from_palette(7, &p), p.normal.white);
    }

    #[test]
    fn indexed_palette_bright_block_match_bright() {
        let p = ConfigColors::default();
        assert_eq!(indexed_from_palette(8, &p), p.bright.black);
        assert_eq!(indexed_from_palette(15, &p), p.bright.white);
    }

    #[test]
    fn indexed_palette_color_cube_endpoints() {
        let p = ConfigColors::default();
        // idx 16 is the (0,0,0) corner of the 6x6x6 cube.
        assert_eq!(indexed_from_palette(16, &p), [0, 0, 0]);
        // idx 231 is (5,5,5): r=g=b = 55 + 40*5 = 255.
        assert_eq!(indexed_from_palette(231, &p), [255, 255, 255]);
    }

    #[test]
    fn indexed_palette_greyscale_endpoints() {
        let p = ConfigColors::default();
        // idx 232: 8 + 10*0 = 8.
        assert_eq!(indexed_from_palette(232, &p), [8, 8, 8]);
        // idx 255: 8 + 10*23 = 238.
        assert_eq!(indexed_from_palette(255, &p), [238, 238, 238]);
    }

    #[test]
    fn dim_reduces_intensity() {
        assert_eq!(dim([100, 200, 0]), [66, 132, 0]);
        assert_eq!(dim([0, 0, 0]), [0, 0, 0]);
    }

    #[test]
    fn url_regex_compiles() {
        // The pattern is hardcoded; a compile failure would silently disable
        // URL detection, so guard it with a build-time-ish check.
        assert!(compile_url_regex().is_some());
    }

    fn pt(line: i32, col: usize) -> Point {
        Point::new(Line(line), Column(col))
    }

    #[test]
    fn match_to_spans_single_line_in_viewport() {
        // Match on viewport row 2 (grid line -3 with display_offset 5),
        // columns 4..=10. Spans should be a single inclusive range.
        let spans = match_to_spans(pt(-3, 4), pt(-3, 10), 5, 10, 80);
        assert_eq!(
            spans,
            vec![UrlSpan {
                line: 2,
                start_col: 4,
                end_col: 10
            }]
        );
    }

    #[test]
    fn match_to_spans_multi_line_fills_middle_rows() {
        // Match from row 1 col 70 to row 3 col 5; middle row should span the
        // full width.
        let spans = match_to_spans(pt(-4, 70), pt(-2, 5), 5, 10, 80);
        assert_eq!(
            spans,
            vec![
                UrlSpan {
                    line: 1,
                    start_col: 70,
                    end_col: 79
                },
                UrlSpan {
                    line: 2,
                    start_col: 0,
                    end_col: 79
                },
                UrlSpan {
                    line: 3,
                    start_col: 0,
                    end_col: 5
                },
            ]
        );
    }

    #[test]
    fn match_to_spans_clips_off_screen_top_and_bottom() {
        // Match starts above the viewport (grid line -10, display_offset 5
        // → vp line -5) and ends inside it on row 1. Spans should start at
        // row 0.
        let spans = match_to_spans(pt(-10, 0), pt(-4, 3), 5, 10, 80);
        assert_eq!(spans.first().map(|s| s.line), Some(0));
        assert_eq!(spans.last().map(|s| (s.line, s.end_col)), Some((1, 3)));

        // Entirely below the viewport: no spans.
        let spans = match_to_spans(pt(20, 0), pt(20, 5), 5, 10, 80);
        assert!(spans.is_empty());
    }

    #[test]
    fn match_to_spans_handles_zero_width_grid() {
        let spans = match_to_spans(pt(0, 0), pt(0, 0), 0, 5, 0);
        assert!(spans.is_empty());
    }

    fn trim(url: &str) -> &str {
        &url[..trim_url_end(url)]
    }

    #[test]
    fn trim_url_strips_trailing_sentence_punctuation() {
        assert_eq!(trim("https://example.com."), "https://example.com");
        assert_eq!(trim("https://example.com,"), "https://example.com");
        assert_eq!(trim("https://example.com!?"), "https://example.com");
        assert_eq!(trim("https://example.com/foo:"), "https://example.com/foo");
    }

    #[test]
    fn trim_url_strips_unbalanced_closing_bracket() {
        // The leading `(` isn't part of the regex match (it precedes the
        // scheme), so the match ends with a dangling `)`.
        assert_eq!(trim("https://example.com)"), "https://example.com");
        assert_eq!(trim("https://example.com/foo)."), "https://example.com/foo");
        assert_eq!(trim("https://example.com]"), "https://example.com");
    }

    #[test]
    fn trim_url_keeps_balanced_brackets() {
        let wiki = "https://en.wikipedia.org/wiki/Foo_(bar)";
        assert_eq!(trim(wiki), wiki);
        let nested = "https://example.com/a(b)c";
        assert_eq!(trim(nested), nested);
    }

    #[test]
    fn trim_url_leaves_clean_urls_untouched() {
        let url = "https://example.com/path?q=1#frag";
        assert_eq!(trim(url), url);
    }

    #[test]
    fn move_point_left_wraps_rows() {
        // Within a row.
        assert_eq!(move_point_left(pt(0, 5), 2, 80), pt(0, 3));
        // No movement.
        assert_eq!(move_point_left(pt(0, 5), 0, 80), pt(0, 5));
        // Wraps to previous row's last column.
        assert_eq!(move_point_left(pt(-1, 0), 1, 80), pt(-2, 79));
    }
}
