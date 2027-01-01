use std::collections::BTreeMap;
use std::io::Write;
use std::io::stderr;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::thread;
use std::thread::JoinHandle;
use std::time::Duration;
use std::time::Instant;

use anyhow::Error;
use parking_lot::Condvar;
use parking_lot::Mutex;
use serde::Deserialize;
use serde::Serialize;

use crate::cli::render::format_action_failure;
use crate::cli::ui::ResolvedUi;
use crate::cli::ui::UiContext;
use crate::cli::ui::format_elapsed_clock;
use crate::cli::ui::truncate_visible;
use crate::model::ActionFailure;

const INTERACTIVE_INTERVAL: Duration = Duration::from_millis(100);
const CI_INITIAL_MILESTONE: Duration = Duration::from_secs(5);
const CI_REPEAT_INTERVAL: Duration = Duration::from_secs(10);

/// High-level execution phase displayed by live UI renderers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum BuildPhase {
    Resolving,
    Analyzing,
    Building,
    Testing,
}

impl BuildPhase {
    /// Returns the human-readable phase label.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Resolving => "Resolving",
            Self::Analyzing => "Analyzing",
            Self::Building => "Building",
            Self::Testing => "Testing",
        }
    }
}

/// Typed progress and failure event streamed from execution workers or daemon to the client UI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum UiEvent {
    PhaseChanged {
        phase: BuildPhase,
    },
    WorkAdded {
        count: usize,
    },
    WorkItemStarted {
        owner: String,
        idx: u32,
        category: String,
        identifier: String,
    },
    WorkItemFinished {
        owner: String,
        idx: u32,
        failed: bool,
    },
    ActionFailed {
        failure: ActionFailure,
    },
    ErrorMessage {
        message: String,
    },
}

type EventSink = Arc<dyn Fn(UiEvent) + Send + Sync>;
type OutputSink = Arc<dyn Fn(&str) + Send + Sync>;

struct RendererState {
    phase: BuildPhase,
    done: usize,
    total: usize,
    active: BTreeMap<(String, u32), (String, String, Instant)>,
    started_at: Instant,
    last_draw: Option<Instant>,
    lines_drawn: u8,
    next_ci_milestone: Duration,
}

impl Default for RendererState {
    fn default() -> Self {
        Self {
            phase: BuildPhase::Resolving,
            done: 0,
            total: 0,
            active: BTreeMap::new(),
            started_at: Instant::now(),
            last_draw: None,
            lines_drawn: 0,
            next_ci_milestone: CI_INITIAL_MILESTONE,
        }
    }
}

/// Client-side renderer translating `UiEvent` values into interactive, CI, or silent output.
pub struct UiRenderer {
    ctx: UiContext,
    sink: Option<OutputSink>,
    state: Mutex<RendererState>,
    error_reported: AtomicBool,
}

impl UiRenderer {
    /// Creates a renderer writing live updates and immediate errors to stderr.
    pub fn new(ctx: UiContext) -> Self {
        Self {
            ctx,
            sink: None,
            state: Mutex::new(RendererState::default()),
            error_reported: AtomicBool::new(false),
        }
    }

    /// Creates a renderer emitting raw output chunks to `sink` instead of stderr (for unit tests).
    pub fn with_sink(ctx: UiContext, sink: OutputSink) -> Self {
        Self {
            ctx,
            sink: Some(sink),
            state: Mutex::new(RendererState::default()),
            error_reported: AtomicBool::new(false),
        }
    }

    /// Returns true when this renderer periodically redraws on a background ticker.
    pub fn needs_ticker(&self) -> bool {
        matches!(self.ctx.mode, ResolvedUi::Interactive | ResolvedUi::Ci)
    }

    /// Returns true once an immediate failure was printed and final output should not duplicate it.
    pub fn error_reported(&self) -> bool {
        self.error_reported.load(Ordering::Acquire)
    }

    /// Applies one `UiEvent` at the current instant.
    pub fn apply(&self, event: UiEvent) {
        self.apply_at(event, Instant::now());
    }

    /// Triggers a timer redraw or milestone check at the current instant.
    pub fn tick(&self) {
        self.tick_at(Instant::now());
    }

    /// Applies one `UiEvent` using caller-supplied `now` for deterministic tests.
    pub fn apply_at(&self, event: UiEvent, now: Instant) {
        if !matches!(self.ctx.mode, ResolvedUi::Interactive | ResolvedUi::Ci) {
            return;
        }
        match event {
            UiEvent::PhaseChanged { phase } => {
                let mut state = self.state.lock();
                if state.phase == phase {
                    return;
                }
                let entering_distinct =
                    matches!(phase, BuildPhase::Testing) || state.phase == BuildPhase::Testing;
                state.phase = phase;
                if entering_distinct {
                    state.done = 0;
                    state.total = 0;
                    state.active.clear();
                }
                if self.ctx.mode == ResolvedUi::Interactive {
                    self.draw_interactive(&mut state, now);
                }
            }
            UiEvent::WorkAdded { count } => {
                if count == 0 {
                    return;
                }
                let mut state = self.state.lock();
                state.total = state.total.saturating_add(count);
                if self.ctx.mode == ResolvedUi::Interactive {
                    self.draw_interactive(&mut state, now);
                }
            }
            UiEvent::WorkItemStarted {
                owner,
                idx,
                category,
                identifier,
            } => {
                let mut state = self.state.lock();
                state
                    .active
                    .insert((owner, idx), (category, identifier, now));
                if self.ctx.mode == ResolvedUi::Interactive {
                    self.draw_interactive(&mut state, now);
                }
            }
            UiEvent::WorkItemFinished { owner, idx, failed } => {
                let mut state = self.state.lock();
                state.active.remove(&(owner, idx));
                if !failed {
                    state.done = state.done.saturating_add(1);
                    state.total = state.total.max(state.done);
                }
                if self.ctx.mode == ResolvedUi::Interactive {
                    self.draw_interactive(&mut state, now);
                }
            }
            UiEvent::ActionFailed { failure } => {
                self.report_immediate_error(|| format_action_failure(&failure, self.ctx, None));
            }
            UiEvent::ErrorMessage { message } => {
                self.report_immediate_error(|| format!("error: {message}"));
            }
        }
    }

    /// Triggers a timer redraw or CI milestone check using caller-supplied `now`.
    pub fn tick_at(&self, now: Instant) {
        if self.ctx.mode == ResolvedUi::Interactive {
            let mut state = self.state.lock();
            self.draw_interactive(&mut state, now);
            return;
        }
        if self.ctx.mode == ResolvedUi::Ci {
            let mut state = self.state.lock();
            if self.error_reported() {
                return;
            }
            let elapsed = now.duration_since(state.started_at);
            if elapsed < state.next_ci_milestone {
                return;
            }
            while state.next_ci_milestone <= elapsed {
                state.next_ci_milestone += CI_REPEAT_INTERVAL;
            }
            let line = format_ci_milestone(&state, now);
            self.write_raw(&format!("{line}\n"));
        }
    }

    /// Resets transient progress state before retrying a daemon command.
    pub fn reset(&self) {
        let mut state = self.state.lock();
        self.clear_interactive_locked(&mut state);
        *state = RendererState::default();
        self.error_reported.store(false, Ordering::Release);
    }

    /// Erases any active interactive progress lines before final command output prints.
    pub fn finish(&self) {
        if self.ctx.mode != ResolvedUi::Interactive {
            return;
        }
        let mut state = self.state.lock();
        self.clear_interactive_locked(&mut state);
    }

    fn report_immediate_error(&self, build_text: impl FnOnce() -> String) {
        if self.error_reported.swap(true, Ordering::AcqRel) {
            return;
        }
        let mut state = self.state.lock();
        self.clear_interactive_locked(&mut state);
        self.write_raw(&format!("{}\n", build_text()));
    }

    fn draw_interactive(&self, state: &mut RendererState, now: Instant) {
        if self.error_reported() {
            return;
        }
        let last_event = state.last_draw.unwrap_or(state.started_at);
        if now.duration_since(last_event) < INTERACTIVE_INTERVAL {
            return;
        }
        state.last_draw = Some(now);
        let max_cols = self.ctx.term_width.saturating_sub(1).max(1);
        let clear = clear_sequence(state.lines_drawn);
        let (line_one, line_two) = format_interactive_lines(state, now, max_cols);
        let (payload, drawn) = match line_two {
            Some(second) => (format!("{clear}{line_one}\n{second}"), 2),
            None => (format!("{clear}{line_one}"), 1),
        };
        self.write_raw(&payload);
        state.lines_drawn = drawn;
    }

    fn clear_interactive_locked(&self, state: &mut RendererState) {
        if state.lines_drawn == 0 {
            return;
        }
        self.write_raw(clear_sequence(state.lines_drawn));
        state.lines_drawn = 0;
    }

    fn write_raw(&self, chunk: &str) {
        if let Some(sink) = &self.sink {
            sink(chunk);
            return;
        }
        let mut out = stderr().lock();
        let _ = out.write_all(chunk.as_bytes());
        let _ = out.flush();
    }
}

/// Stops the background UI ticker instantaneously via `Condvar` when dropped.
pub struct TickGuard {
    stop: Arc<(Mutex<bool>, Condvar)>,
    handle: Option<JoinHandle<()>>,
}

impl TickGuard {
    fn spawn(renderer: Arc<UiRenderer>) -> Self {
        let stop = Arc::new((Mutex::new(false), Condvar::new()));
        let signal = Arc::clone(&stop);
        let handle = thread::spawn(move || {
            let (lock, condvar) = &*signal;
            let mut stopped = lock.lock();
            while !*stopped {
                let _ = condvar.wait_for(&mut stopped, INTERACTIVE_INTERVAL);
                if *stopped {
                    break;
                }
                drop(stopped);
                renderer.tick();
                stopped = lock.lock();
            }
        });
        Self {
            stop,
            handle: Some(handle),
        }
    }
}

impl Drop for TickGuard {
    fn drop(&mut self) {
        let (lock, condvar) = &*self.stop;
        *lock.lock() = true;
        condvar.notify_all();
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

#[derive(Clone)]
enum ReporterInner {
    Renderer(Arc<UiRenderer>),
    Sink(EventSink),
    Disabled,
}

/// Thin cloneable facade routing `UiEvent` values to a local renderer, daemon sink, or no-op.
#[derive(Clone)]
pub struct ProgressReporter {
    inner: ReporterInner,
}

impl ProgressReporter {
    /// Creates a reporter backed by a client-side `UiRenderer`.
    pub fn with_renderer(renderer: Arc<UiRenderer>) -> Self {
        Self {
            inner: ReporterInner::Renderer(renderer),
        }
    }

    /// Creates a reporter forwarding raw `UiEvent` values to `sink` (used by the daemon server).
    pub fn with_sink(sink: EventSink) -> Self {
        Self {
            inner: ReporterInner::Sink(sink),
        }
    }

    /// Creates a silent reporter emitting no live progress or errors.
    pub fn disabled() -> Self {
        Self {
            inner: ReporterInner::Disabled,
        }
    }

    /// Starts a `Condvar`-driven background ticker when rendered interactively or in CI mode.
    pub fn start_ticker(&self) -> Option<TickGuard> {
        let ReporterInner::Renderer(renderer) = &self.inner else {
            return None;
        };
        renderer
            .needs_ticker()
            .then(|| TickGuard::spawn(Arc::clone(renderer)))
    }

    /// Emits a raw `UiEvent` into the active renderer or event sink.
    pub fn emit(&self, event: UiEvent) {
        match &self.inner {
            ReporterInner::Renderer(renderer) => renderer.apply(event),
            ReporterInner::Sink(sink) => sink(event),
            ReporterInner::Disabled => {}
        }
    }

    /// Transitions the active execution phase.
    pub fn set_phase(&self, phase: BuildPhase) {
        if !self.is_enabled() {
            return;
        }
        self.emit(UiEvent::PhaseChanged { phase });
    }

    /// Adds newly discovered work items to the current phase total.
    pub fn add_work(&self, count: usize) {
        if !self.is_enabled() {
            return;
        }
        self.emit(UiEvent::WorkAdded { count });
    }

    /// Records start of an action or test work item.
    pub fn work_item_started(&self, owner: &str, idx: u32, category: &str, identifier: &str) {
        if !self.is_enabled() {
            return;
        }
        self.emit(UiEvent::WorkItemStarted {
            owner: owner.to_string(),
            idx,
            category: category.to_string(),
            identifier: identifier.to_string(),
        });
    }

    /// Records completion of an action or test work item.
    pub fn work_item_finished(
        &self,
        owner: &str,
        idx: u32,
        _category: &str,
        _identifier: &str,
        failed: bool,
    ) {
        if !self.is_enabled() {
            return;
        }
        self.emit(UiEvent::WorkItemFinished {
            owner: owner.to_string(),
            idx,
            failed,
        });
    }

    /// Emits the first action failure or error message while sibling workers finish cleanly.
    pub fn report_error(&self, err: &Error) {
        if !self.is_enabled() {
            return;
        }
        let event = match err.downcast_ref::<ActionFailure>() {
            Some(failure) => UiEvent::ActionFailed {
                failure: failure.clone(),
            },
            None => UiEvent::ErrorMessage {
                message: format!("{err:#}"),
            },
        };
        self.emit(event);
    }

    /// Resets transient renderer state before retrying a daemon command.
    pub fn reset(&self) {
        if let ReporterInner::Renderer(renderer) = &self.inner {
            renderer.reset();
        }
    }

    /// Clears any active interactive status lines before final command output prints.
    pub fn finish(&self) {
        if let ReporterInner::Renderer(renderer) = &self.inner {
            renderer.finish();
        }
    }

    /// Returns true if an immediate failure event was already printed by the renderer.
    pub fn error_reported(&self) -> bool {
        match &self.inner {
            ReporterInner::Renderer(renderer) => renderer.error_reported(),
            ReporterInner::Sink(_) | ReporterInner::Disabled => false,
        }
    }

    fn is_enabled(&self) -> bool {
        match &self.inner {
            ReporterInner::Renderer(renderer) => renderer.needs_ticker(),
            ReporterInner::Sink(_) => true,
            ReporterInner::Disabled => false,
        }
    }
}

fn clear_sequence(lines_drawn: u8) -> &'static str {
    if lines_drawn >= 2 {
        "\x1b[1A\r\x1b[J"
    } else if lines_drawn == 1 {
        "\r\x1b[J"
    } else {
        ""
    }
}

fn format_interactive_lines(
    state: &RendererState,
    now: Instant,
    max_cols: usize,
) -> (String, Option<String>) {
    let elapsed_secs = now.duration_since(state.started_at).as_secs();
    let phase = state.phase.as_str();
    let active_count = state.active.len();
    let header =
        if matches!(state.phase, BuildPhase::Building | BuildPhase::Testing) && state.total > 0 {
            format!(
                "[{}/{}] {phase} ({elapsed_secs}s, {active_count} running)",
                state.done, state.total
            )
        } else {
            format!("{phase} ({elapsed_secs}s)")
        };
    let line_one = truncate_visible(&header, max_cols);
    let line_two = state
        .active
        .values()
        .min_by_key(|(_, _, started)| *started)
        .map(|(category, identifier, started)| {
            let item_secs = now.duration_since(*started).as_secs();
            truncate_visible(
                &format!("  {category} {identifier} ({item_secs}s)"),
                max_cols,
            )
        });
    (line_one, line_two)
}

fn format_ci_milestone(state: &RendererState, now: Instant) -> String {
    let clock = format_elapsed_clock(now.duration_since(state.started_at));
    let phase = state.phase.as_str();
    if !matches!(state.phase, BuildPhase::Building | BuildPhase::Testing) || state.total == 0 {
        return format!("[{clock}] {phase}");
    }
    let active_count = state.active.len();
    let slowest = state
        .active
        .values()
        .min_by_key(|(_, _, started)| *started)
        .map(|(category, identifier, started)| {
            let item_secs = now.duration_since(*started).as_secs();
            format!("; slowest: {category} {identifier} {item_secs}s")
        })
        .unwrap_or_default();
    format!(
        "[{clock}] {phase} [{}/{}] ({active_count} running{slowest})",
        state.done, state.total
    )
}
