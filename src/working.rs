//! All working indicators share a one-second grid and one wake per visible window.
//! Keep the text readable in both phases. No intermediate animation frames: the dots
//! move one place per step.
use gpui_kit::component::{ActiveTheme as _, Sizable, Size};
use gpui_kit::{
    App, AppContext, Entity, Global, Hsla, IntoElement, ParentElement as _, Pixels, RenderOnce, Styled as _, Task,
    Window, WindowId, div, px,
};
use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

const STEPS_PER_SECOND: u32 = 1;
/// The shared clock, and each window's next wake-up.
struct Wake {
    at: Instant,
    _task: Task<()>,
    signal: Entity<()>,
}

struct Beat {
    epoch: Instant,
    wakes: HashMap<WindowId, Wake>,
}

impl Global for Beat {}

impl Default for Beat {
    fn default() -> Self {
        Self { epoch: Instant::now(), wakes: HashMap::new() }
    }
}

#[derive(Clone, Copy)]
pub enum Cadence {
    Blink,
    Seconds,
    Sidebar,
}

/// Return the step index on the shared grid, even for a seconds-only label.
fn step(since: Duration, cadence: Cadence) -> (u64, Duration) {
    let every = Duration::from_secs(1) / STEPS_PER_SECOND;
    let n = (since.as_nanos() / every.as_nanos()) as u64;
    let interval = match cadence {
        Cadence::Blink => every,
        Cadence::Seconds => Duration::from_secs(1),
        Cadence::Sidebar => Duration::from_secs(SIDEBAR_SECONDS),
    };
    let remainder = (since.as_nanos() % interval.as_nanos()) as u64;
    (n, interval - Duration::from_nanos(remainder))
}

/// Share the earliest requested wake in this window. A separate signal
/// schedules the draw without invalidating every cached view or notifying
/// observers of transcript changes. Hidden windows stop rearming it.
fn tick(window: &mut Window, cx: &mut App, cadence: Cadence) -> u64 {
    let now = cx.try_global::<crate::caret::Clock>().and_then(|c| c.now).unwrap_or_else(Instant::now);
    let beat = cx.default_global::<Beat>();
    let (n, wait) = step(now.saturating_duration_since(beat.epoch), cadence);
    let handle = window.window_handle();
    let id = handle.window_id();
    let at = now + wait;
    let signal = if let Some(wake) = beat.wakes.get(&id) {
        let signal = wake.signal.clone();
        let pending = now < wake.at && wake.at <= at;
        signal.read(cx);
        if pending {
            return n;
        }
        signal
    } else {
        let signal = cx.new(|_| ());
        signal.read(cx);
        signal
    };
    let entity = signal.entity_id();
    let task = cx.spawn(async move |cx| {
        cx.background_executor().timer(wait).await;
        let _ = handle.update(cx, |_, _, cx| cx.notify(entity));
    });
    cx.global_mut::<Beat>().wakes.insert(id, Wake { at, _task: task, signal });
    n
}

/// Reduced motion keeps a fixed accent. The elapsed-time label can still update.
pub fn phase(window: &mut Window, cx: &mut App, elapsed: bool) -> u64 {
    if static_activity(cx) {
        if elapsed {
            tick(window, cx, Cadence::Seconds);
        }
        return 0;
    }
    tick(window, cx, Cadence::Blink)
}

fn static_activity(cx: &App) -> bool {
    cx.reduce_motion() || std::env::var_os("TJ_STATIC_ACTIVITY").is_some()
}

const SIDEBAR_SECONDS: u64 = 2;

/// A completed session only needs a redraw when its label changes.
pub fn sidebar_phase(window: &mut Window, cx: &mut App) -> u64 {
    if static_activity(cx) { 0 } else { tick(window, cx, Cadence::Sidebar) }
}

/// Hold each sidebar label for two seconds on the shared activity clock.
pub fn show_checkout(step: u64) -> bool {
    !(step / (SIDEBAR_SECONDS * u64::from(STEPS_PER_SECOND))).is_multiple_of(2)
}

/// Pulse between the accent and the accent at half strength, so a dark theme never
/// flashes the foreground colour.
pub fn color(step: u64, accent: Hsla) -> Hsla {
    if step.is_multiple_of(2) { accent } else { dim(accent) }
}

/// The accent's off beat.
pub fn dim(accent: Hsla) -> Hsla {
    Hsla { a: accent.a * 0.5, ..accent }
}

/// What the agent is doing while `name` runs, in a word or two, with no detail after it. The same tools from Claude,
/// Codex and Antigravity land on one word, since the ACP agents' calls are mapped to
/// Claude's names when they arrive.
pub fn tool_status(name: &str) -> String {
    let word = match name {
        "Bash" | "exec_command" | "BashOutput" => "Running",
        "KillShell" | "KillBash" | "TaskStop" => "Stopping",
        "Read" | "NotebookRead" => "Reading",
        "Edit" | "MultiEdit" | "Write" | "NotebookEdit" => "Editing",
        "Grep" | "Glob" | "LS" | "LSP" => "Searching",
        "WebSearch" => "Searching Web",
        "WebFetch" => "Browsing",
        "Agent" | "Task" => "Delegating",
        "Workflow" => "Orchestrating",
        "TodoWrite" | "EnterPlanMode" | "ExitPlanMode" | "update_plan" => "Planning",
        "ReportFindings" | "Guardian Review" => "Reviewing",
        "Skill" => "Loading skill",
        "ToolSearch" => "Loading tools",
        "Monitor" => "Monitoring",
        "ScheduleWakeup" | "CronCreate" => "Scheduling",
        "SendMessage" => "Messaging",
        "AskUserQuestion" => "Asking",
        _ => {
            let Some(rest) = name.strip_prefix("mcp__") else { return "Working".into() };
            let server = rest.split_once("__").map_or(rest, |(server, _)| server);
            let server = server.strip_prefix("claude_ai_").unwrap_or(server).replace('_', " ");
            return format!("Using {server}");
        }
    };
    word.into()
}

/// Three dots in the muted text colour; each step the next one is the big one.
#[derive(IntoElement)]
pub struct ActivityDot {
    size: Size,
}

impl ActivityDot {
    #[allow(clippy::new_without_default)]
    pub fn new() -> Self {
        Self { size: Size::Medium }
    }
}

impl Sizable for ActivityDot {
    fn with_size(mut self, size: impl Into<Size>) -> Self {
        self.size = size.into();
        self
    }
}

/// Which of the three dots is big at `step`.
pub fn big_dot(step: u64) -> usize {
    (step % 3) as usize
}

impl RenderOnce for ActivityDot {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let lit = big_dot(phase(window, cx, false));
        let color = cx.theme().muted_foreground;
        let height: Pixels = match self.size {
            Size::Size(px) => px,
            Size::XSmall => px(12.),
            Size::Small => px(14.),
            Size::Medium => px(16.),
            Size::Large => px(24.),
        };
        let (small, big) = (height * 0.25, height * 0.42);
        // Each dot sits in a cell as wide as the big one, so nothing shifts as it moves.
        let dots = (0..3).map(move |i| {
            let dot = div().rounded_full().bg(color).size(if i == lit { big } else { small });
            div().flex_none().size(big).flex().items_center().justify_center().child(dot)
        });
        div().flex_none().h(height).flex().items_center().gap(small * 0.5).children(dots)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn indicators_switch_together_once_a_second() {
        let accent = gpui_kit::hsla(0.6, 1., 0.5, 1.);
        let half = gpui_kit::hsla(0.6, 1., 0.5, 0.5);
        for (ms, expected) in [(0, accent), (999, accent), (1000, half), (1999, half), (2000, accent), (3500, half)] {
            let (n, _) = step(Duration::from_millis(ms), Cadence::Blink);
            assert_eq!(color(n, accent), expected);
        }
    }

    #[test]
    fn the_big_dot_steps_left_to_right() {
        let order: Vec<usize> = (0..6).map(big_dot).collect();
        assert_eq!(order, [0, 1, 2, 0, 1, 2]);
    }

    #[test]
    fn elapsed_labels_wake_on_second_boundaries() {
        let t = Duration::from_millis(1250);
        let (n, delay) = step(t, Cadence::Seconds);
        assert_eq!(n, step(t, Cadence::Blink).0);
        assert_eq!(delay, Duration::from_millis(750));
        assert_eq!(step(Duration::from_secs(1), Cadence::Seconds).1, Duration::from_secs(1));
    }

    #[test]
    fn sidebar_labels_change_every_two_seconds() {
        for ms in [0, 500, 1000, 1500, 1999, 2000, 2500, 3000, 3500, 3999, 4000] {
            let (phase, _) = step(Duration::from_millis(ms), Cadence::Blink);
            let (sidebar, wait) = step(Duration::from_millis(ms), Cadence::Sidebar);
            assert_eq!(sidebar, phase);
            assert_eq!(wait, Duration::from_millis(2000 - ms % 2000));
            assert_eq!(super::show_checkout(phase), (2000..4000).contains(&ms));
        }
    }

    #[test]
    fn steps_wake_on_a_grid() {
        let every = Duration::from_secs(1) / STEPS_PER_SECOND;
        assert_eq!(step(every * 3 + Duration::from_millis(5), Cadence::Blink), (3, every - Duration::from_millis(5)));
        assert_eq!(step(every * 3, Cadence::Blink), (3, every));
        assert_eq!(step(Duration::ZERO, Cadence::Blink), (0, every));
    }

    #[test]
    fn every_agent_tool_has_a_plain_status() {
        for (name, word) in [
            ("Bash", "Running"),
            ("exec_command", "Running"),
            ("Read", "Reading"),
            ("Write", "Editing"),
            ("Glob", "Searching"),
            ("WebFetch", "Browsing"),
            ("Agent", "Delegating"),
            ("Guardian Review", "Reviewing"),
            ("TodoWrite", "Planning"),
            ("mcp__claude_ai_Google_Drive__search_files", "Using Google Drive"),
            ("mcp__tj__note_add", "Using tj"),
            ("SomethingNew", "Working"),
        ] {
            assert_eq!(tool_status(name), word, "{name}");
        }
    }
}
