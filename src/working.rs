//! All working indicators share a half-second grid and one wake per visible window.
//! Keep the text readable in both phases. No intermediate animation frames.
use gpui_kit::component::{ActiveTheme as _, Sizable, Size};
use gpui_kit::{
    App, AppContext, Entity, Global, Hsla, IntoElement, ParentElement as _, RenderOnce, Styled as _, Task, Window,
    WindowId, div,
};
use std::{
    collections::HashMap,
    hash::BuildHasher,
    time::{Duration, Instant},
};

const STEPS_PER_SECOND: u32 = 2;
const VERB_STEPS: u64 = 3 * STEPS_PER_SECOND as u64;
/// Claude Code's spinner verbs (its built-in list, as of 2.1.331).
pub const VERBS: &[&str] = &[
    "Accomplishing",
    "Actioning",
    "Actualizing",
    "Architecting",
    "Baking",
    "Beaming",
    "Beboppin'",
    "Befuddling",
    "Billowing",
    "Blanching",
    "Bloviating",
    "Boogieing",
    "Boondoggling",
    "Booping",
    "Bootstrapping",
    "Brewing",
    "Bunning",
    "Burrowing",
    "Calculating",
    "Caramelizing",
    "Cascading",
    "Catapulting",
    "Cerebrating",
    "Channeling",
    "Choreographing",
    "Churning",
    "Clauding",
    "Coalescing",
    "Cogitating",
    "Combobulating",
    "Composing",
    "Computing",
    "Concocting",
    "Considering",
    "Contemplating",
    "Cooking",
    "Crafting",
    "Creating",
    "Crunching",
    "Crystallizing",
    "Cultivating",
    "Deciphering",
    "Deliberating",
    "Determining",
    "Dilly-dallying",
    "Discombobulating",
    "Doing",
    "Doodling",
    "Drizzling",
    "Ebbing",
    "Effecting",
    "Elucidating",
    "Embellishing",
    "Enchanting",
    "Envisioning",
    "Fermenting",
    "Fiddle-faddling",
    "Finagling",
    "Flambéing",
    "Flibbertigibbeting",
    "Flowing",
    "Flummoxing",
    "Fluttering",
    "Forging",
    "Forming",
    "Frolicking",
    "Frosting",
    "Gallivanting",
    "Galloping",
    "Garnishing",
    "Generating",
    "Gesticulating",
    "Germinating",
    "Gitifying",
    "Grooving",
    "Gusting",
    "Harmonizing",
    "Hashing",
    "Hatching",
    "Herding",
    "Honking",
    "Hullaballooing",
    "Hyperspacing",
    "Ideating",
    "Imagining",
    "Improvising",
    "Incubating",
    "Inferring",
    "Infusing",
    "Ionizing",
    "Jitterbugging",
    "Julienning",
    "Kerfuffling",
    "Kneading",
    "Leavening",
    "Levitating",
    "Lollygagging",
    "Manifesting",
    "Marinating",
    "Meandering",
    "Metamorphosing",
    "Misting",
    "Moonwalking",
    "Moseying",
    "Mulling",
    "Mustering",
    "Nebulizing",
    "Nesting",
    "Newspapering",
    "Noodling",
    "Nucleating",
    "Onioning",
    "Orbiting",
    "Orchestrating",
    "Osmosing",
    "Perambulating",
    "Percolating",
    "Perusing",
    "Philosophizing",
    "Photosynthesizing",
    "Polishing",
    "Pollinating",
    "Pondering",
    "Pontificating",
    "Pouncing",
    "Precipitating",
    "Prestidigitating",
    "Processing",
    "Proofing",
    "Propagating",
    "Puttering",
    "Puzzling",
    "Quantumizing",
    "Razzle-dazzling",
    "Razzmatazzing",
    "Recombobulating",
    "Reticulating",
    "Roosting",
    "Ruminating",
    "Sautéing",
    "Scampering",
    "Schlepping",
    "Scurrying",
    "Seasoning",
    "Shenaniganing",
    "Shimmying",
    "Simmering",
    "Skedaddling",
    "Sketching",
    "Slithering",
    "Smooshing",
    "Sock-hopping",
    "Spelunking",
    "Spinning",
    "Sprouting",
    "Stewing",
    "Sublimating",
    "Swirling",
    "Swooping",
    "Symbioting",
    "Synthesizing",
    "Tempering",
    "Thinking",
    "Thundering",
    "Tinkering",
    "Tomfoolering",
    "Topsy-turvying",
    "Transfiguring",
    "Transmogrifying",
    "Transmuting",
    "Twisting",
    "Undulating",
    "Unfurling",
    "Unraveling",
    "Vibing",
    "Waddling",
    "Wandering",
    "Warping",
    "Whatchamacalliting",
    "Whirlpooling",
    "Whirring",
    "Whisking",
    "Wibbling",
    "Working",
    "Wrangling",
    "Zesting",
    "Zigzagging",
];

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

pub fn color(step: u64, accent: Hsla, foreground: Hsla) -> Hsla {
    if step.is_multiple_of(2) { accent } else { foreground }
}

#[derive(IntoElement)]
pub struct ActivityDot {
    size: Size,
    color: Option<Hsla>,
}

impl ActivityDot {
    #[allow(clippy::new_without_default)]
    pub fn new() -> Self {
        Self { size: Size::Medium, color: None }
    }

    pub fn color(mut self, color: Hsla) -> Self {
        self.color = Some(color);
        self
    }
}

impl Sizable for ActivityDot {
    fn with_size(mut self, size: impl Into<Size>) -> Self {
        self.size = size.into();
        self
    }
}

impl RenderOnce for ActivityDot {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let step = phase(window, cx, false);
        let accent = self.color.unwrap_or(cx.theme().primary);
        let dot = div().rounded_full().bg(color(step, accent, cx.theme().foreground));
        let slot = div().flex_none().flex().items_center().justify_center().child(dot.size_2());
        match self.size {
            Size::Size(px) => slot.size(px),
            Size::XSmall => slot.size_3(),
            Size::Small => slot.size_3p5(),
            Size::Medium => slot.size_4(),
            Size::Large => slot.size_6(),
        }
    }
}

/// A random seed for a turn's verbs.
pub fn seed() -> u64 {
    std::collections::hash_map::RandomState::new().hash_one(Instant::now())
}

/// The spinner verb `steps` into a turn whose verbs come from `seed`: a new one every
/// [`VERB_STEPS`]. The seed picks a start and a stride through the list that shares no factor
/// with its length, so every verb shows once before any repeats.
pub fn verb(seed: u64, steps: u64) -> &'static str {
    let len = VERBS.len() as u64;
    let slot = steps / VERB_STEPS;
    let start = seed % len;
    let mut stride = 1 + (seed / len) % (len - 1);
    while gcd(stride, len) != 1 {
        stride = stride % (len - 1) + 1;
    }
    VERBS[((start + slot % len * stride) % len) as usize]
}

fn gcd(a: u64, b: u64) -> u64 {
    if b == 0 { a } else { gcd(b, a % b) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn indicators_switch_together_twice_a_second() {
        let accent = gpui_kit::hsla(0.6, 1., 0.5, 1.);
        let fg = gpui_kit::hsla(0., 0., 1., 1.);
        for (ms, expected) in [(0, accent), (499, accent), (500, fg), (999, fg), (1000, accent), (1750, fg)] {
            let (n, _) = step(Duration::from_millis(ms), Cadence::Blink);
            assert_eq!(color(n, accent, fg), expected);
        }
        assert_eq!(VERB_STEPS, 6);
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
    fn verbs_hold_then_change_without_repeating() {
        for seed in [0, 1, 42, 187, 188, u64::MAX, super::seed()] {
            assert_eq!(verb(seed, 0), verb(seed, VERB_STEPS - 1), "one verb for its whole slot");
            let shown: std::collections::HashSet<_> =
                (0..VERBS.len() as u64).map(|slot| verb(seed, slot * VERB_STEPS)).collect();
            assert_eq!(shown.len(), VERBS.len(), "seed {seed}: every verb once before any repeats");
        }
        assert!(VERBS.iter().all(|v| !v.is_empty() && !v.ends_with('…')));
    }
}
