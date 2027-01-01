use std::env;
use std::iter::Peekable;
#[cfg(unix)]
use std::mem::MaybeUninit;
use std::str::Chars;
use std::time::Duration;

use anyhow::Result;

use crate::fs_util::is_env_truthy;
use crate::model::UiMode;
use crate::model::parse_ui_mode;

const MIN_TERM_WIDTH: usize = 40;
const MAX_TERM_WIDTH: usize = 240;
const DEFAULT_TERM_WIDTH: usize = 80;

/// Effective output mode after combining flags, environment, and TTY detection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResolvedUi {
    Interactive,
    Agent,
    Ci,
    Quiet,
    Json,
}

/// Resolved terminal presentation parameters shared by progress and summary renderers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UiContext {
    pub mode: ResolvedUi,
    pub color: bool,
    pub github_actions: bool,
    pub term_width: usize,
}

/// Resolves effective UI mode, color support, CI annotations, and terminal width.
pub fn resolve_ui_context(
    cli_ui: Option<UiMode>,
    config_ui: Option<UiMode>,
    json: bool,
    env_lookup: impl Fn(&str) -> Option<String>,
    is_tty: bool,
    term_width: usize,
) -> Result<UiContext> {
    let mode = resolve_mode(cli_ui, config_ui, json, &env_lookup, is_tty)?;
    let no_color = env_non_empty(&env_lookup, "NO_COLOR");
    let clicolor_zero = env_lookup("CLICOLOR").as_deref() == Some("0");
    let dumb_term = env_lookup("TERM").as_deref() == Some("dumb");
    let forced_color = env_lookup("FORCE_COLOR").is_some_and(|val| is_env_truthy(&val))
        || env_lookup("CLICOLOR_FORCE").is_some_and(|val| is_env_truthy(&val));
    let color = mode == ResolvedUi::Interactive
        && !no_color
        && !clicolor_zero
        && !dumb_term
        && (is_tty || forced_color);
    let github_actions = env_enabled(&env_lookup, "GITHUB_ACTIONS");
    Ok(UiContext {
        mode,
        color,
        github_actions,
        term_width: term_width.clamp(MIN_TERM_WIDTH, MAX_TERM_WIDTH),
    })
}

/// Detects stderr terminal column width via `TIOCGWINSZ`, `COLUMNS`, or default 80, clamped to `40..=240`.
pub fn detect_terminal_width() -> usize {
    #[cfg(unix)]
    if let Some(cols) = query_ioctl_columns() {
        return cols.clamp(MIN_TERM_WIDTH, MAX_TERM_WIDTH);
    }
    let from_env = env::var("COLUMNS")
        .ok()
        .and_then(|raw| raw.trim().parse::<usize>().ok())
        .filter(|cols| *cols > 0);
    from_env
        .unwrap_or(DEFAULT_TERM_WIDTH)
        .clamp(MIN_TERM_WIDTH, MAX_TERM_WIDTH)
}

/// Styles `text` bold green when `ctx.color` is enabled.
pub fn green_bold(ctx: UiContext, text: &str) -> String {
    style_ansi(ctx, "1;32", text)
}

/// Styles `text` bold red when `ctx.color` is enabled.
pub fn red_bold(ctx: UiContext, text: &str) -> String {
    style_ansi(ctx, "1;31", text)
}

/// Styles `text` dim when `ctx.color` is enabled.
pub fn dim(ctx: UiContext, text: &str) -> String {
    style_ansi(ctx, "2", text)
}

/// Strips ANSI CSI, OSC, and single-character escape sequences from `input`.
pub fn strip_ansi(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' {
            consume_ansi_escape(&mut chars, |_| {});
            continue;
        }
        out.push(ch);
    }
    out
}

/// Truncates `input` to at most `max_width` visible characters (ignoring ANSI escape sequences).
pub fn truncate_visible(input: &str, max_width: usize) -> String {
    if max_width == 0 {
        return String::new();
    }
    if visible_char_count(input) <= max_width {
        return input.to_string();
    }
    if max_width <= 3 {
        return strip_ansi(input).chars().take(max_width).collect();
    }
    let keep = max_width - 3;
    let mut out = String::new();
    let mut count = 0usize;
    let mut saw_ansi = false;
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' {
            saw_ansi = true;
            consume_ansi_escape(&mut chars, |seq| out.push(seq));
            continue;
        }
        if count >= keep {
            break;
        }
        out.push(ch);
        count += 1;
    }
    out.push_str("...");
    if saw_ansi {
        out.push_str("\x1b[0m");
    }
    out
}

/// Formats milliseconds compactly (`12ms` or `45.2s`).
pub fn format_duration(duration_ms: u64) -> String {
    if duration_ms < 1000 {
        return format!("{duration_ms}ms");
    }
    format!("{:.1}s", duration_ms as f64 / 1000.0)
}

/// Formats elapsed duration as `MM:SS` for CI milestone timestamps.
pub fn format_elapsed_clock(elapsed: Duration) -> String {
    let total_secs = elapsed.as_secs();
    format!("{:02}:{:02}", total_secs / 60, total_secs % 60)
}

fn style_ansi(ctx: UiContext, code: &str, text: &str) -> String {
    if !ctx.color {
        return text.to_string();
    }
    format!("\x1b[{code}m{text}\x1b[0m")
}

fn visible_char_count(input: &str) -> usize {
    let mut count = 0usize;
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' {
            consume_ansi_escape(&mut chars, |_| {});
            continue;
        }
        count += 1;
    }
    count
}

fn consume_ansi_escape(chars: &mut Peekable<Chars<'_>>, mut emit: impl FnMut(char)) {
    emit('\x1b');
    match chars.peek().copied() {
        Some('[') => {
            emit(chars.next().expect("peeked '['"));
            for seq in chars.by_ref() {
                emit(seq);
                if ('\x40'..='\x7e').contains(&seq) {
                    break;
                }
            }
        }
        Some(']') => {
            emit(chars.next().expect("peeked ']'"));
            while let Some(seq) = chars.next() {
                emit(seq);
                if seq == '\x07' {
                    break;
                }
                if seq == '\x1b' && chars.peek() == Some(&'\\') {
                    emit(chars.next().expect("peeked '\\'"));
                    break;
                }
            }
        }
        Some(_) => {
            emit(chars.next().expect("peeked escape byte"));
        }
        None => {}
    }
}

fn resolve_mode(
    cli_ui: Option<UiMode>,
    config_ui: Option<UiMode>,
    json: bool,
    env_lookup: &impl Fn(&str) -> Option<String>,
    is_tty: bool,
) -> Result<ResolvedUi> {
    if json {
        return Ok(ResolvedUi::Json);
    }
    if let Some(ui) = cli_ui {
        if ui != UiMode::Auto {
            return Ok(map_ui_mode(ui));
        }
    } else if let Some(raw) = env_lookup("WELD_UI")
        && !raw.trim().is_empty()
    {
        let parsed = parse_ui_mode(&raw)?;
        if parsed != UiMode::Auto {
            return Ok(map_ui_mode(parsed));
        }
    } else if let Some(cfg_ui) = config_ui
        && cfg_ui != UiMode::Auto
    {
        return Ok(map_ui_mode(cfg_ui));
    }
    if env_enabled(env_lookup, "CI") {
        return Ok(ResolvedUi::Ci);
    }
    if env_lookup("TERM").as_deref() == Some("dumb") {
        return Ok(ResolvedUi::Agent);
    }
    if is_tty {
        return Ok(ResolvedUi::Interactive);
    }
    Ok(ResolvedUi::Agent)
}

fn map_ui_mode(mode: UiMode) -> ResolvedUi {
    match mode {
        UiMode::Interactive => ResolvedUi::Interactive,
        UiMode::Agent => ResolvedUi::Agent,
        UiMode::Ci => ResolvedUi::Ci,
        UiMode::Quiet => ResolvedUi::Quiet,
        UiMode::Auto => unreachable!("auto mode must be resolved before mapping"),
    }
}

fn env_non_empty(env_lookup: &impl Fn(&str) -> Option<String>, name: &str) -> bool {
    env_lookup(name).is_some_and(|val| !val.trim().is_empty())
}

fn env_enabled(env_lookup: &impl Fn(&str) -> Option<String>, name: &str) -> bool {
    env_lookup(name).is_some_and(|val| {
        let trimmed = val.trim();
        !trimmed.is_empty()
            && !matches!(trimmed.to_ascii_lowercase().as_str(), "0" | "false" | "no")
    })
}

#[cfg(unix)]
fn query_ioctl_columns() -> Option<usize> {
    let mut winsize = MaybeUninit::<libc::winsize>::uninit();
    // SAFETY: `ioctl(TIOCGWINSZ)` writes a `libc::winsize` into the valid pointer when returning 0.
    let status =
        unsafe { libc::ioctl(libc::STDERR_FILENO, libc::TIOCGWINSZ, winsize.as_mut_ptr()) };
    if status != 0 {
        return None;
    }
    // SAFETY: `status == 0` indicates the kernel initialized `winsize`.
    let cols = unsafe { winsize.assume_init() }.ws_col as usize;
    (cols > 0).then_some(cols)
}
