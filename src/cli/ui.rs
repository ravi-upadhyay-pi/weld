use std::env;
#[cfg(unix)]
use std::mem::MaybeUninit;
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
    scan_ansi(input, |segment, is_escape| {
        if !is_escape {
            out.push_str(segment);
        }
        true
    });
    out
}

/// Truncates `input` to at most `max_width` visible characters (ignoring ANSI escape sequences).
pub fn truncate_visible(input: &str, max_width: usize) -> String {
    if max_width == 0 {
        return String::new();
    }
    let keep = if max_width <= 3 {
        max_width
    } else {
        max_width - 3
    };
    let mut prefix = String::new();
    let mut count = 0usize;
    let mut saw_ansi = false;
    let mut truncated = false;
    scan_ansi(input, |segment, is_escape| {
        if is_escape {
            if max_width > 3 && count < keep {
                saw_ansi = true;
                prefix.push_str(segment);
            }
            return true;
        }
        count += 1;
        if count <= keep {
            prefix.push_str(segment);
            return true;
        }
        if count > max_width {
            truncated = true;
            return false;
        }
        true
    });
    if !truncated {
        return input.to_string();
    }
    if max_width > 3 {
        prefix.push_str("...");
        if saw_ansi {
            prefix.push_str("\x1b[0m");
        }
    }
    prefix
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

fn scan_ansi(input: &str, mut on_segment: impl FnMut(&str, bool) -> bool) {
    let mut rest = input;
    while !rest.is_empty() {
        let (len, is_escape) = if rest.starts_with('\x1b') {
            (ansi_escape_len(rest), true)
        } else {
            (rest.chars().next().map_or(0, char::len_utf8), false)
        };
        if !on_segment(&rest[..len], is_escape) {
            return;
        }
        rest = &rest[len..];
    }
}

fn ansi_escape_len(input: &str) -> usize {
    let mut chars = input.char_indices().peekable();
    let _ = chars.next();
    match chars.next() {
        Some((_, '[')) => chars
            .find(|(_, ch)| ('\x40'..='\x7e').contains(ch))
            .map_or(input.len(), |(idx, ch)| idx + ch.len_utf8()),
        Some((_, ']')) => {
            while let Some((idx, ch)) = chars.next() {
                if ch == '\x07' {
                    return idx + 1;
                }
                if ch == '\x1b'
                    && let Some((st_idx, _)) = chars.next_if(|(_, next)| *next == '\\')
                {
                    return st_idx + 1;
                }
            }
            input.len()
        }
        Some((idx, ch)) => idx + ch.len_utf8(),
        None => input.len(),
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
