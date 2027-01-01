//! Clawd, Claude's pixel crab, acting out what a Claude session is up to: at a laptop while it
//! works, on the run while something is left going in the background, asking with a hand up,
//! cheering when it's done, and out cold when it stopped on a problem.
//!
//! Each frame is 16 by 16 characters, one per pixel, so a pose is edited here as text:
//! `o` Clawd, `x` its eyes, `l` the laptop and other props, `a` the state's colour.

use std::{
    collections::HashMap,
    sync::{Arc, LazyLock, Mutex},
};

use gpui_kit::{Hsla, Image, ImageFormat};

/// Pixels along each side of a frame.
const GRID: usize = 16;
/// How big a frame's pixel is in its SVG, which gpui rasterizes in a 32 px box.
const SCALE: usize = 2;
/// The size Clawd is shown at, bigger than the other agents' marks so the props can be made out.
pub const SIZE: f32 = 20.;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Pose {
    /// Nothing going on and nothing new.
    Idle,
    Working,
    /// The turn is over, but a shell or subagent it started is still going.
    Background,
    Asking,
    Done,
    Stopped,
}

type Frame = [&'static str; GRID];

const IDLE: Frame = [
    "................",
    "................",
    "................",
    "................",
    "..oooooooooooo..",
    "..oooooooooooo..",
    "..ooxooooooxoo..",
    "ooooxooooooxoooo",
    "oooooooooooooooo",
    "..oooooooooooo..",
    "..oooooooooooo..",
    "...o.o....o.o...",
    "...o.o....o.o...",
    "................",
    "................",
    "................",
];

/// One arm up, then the other.
const WORKING: [Frame; 2] = [
    [
        "................",
        "..oooooooooooo..",
        "..oooooooooooo..",
        "..oooooooooooo..",
        "..ooxooooooxoo..",
        "..ooxooooooxoo..",
        "oooooooooooooo..",
        "oooooooooooooo..",
        "...llllllllll...",
        "...llllllllllooo",
        "...lllloollllooo",
        "...llllllllll...",
        "...llllllllll...",
        ".llllllllllllll.",
        "................",
        "................",
    ],
    [
        "................",
        "..oooooooooooo..",
        "..oooooooooooo..",
        "..oooooooooooo..",
        "..ooxooooooxoo..",
        "..ooxooooooxoo..",
        "..oooooooooooooo",
        "..oooooooooooooo",
        "...llllllllll...",
        "ooollllllllll...",
        "ooolllloollll...",
        "...llllllllll...",
        "...llllllllll...",
        ".llllllllllllll.",
        "................",
        "................",
    ],
];

/// Off to the right: legs apart, then together with the body down a pixel.
const BACKGROUND: [Frame; 2] = [
    [
        "................",
        "................",
        "................",
        ".....ooooooooooo",
        "lll..ooooooooooo",
        ".....oooooxoooxo",
        ".....oooooxoooxo",
        ".ll.oooooooooooo",
        "....oooooooooooo",
        "lll..ooooooooooo",
        ".....ooooooooooo",
        ".....oo......oo.",
        "....oo........oo",
        "................",
        "................",
        "................",
    ],
    [
        "................",
        "................",
        "................",
        "................",
        ".....ooooooooooo",
        ".ll..ooooooooooo",
        ".....oooooxoooxo",
        ".....oooooxoooxo",
        "lll.oooooooooooo",
        "....oooooooooooo",
        ".ll..ooooooooooo",
        ".....ooooooooooo",
        ".......oo..oo...",
        ".......oo..oo...",
        "................",
        "................",
    ],
];

const ASKING: Frame = [
    "..........aaaa..",
    ".........aa..aa.",
    "............aa..",
    "...........aa...",
    "................",
    "oo.........aa...",
    "oo..............",
    "oooooooooooooo..",
    "..oooooooooooo..",
    "..ooxooooooxoo..",
    "..ooxooooooxoooo",
    "..oooooooooooooo",
    "..oooooooooooo..",
    "..oooooooooooo..",
    "...o.o....o.o...",
    "...o.o....o.o...",
];

const DONE: Frame = [
    "...........aa...",
    "..........aa....",
    "....aa...aa.....",
    ".....aa.aa......",
    "......aaa.......",
    "oo............oo",
    "oo............oo",
    "oooooooooooooooo",
    "..oooooooooooo..",
    "..ooxooooooxoo..",
    "..oxoxooooxoxo..",
    "..oooooooooooo..",
    "..oooooooooooo..",
    "..oooooooooooo..",
    "...o.o....o.o...",
    "...o.o....o.o...",
];

const STOPPED: Frame = [
    ".......aa.......",
    ".......aa.......",
    ".......aa.......",
    "................",
    ".......aa.......",
    "................",
    "..oooooooooooo..",
    "..oooooooooooo..",
    "..oxoxooooxoxo..",
    "..ooxooooooxoo..",
    "..oxoxooooxoxo..",
    "..oooooooooooo..",
    "oooooooooooooooo",
    "oooooooooooooooo",
    "...o.o....o.o...",
    "................",
];

impl Pose {
    #[cfg(test)]
    const ALL: [Pose; 6] = [Pose::Idle, Pose::Working, Pose::Background, Pose::Asking, Pose::Done, Pose::Stopped];

    /// Whether it moves: only while something is going on, so a session left waiting doesn't
    /// keep the window drawing.
    pub fn moves(self) -> bool {
        matches!(self, Pose::Working | Pose::Background)
    }

    /// The tooltip's word on it.
    pub fn label(self) -> &'static str {
        match self {
            Pose::Idle => "Claude",
            Pose::Working => "Claude is working",
            Pose::Background => "Claude left something running in the background",
            Pose::Asking => "Claude is waiting for you",
            Pose::Done => "Claude is done",
            Pose::Stopped => "Claude stopped on a problem",
        }
    }

    fn frame(self, step: u64) -> &'static Frame {
        let beat = (step % 2) as usize;
        match self {
            Pose::Idle => &IDLE,
            Pose::Working => &WORKING[beat],
            Pose::Background => &BACKGROUND[beat],
            Pose::Asking => &ASKING,
            Pose::Done => &DONE,
            Pose::Stopped => &STOPPED,
        }
    }
}

/// The frame as an SVG, a rectangle for each run of one colour along a row.
fn svg(frame: &Frame, accent: &str) -> String {
    let side = GRID * SCALE;
    let mut out = format!(
        r#"<svg xmlns="http://www.w3.org/2000/svg" width="{side}" height="{side}" viewBox="0 0 {GRID} {GRID}" shape-rendering="crispEdges">"#
    );
    for (y, row) in frame.iter().enumerate() {
        let mut x = 0;
        for run in row.as_bytes().chunk_by(|a, b| a == b) {
            let fill = match run[0] {
                b'o' => Some("#d97757"),
                b'x' => Some("#1f1e1d"),
                b'l' => Some("#8b93a1"),
                b'a' => Some(accent),
                _ => None,
            };
            if let Some(fill) = fill {
                out += &format!(r#"<rect x="{x}" y="{y}" width="{}" height="1" fill="{fill}"/>"#, run.len());
            }
            x += run.len();
        }
    }
    out + "</svg>"
}

/// Frames built so far, by pose, beat and `#rrggbb` accent.
type Cache = Mutex<HashMap<(Pose, u64, String), Arc<Image>>>;

/// Clawd in `pose` at `step` of the shared clock, with its `?`, `✓` or `!` in `accent`. Built
/// once each, so gpui keeps the rasterized copy.
pub fn icon(pose: Pose, step: u64, accent: Hsla) -> Arc<Image> {
    static CACHE: LazyLock<Cache> = LazyLock::new(Default::default);
    let accent = crate::agent_icon::hex(accent);
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    cache
        .entry((pose, step % 2, accent))
        .or_insert_with_key(|(pose, beat, accent)| {
            Arc::new(Image::from_bytes(ImageFormat::Svg, svg(pose.frame(*beat), accent).into_bytes()))
        })
        .clone()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_frame_is_square_and_draws_its_own_picture() {
        let mut seen = std::collections::HashSet::new();
        for pose in Pose::ALL {
            for step in 0..if pose.moves() { 2 } else { 1 } {
                let frame = pose.frame(step);
                for row in frame {
                    assert_eq!(row.len(), GRID, "{pose:?} {step}: {row}");
                    assert!(row.chars().all(|c| ".oxla".contains(c)), "{pose:?} {step}: {row}");
                }
                let svg = svg(frame, "#123456");
                let tree = resvg::usvg::Tree::from_str(&svg, &Default::default()).unwrap();
                assert!(tree.size().width() <= 32. && tree.size().height() <= 32.);
                assert!(seen.insert(svg), "{pose:?} {step} looks like another");
                if let Some(dir) = std::env::var_os("TJ_RENDER_DIR") {
                    let mut pixmap = resvg::tiny_skia::Pixmap::new(32, 32).unwrap();
                    resvg::render(&tree, Default::default(), &mut pixmap.as_mut());
                    pixmap.save_png(std::path::Path::new(&dir).join(format!("{pose:?}-{step}.png"))).unwrap();
                }
            }
        }
    }

    #[test]
    fn a_still_pose_is_the_same_on_every_beat() {
        for pose in Pose::ALL {
            assert_eq!(pose.frame(0) != pose.frame(1), pose.moves(), "{pose:?}");
            assert_eq!(pose.frame(1), pose.frame(3));
        }
    }

    /// The Android app draws Clawd itself, from its own copy of the frames.
    #[test]
    fn the_android_app_has_the_same_frames() {
        let app = include_str!("../android/src/main/java/dev/turbinebmw/tj/Clawd.kt");
        let is_row = |l: &&str| l.len() == GRID && l.chars().all(|c| ".oxla".contains(c));
        let theirs: Vec<&str> = app.lines().map(str::trim).filter(is_row).collect();
        let beats = |pose: Pose| if pose.moves() { 2 } else { 1 };
        let ours = Pose::ALL.into_iter().flat_map(|pose| (0..beats(pose)).flat_map(move |step| *pose.frame(step)));
        assert_eq!(theirs, ours.collect::<Vec<_>>());
    }
}
