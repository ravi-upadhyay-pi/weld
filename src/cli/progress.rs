use std::collections::BTreeMap;
use std::io::IsTerminal;
use std::io::Write;
use std::io::stderr;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

use anyhow::Error;
use parking_lot::Mutex;

use crate::cli::ProgressMode;

const THROTTLE_INTERVAL: Duration = Duration::from_millis(100);

type ProgressCallback = Arc<dyn Fn(&str) + Send + Sync>;
type ErrorCallback = Arc<dyn Fn(&str) + Send + Sync>;

#[derive(Clone, Copy, PartialEq, Eq)]
enum ActiveStyle {
    Silent,
    Interactive,
    Plain,
}

struct ProgressState {
    phase: String,
    done: usize,
    total: usize,
    active: BTreeMap<(String, u32), (String, String, Instant)>,
    started_at: Instant,
    last_draw: Option<Instant>,
    line_visible: bool,
    last_phase_printed: String,
}

impl Default for ProgressState {
    fn default() -> Self {
        Self {
            phase: String::new(),
            done: 0,
            total: 0,
            active: BTreeMap::new(),
            started_at: Instant::now(),
            last_draw: None,
            line_visible: false,
            last_phase_printed: String::new(),
        }
    }
}

/// Thread-safe live build progress reporter writing throttled status lines to stderr or a callback.
#[derive(Clone)]
pub struct ProgressReporter {
    style: ActiveStyle,
    immediate_errors: bool,
    callback: Option<ProgressCallback>,
    error_callback: Option<ErrorCallback>,
    state: Arc<Mutex<ProgressState>>,
    error_reported: Arc<AtomicBool>,
}

impl ProgressReporter {
    /// Creates a reporter configured for CLI `mode` and whether `--json` suppresses stderr output.
    pub fn new(mode: ProgressMode, json: bool) -> Self {
        let style = if json || mode == ProgressMode::None {
            ActiveStyle::Silent
        } else if mode == ProgressMode::Plain {
            ActiveStyle::Plain
        } else if stderr().is_terminal() {
            ActiveStyle::Interactive
        } else {
            ActiveStyle::Silent
        };
        Self {
            style,
            immediate_errors: !json && mode != ProgressMode::None,
            callback: None,
            error_callback: None,
            state: Arc::new(Mutex::new(ProgressState::default())),
            error_reported: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Creates a silent reporter used by unit tests and callers without terminal output.
    pub fn disabled() -> Self {
        Self::new(ProgressMode::None, true)
    }

    /// Creates a reporter forwarding formatted status lines to `callback`.
    pub fn with_callback(callback: ProgressCallback) -> Self {
        Self {
            style: ActiveStyle::Interactive,
            immediate_errors: false,
            callback: Some(callback),
            error_callback: None,
            state: Arc::new(Mutex::new(ProgressState::default())),
            error_reported: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Creates a reporter streaming progress and immediate error text to callbacks (used by daemon).
    pub fn with_stream(
        mode: ProgressMode,
        json: bool,
        stderr_is_tty: bool,
        callback: ProgressCallback,
        error_callback: ErrorCallback,
    ) -> Self {
        let style = if json || mode == ProgressMode::None {
            ActiveStyle::Silent
        } else if mode == ProgressMode::Plain {
            ActiveStyle::Plain
        } else if stderr_is_tty {
            ActiveStyle::Interactive
        } else {
            ActiveStyle::Silent
        };
        Self {
            style,
            immediate_errors: !json && mode != ProgressMode::None,
            callback: Some(callback),
            error_callback: Some(error_callback),
            state: Arc::new(Mutex::new(ProgressState::default())),
            error_reported: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Renders a pre-formatted status line received from a daemon stream.
    pub fn emit_external_line(&self, line: &str) {
        if self.style == ActiveStyle::Silent {
            return;
        }
        let mut guard = self.state.lock();
        if self.style == ActiveStyle::Plain {
            let _ = writeln!(stderr(), "{line}");
            return;
        }
        let mut out = stderr().lock();
        let _ = write!(out, "\r\x1b[2K{line}");
        let _ = out.flush();
        guard.line_visible = true;
    }

    /// Prints an immediate error string received from a daemon stream and suppresses duplicates.
    pub fn emit_external_error(&self, message: &str) {
        if !self.immediate_errors || self.error_reported.swap(true, Ordering::AcqRel) {
            return;
        }
        let mut guard = self.state.lock();
        self.clear_interactive_line(&mut guard);
        let _ = writeln!(stderr(), "error: {message}");
        let _ = stderr().flush();
    }

    /// Returns true when interactive carriage-return updates benefit from a periodic clock tick.
    pub fn is_interactive(&self) -> bool {
        self.style == ActiveStyle::Interactive
    }

    /// Returns true if an action failure was already printed immediately to stderr.
    pub fn error_reported(&self) -> bool {
        self.error_reported.load(Ordering::Acquire)
    }

    /// Switches the displayed build phase (`Resolving`, `Analyzing`, `Building`).
    pub fn set_phase(&self, phase: &str) {
        if self.style == ActiveStyle::Silent {
            return;
        }
        let mut guard = self.state.lock();
        if guard.phase == phase {
            return;
        }
        guard.phase = phase.to_string();
        if self.style == ActiveStyle::Plain {
            if guard.last_phase_printed != phase {
                guard.last_phase_printed = phase.to_string();
                let line = format!("{phase}...");
                if let Some(callback) = &self.callback {
                    callback(&line);
                } else {
                    let _ = writeln!(stderr(), "{line}");
                }
            }
            return;
        }
        self.draw_interactive(&mut guard, true);
    }

    /// Initializes action progress counters for a newly discovered dirty DAG wave.
    pub fn start_build(&self, total: usize) {
        if self.style == ActiveStyle::Silent {
            return;
        }
        let mut guard = self.state.lock();
        guard.phase = "Building".to_string();
        guard.done = 0;
        guard.total = total;
        guard.active.clear();
        if self.style == ActiveStyle::Plain {
            let line = format!("Building [0/{total}]...");
            if let Some(callback) = &self.callback {
                callback(&line);
            } else {
                let _ = writeln!(stderr(), "{line}");
            }
            return;
        }
        self.draw_interactive(&mut guard, true);
    }

    /// Records the start of an active action worker.
    pub fn action_started(&self, owner: &str, action_idx: u32, category: &str, identifier: &str) {
        if self.style == ActiveStyle::Silent {
            return;
        }
        let mut guard = self.state.lock();
        guard.active.insert(
            (owner.to_string(), action_idx),
            (category.to_string(), identifier.to_string(), Instant::now()),
        );
        if self.style == ActiveStyle::Interactive {
            self.draw_interactive(&mut guard, false);
        }
    }

    /// Records action completion and updates counters or emits a plain milestone line.
    pub fn action_finished(
        &self,
        owner: &str,
        action_idx: u32,
        category: &str,
        identifier: &str,
        failed: bool,
    ) {
        if self.style == ActiveStyle::Silent {
            return;
        }
        let mut guard = self.state.lock();
        guard.active.remove(&(owner.to_string(), action_idx));
        if !failed {
            guard.done = (guard.done + 1).min(guard.total.max(guard.done + 1));
        }
        if self.style == ActiveStyle::Plain {
            let status = if failed { "FAIL" } else { "OK" };
            let line = format!(
                "[{}/{}] {status} {category} {identifier}",
                guard.done, guard.total
            );
            if let Some(callback) = &self.callback {
                callback(&line);
            } else {
                let _ = writeln!(stderr(), "{line}");
            }
            return;
        }
        self.draw_interactive(&mut guard, false);
    }

    /// Redraws the interactive status line if the throttle interval has elapsed.
    pub fn tick(&self) {
        if self.style != ActiveStyle::Interactive {
            return;
        }
        let mut guard = self.state.lock();
        self.draw_interactive(&mut guard, false);
    }

    /// Prints the first action failure immediately while sibling workers finish cleanly.
    pub fn report_error(&self, err: &Error) {
        if !self.immediate_errors || self.error_reported.swap(true, Ordering::AcqRel) {
            return;
        }
        let message = format!("{err:#}");
        if let Some(callback) = &self.error_callback {
            callback(&message);
            return;
        }
        let mut guard = self.state.lock();
        self.clear_interactive_line(&mut guard);
        let _ = writeln!(stderr(), "error: {message}");
        let _ = stderr().flush();
    }

    /// Clears any active interactive status line cleanly before final command output prints.
    pub fn finish(&self) {
        if self.style != ActiveStyle::Interactive {
            return;
        }
        let mut guard = self.state.lock();
        self.clear_interactive_line(&mut guard);
    }

    fn draw_interactive(&self, state: &mut ProgressState, force: bool) {
        let now = Instant::now();
        if state.last_draw.is_none() && now.duration_since(state.started_at) < THROTTLE_INTERVAL {
            return;
        }
        if !force
            && state
                .last_draw
                .is_some_and(|prev| now.duration_since(prev) < THROTTLE_INTERVAL)
        {
            return;
        }
        state.last_draw = Some(now);
        let line = format_status_line(state, now);
        if let Some(callback) = &self.callback {
            callback(&line);
            return;
        }
        let mut out = stderr().lock();
        let _ = write!(out, "\r\x1b[2K{line}");
        let _ = out.flush();
        state.line_visible = true;
    }

    fn clear_interactive_line(&self, state: &mut ProgressState) {
        if !state.line_visible {
            return;
        }
        let mut out = stderr().lock();
        let _ = write!(out, "\r\x1b[2K");
        let _ = out.flush();
        state.line_visible = false;
    }
}

fn format_status_line(state: &ProgressState, now: Instant) -> String {
    if state.phase != "Building" || state.total == 0 {
        return format!("{}...", state.phase);
    }
    let active_count = state.active.len();
    let oldest = state.active.values().min_by_key(|(_, _, started)| *started);
    let Some((category, identifier, started)) = oldest else {
        return format!(
            "Building [{}/{}] ({active_count} running)",
            state.done, state.total
        );
    };
    let elapsed_secs = now.duration_since(*started).as_secs();
    format!(
        "Building [{}/{}] ({active_count} running): {category} {identifier} ({elapsed_secs}s)",
        state.done, state.total
    )
}
