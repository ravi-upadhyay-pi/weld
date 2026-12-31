use std::env;
#[cfg(unix)]
use std::mem::MaybeUninit;
use std::time::Duration;

use anyhow::Result;
use anyhow::bail;

use crate::cli::UiMode;

const MIN_TERM_WIDTH: usize = 40;
const MAX_TERM_WIDTH: usize = 240;
const DEFAULT_TERM_WIDTH: usize = 80;

const CI_ENV_VARS: &[&str] = &[
    "CI",
    "GITHUB_ACTIONS",
    "GITLAB_CI",
    "BUILDKITE",
    "CIRCLECI",
    "TF_BUILD",
    "JENKINS_URL",
];

const AGENT_NON_EMPTY_ENV_VARS: &[&str] = &[
    "CLAUDECODE",
    "CODEX_CI",
    "CODEX_SANDBOX",
    "CODEX_THREAD_ID",
    "OPENAI_CODEX",
    "CURSOR_AGENT",
    "GEMINI_CLI",
    "OPENCODE",
    "AIDER",
    "AMP_CURRENT_THREAD_ID",
];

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
    ui: UiMode,
    json: bool,
    env_lookup: impl Fn(&str) -> Option<String>,
    is_tty: bool,
    term_width: usize,
) -> Result<UiContext> {
    let mode = resolve_mode(ui, json, &env_lookup, is_tty)?;
    let no_color = env_non_empty(&env_lookup, "NO_COLOR");
    let clicolor_zero = env_lookup("CLICOLOR").as_deref() == Some("0");
    let dumb_term = env_lookup("TERM").as_deref() == Some("dumb");
    let forced_color =
        env_truthy(&env_lookup, "FORCE_COLOR") || env_truthy(&env_lookup, "CLICOLOR_FORCE");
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
    if !ctx.color {
        return text.to_string();
    }
    format!("\x1b[1;32m{text}\x1b[0m")
}

/// Styles `text` bold red when `ctx.color` is enabled.
pub fn red_bold(ctx: UiContext, text: &str) -> String {
    if !ctx.color {
        return text.to_string();
    }
    format!("\x1b[1;31m{text}\x1b[0m")
}

/// Styles `text` dim when `ctx.color` is enabled.
pub fn dim(ctx: UiContext, text: &str) -> String {
    if !ctx.color {
        return text.to_string();
    }
    format!("\x1b[2m{text}\x1b[0m")
}

/// Strips ANSI CSI, OSC, and single-character escape sequences from `input`.
pub fn strip_ansi(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch != '\x1b' {
            out.push(ch);
            continue;
        }
        match chars.peek().copied() {
            Some('[') => {
                chars.next();
                for seq in chars.by_ref() {
                    if ('\x40'..='\x7e').contains(&seq) {
                        break;
                    }
                }
            }
            Some(']') => {
                chars.next();
                while let Some(seq) = chars.next() {
                    if seq == '\x07' {
                        break;
                    }
                    if seq == '\x1b' && chars.peek() == Some(&'\\') {
                        chars.next();
                        break;
                    }
                }
            }
            Some(_) => {
                chars.next();
            }
            None => {}
        }
    }
    out
}

/// Truncates `input` to at most `max_width` visible characters (ignoring ANSI CSI codes).
pub fn truncate_visible(input: &str, max_width: usize) -> String {
    if max_width == 0 {
        return String::new();
    }
    let visible_len = strip_ansi(input).chars().count();
    if visible_len <= max_width {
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
        if ch == '\x1b' && chars.peek() == Some(&'[') {
            saw_ansi = true;
            out.push(ch);
            out.push(chars.next().expect("peeked '['"));
            for seq in chars.by_ref() {
                out.push(seq);
                if ('\x40'..='\x7e').contains(&seq) {
                    break;
                }
            }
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

fn resolve_mode(
    ui: UiMode,
    json: bool,
    env_lookup: &impl Fn(&str) -> Option<String>,
    is_tty: bool,
) -> Result<ResolvedUi> {
    if json {
        return Ok(ResolvedUi::Json);
    }
    if ui != UiMode::Auto {
        return Ok(map_ui_mode(ui));
    }
    if let Some(raw) = env_lookup("WELD_UI") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            let parsed = parse_ui_mode(trimmed)?;
            if parsed != UiMode::Auto {
                return Ok(map_ui_mode(parsed));
            }
        }
    }
    if CI_ENV_VARS.iter().any(|name| env_enabled(env_lookup, name)) {
        return Ok(ResolvedUi::Ci);
    }
    let agent_detected = AGENT_NON_EMPTY_ENV_VARS
        .iter()
        .any(|name| env_non_empty(env_lookup, name))
        || env_truthy(env_lookup, "AI_AGENT")
        || env_truthy(env_lookup, "AGENT")
        || env_lookup("TERM").as_deref() == Some("dumb");
    if agent_detected {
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

fn parse_ui_mode(raw: &str) -> Result<UiMode> {
    match raw.to_ascii_lowercase().as_str() {
        "auto" => Ok(UiMode::Auto),
        "interactive" => Ok(UiMode::Interactive),
        "agent" => Ok(UiMode::Agent),
        "ci" => Ok(UiMode::Ci),
        "quiet" => Ok(UiMode::Quiet),
        _ => bail!(
            "invalid WELD_UI value '{raw}': expected one of auto, interactive, agent, ci, quiet"
        ),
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

fn env_truthy(env_lookup: &impl Fn(&str) -> Option<String>, name: &str) -> bool {
    env_lookup(name).is_some_and(|val| {
        matches!(
            val.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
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
