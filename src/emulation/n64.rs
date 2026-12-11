//! Embedded AruanNEX Nintendo 64 core — N64 games run in-process, the
//! N64 section's built-in handler. Same session surface as the other
//! embedded cores: frames land in a CPU-side `wgc::FrameSlot`, audio in
//! the shared cpal queue. Input differs: the N64 pad has an analog
//! stick, so the UI side builds the whole `Pad` (buttons + stick) from
//! the keyboard and the gamepad's sticks (`pad_from`) and hands it over
//! packed in one atomic word.
//!
//! A ROM the core refuses is "not ours": with no pinned N64 default the
//! launch falls back to RetroArch.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use aruannex::n64::{self, Accessory, Inputs, N64, Pad, SaveType, button};
use aruanpsx::buttons as b;

use crate::emulation::psx::{self, AudioQueue, StateReq};
use crate::emulation::{wgc, xenia};

/// Full stick deflection in the controller's units (a real stick
/// reports about ±80 at the gate).
const STICK_MAX: f32 = 80.0;
/// Highest internal resolution the menu offers (the core goes to 8x,
/// but past 4x the extra detail costs more than it shows at 1080p-4K).
pub const MAX_UPSCALE: u32 = 4;
/// `set_upscale(AUTO)`: the worker picks the scale from its own load.
pub const AUTO: u32 = 0;
/// Radial dead zone of a host stick, as a fraction of full travel.
const DEAD_ZONE: f32 = 0.12;
/// A host right stick past this presses the matching C button.
const C_THRESHOLD: f32 = 0.5;

/// Port 1 accessory choices — the per-game `.meta` `n64_accessory` and
/// the section default `RenderOpts::n64_accessory`.
pub const ACC_AUTO: u8 = 0;
pub const ACC_PAK: u8 = 1;
pub const ACC_RUMBLE: u8 = 2;
pub const ACC_NONE: u8 = 3;

/// The choice in effect: the game's own wins over the section default.
pub fn accessory_choice(game: Option<u8>, section: u8) -> u8 {
    match game {
        Some(c) if c <= ACC_NONE => c,
        _ => section.min(ACC_NONE),
    }
}

/// What goes into port 1 for a choice. Auto = the Rumble Pak, except
/// for games whose saves live on the Controller Pak: a cartridge without
/// a save chip, or a pak that already holds notes (the game, or an
/// imported `.pak`, put saves there — Mario Kart ghosts, say).
pub fn resolve_accessory(choice: u8, save: SaveType, pak_in_use: bool) -> Accessory {
    match choice {
        ACC_PAK => Accessory::ControllerPak,
        ACC_RUMBLE => Accessory::RumblePak,
        ACC_NONE => Accessory::None,
        _ if save == SaveType::None || pak_in_use => Accessory::ControllerPak,
        _ => Accessory::RumblePak,
    }
}

/// Frames the motor's duty is averaged over (~67 ms): games drive the
/// motor with on/off patterns, often a frame or two each; the average
/// is the strength they mean.
const RUMBLE_WINDOW: usize = 4;

/// The motor's duty over the last `RUMBLE_WINDOW` frames.
#[derive(Default)]
pub struct RumbleMeter {
    hist: [f32; RUMBLE_WINDOW],
    at: usize,
}

impl RumbleMeter {
    pub fn push(&mut self, duty: f32) -> f32 {
        self.hist[self.at] = duty.clamp(0.0, 1.0);
        self.at = (self.at + 1) % RUMBLE_WINDOW;
        self.level()
    }

    pub fn level(&self) -> f32 {
        self.hist.iter().sum::<f32>() / RUMBLE_WINDOW as f32
    }

    pub fn clear(&mut self) {
        *self = Self::default();
    }
}

/// Gamepad vibration (0..1) for a motor level: off below a trace, else
/// a floor (a pad motor barely spins at low power, while the Rumble
/// Pak's is felt at any duty) plus the rest in proportion, scaled by the
/// user's strength. Off when vibration is disabled or the game can't be
/// felt (`live` = playing: focused, not paused, view up).
pub fn rumble_strength(level: f32, enabled: bool, strength: f32, live: bool) -> f32 {
    if !enabled || !live || !(level >= 0.01) {
        return 0.0;
    }
    ((0.3 + 0.7 * level.min(1.0)) * strength.clamp(0.0, 1.0)).min(1.0)
}

/// Port 1's accessory between the UI and the worker.
#[derive(Default)]
struct PakShared {
    /// `ACC_*` the user picked (applied live by the worker).
    choice: AtomicU8,
    /// `Accessory::code` of what is plugged in now.
    plugged: AtomicU8,
    /// Motor level (`RumbleMeter`, f32 bits); 0 while paused or stopped.
    rumble: AtomicU32,
}

/// Auto internal resolution: picks the highest scale the host keeps up
/// with. It judges by OUTCOME — the emulation falling behind the wall
/// clock — not by frame time alone, which misleads both ways: the
/// upscaled drawing runs on helper threads (DKR at 4x: frames looked fine
/// while it fell behind), and a game's own slow stretches (Conker loading
/// data: bursts of 17-40 ms frames at ANY scale) look like overload while
/// the pacer simply catches them up. Every step down is verified and
/// undone if it didn't help; steps up only with clear predicted headroom.
pub struct AutoScale {
    scale: u32,
    /// Smoothed work time as a fraction of the frame budget, and a fast
    /// average of the same (hitch frames left out of both).
    load: f64,
    fast: f64,
    /// Consecutive frames over / under the thresholds.
    hot: u32,
    cool: u32,
    /// Share of frames the pacer skipped, over ~2 s and over ~1/4 s.
    skip: f64,
    skip_fast: f64,
    /// The previous frame's lag, and frames in a row it grew.
    last_lag: Duration,
    rising: u32,
    /// Frames until an overload may step down again after a change.
    grace: u32,
    /// Frames to wait before any change after the last one.
    settle: u32,
    /// A scale that overloaded, and frames until it may be tried again.
    ceiling: Option<(u32, u32)>,
    /// The load last measured at each scale (NaN = never there), and how
    /// often each scale overloaded (its hold doubles each time).
    seen: [f64; MAX_UPSCALE as usize + 1],
    fails: [u32; MAX_UPSCALE as usize + 1],
    /// The step down being verified, if any.
    probe: Option<Probe>,
    /// Step downs in a row that didn't help, and frames left during which
    /// overloads are tolerated (they proved not to depend on the scale).
    futile: u32,
    tolerant: u32,
    /// Share of the frame's work that grows with the pixel count (1 =
    /// all of it: the N64's upscaled drawing on the CPU). A renderer on
    /// the host GPU (the 3DS) draws at any scale for nearly the same CPU
    /// time: only its read-back and the composition grow.
    share: f64,
    /// Climb only while the next scale's predicted load stays under this
    /// (`TARGET` for the pixel-bound model).
    target: f64,
}

/// A step down under verification: did lowering the scale cut the
/// skipped frames, or at least the load? Conker's heavy scenes cost the
/// same at 1x as at 4x (the game's own work): stepping down for them only
/// blurred the picture.
struct Probe {
    /// The scale stepped down from.
    from: u32,
    /// Load and share of frames skipped when the step was taken.
    before: f64,
    skip_before: f64,
    /// Frames left, and the load and skipped frames measured since the
    /// grace ended.
    left: u32,
    sum: f64,
    skipped: u32,
    n: u32,
}

impl AutoScale {
    /// Over this share of the budget for HOT_FRAMES the scale goes down …
    const HIGH: f64 = 0.85;
    /// … and it goes up only when the load PREDICTED at the next scale
    /// stays under this. The next scale draws ((n+1)/n)^2 more pixels
    /// (x4 from 1x, x2.25 from 2x): a flat "under 40%" climbed 2x→3x at
    /// 35% into ~80%, overloaded on a busy host and fell back — each try
    /// cost an audible audio gap (Banjo-Kazooie stutter).
    const TARGET: f64 = 0.55;
    /// Share of frames skipped (over ~2 s) that steps down: past it the
    /// stutter shows. A skipped frame always means catching up after slow
    /// frames — while it is too slow every frame is shown and the lag
    /// grows instead (see LAG_FRAMES). Conker at 4x in its heavy scene
    /// skips ~23%; one loading burst every few seconds ~3%; at 3x it
    /// holds 60 fps.
    const SKIP_MAX: f64 = 0.10;
    /// More than this many frames behind the wall clock, and still
    /// growing for RISING_FRAMES in a row, steps down at once: half the
    /// audio backlog is gone (DKR's attract demo cutting to a race at
    /// 4x). The run is longer than a game's own bursts (Conker: 6-8 slow
    /// frames while loading), which the backlog covers at any scale.
    const LAG_FRAMES: f64 = 3.0;
    const RISING_FRAMES: u32 = 10;
    /// Frames after a change before an overload may step down again:
    /// the lag of the scene that triggered it is still being caught up,
    /// and one cut stepped 4x straight to 2x without it.
    const GRACE_FRAMES: u32 = 30;
    const HOT_FRAMES: u32 = 20;
    const COOL_FRAMES: u32 = 180;
    const SETTLE_FRAMES: u32 = 90;
    /// How long a scale that overloaded stays blocked the first time.
    /// Short: a game's heavy scene passes (Conker sat at 1x for 30 s
    /// after one). Each further overload of the same scale doubles it,
    /// up to 8x (see `fails`).
    const CEILING_FRAMES: u32 = 60 * 10;
    /// How long a step down is verified, and the least it measures
    /// (after the grace) before judging: a verdict taken 10 frames in
    /// judged the very loading burst that triggered the step.
    const PROBE_FRAMES: u32 = 180;
    const PROBE_MIN: u32 = 60;
    /// A step down helped if the share of skipped frames fell under this
    /// share of what it was …
    const SKIP_HELPED: f64 = 0.5;
    /// … or if the load fell by at least this share of what the step
    /// saves when the cost is all drawing (1 - (to/from)^2: 44% from 4x,
    /// 56% from 3x, 75% from 2x). Conker's heavy scene fell 6% from 3x to
    /// 2x — a flat "fell under 95%" read that as help and went on to 1x.
    const HELPED_SHARE: f64 = 0.3;
    /// The least relative load drop that counts as help (below every
    /// share-1 threshold: 0.13 from 4x).
    const HELPED_MIN: f64 = 0.1;
    /// Frames over this many budgets are hitches (see `frame`).
    const HITCH: f64 = 2.0;
    /// Overloads ignored after a futile step (doubling per futile step
    /// in a row, up to 8x).
    const TOLERANT_FRAMES: u32 = 600;

    pub fn new(start: u32) -> Self {
        Self::with_cost(start, 1.0, Self::TARGET)
    }

    /// Auto for a core whose work grows with the pixel count only by
    /// `share` (see the field): the predicted cost of the next scale is
    /// `load * (1 - share + share * pixel ratio)`, and it climbs while
    /// that stays under `target`.
    pub fn with_cost(start: u32, share: f64, target: f64) -> Self {
        AutoScale {
            scale: start.clamp(1, MAX_UPSCALE),
            load: 0.5,
            fast: 0.5,
            hot: 0,
            cool: 0,
            skip: 0.0,
            skip_fast: 0.0,
            last_lag: Duration::ZERO,
            rising: 0,
            grace: 0,
            settle: Self::SETTLE_FRAMES,
            ceiling: None,
            seen: [f64::NAN; MAX_UPSCALE as usize + 1],
            fails: [0; MAX_UPSCALE as usize + 1],
            probe: None,
            futile: 0,
            tolerant: 0,
            share: share.clamp(0.0, 1.0),
            target: target.clamp(0.1, Self::HIGH),
        }
    }

    /// The work at a scale `pixels` times the current one's pixel count.
    fn grown(&self, pixels: f64) -> f64 {
        1.0 - self.share + self.share * pixels
    }

    pub fn scale(&self) -> u32 {
        self.scale
    }

    /// The smoothed work time over the frame budget (diagnostics).
    pub fn load(&self) -> f64 {
        self.load
    }

    /// Did the step down from `p.from` lower the load (now `after`) by a
    /// real share of what a scale-bound cost would have saved?
    fn helped(&self, p: &Probe, after: f64) -> bool {
        let r = (p.from - 1) as f64 / p.from as f64;
        let saving = 1.0 - self.grown(r * r);
        // At least HELPED_MIN: with a nearly flat cost (the 3DS on the
        // GPU) the expected saving is tiny, and noise alone would read as
        // help — the scene's own cost then stepped it to 1x.
        (p.before - after) / p.before.max(1e-6) >= (Self::HELPED_SHARE * saving).max(Self::HELPED_MIN)
    }

    fn step_down(&mut self) {
        // The slow averages lag a sudden overload; the fast ones are what
        // the frames that triggered this actually did.
        self.probe = Some(Probe {
            from: self.scale,
            before: self.load.max(self.fast),
            skip_before: self.skip.max(self.skip_fast),
            left: Self::PROBE_FRAMES,
            sum: 0.0,
            skipped: 0,
            n: 0,
        });
        // A scale that keeps overloading is held back longer each time:
        // with a flat 10 s hold DKR retried 4x mid-race and lost audio.
        let f = &mut self.fails[self.scale as usize];
        *f += 1;
        self.ceiling = Some((self.scale, Self::CEILING_FRAMES << (*f - 1).min(3)));
        self.change(self.scale - 1);
    }

    /// One frame's work time over its budget, whether the pacer skipped
    /// presenting it, and how far emulation is behind the wall clock;
    /// returns the scale to use.
    pub fn frame(&mut self, work: Duration, budget: Duration, skipped: bool, lag: Duration) -> u32 {
        let f = work.as_secs_f64() / budget.as_secs_f64().max(1e-6);
        // A frame over HITCH budgets is the game's own work, not the
        // drawing: Auto never climbs into that much load, and a scale
        // that is too heavy makes frames late, not twice as long. Such
        // frames are left out of the load measures.
        let hitch = f > Self::HITCH;
        if !hitch {
            self.load += (f - self.load) * 0.1;
            self.fast += (f - self.fast) * 0.4;
        }
        let s = skipped as u8 as f64;
        self.skip += (s - self.skip) / 120.0;
        self.skip_fast += (s - self.skip_fast) / 15.0;
        self.rising = if lag > self.last_lag && !hitch { self.rising + 1 } else { 0 };
        self.last_lag = lag;
        if let Some((c, n)) = self.ceiling {
            self.ceiling = (n > 1).then(|| (c, n - 1));
        }
        self.grace = self.grace.saturating_sub(1);
        self.tolerant = self.tolerant.saturating_sub(1);
        let lagging = lag.as_secs_f64() > budget.as_secs_f64() * Self::LAG_FRAMES && self.rising >= Self::RISING_FRAMES;
        // Skipping counts while it is still going on: the 2 s average
        // stays high for seconds after a heavy scene has passed.
        let skipping = self.skip > Self::SKIP_MAX && self.skip_fast > Self::SKIP_MAX / 2.0;
        let overload = skipping || lagging;
        if let Some(p) = self.probe.as_mut() {
            p.left -= 1;
            if self.grace == 0 && !hitch {
                p.sum += f;
                p.skipped += skipped as u32;
                p.n += 1;
            }
            let refired = overload && p.n >= Self::PROBE_MIN;
            if refired || p.left == 0 {
                let p = self.probe.take().unwrap();
                let skip_after = p.skipped as f64 / p.n.max(1) as f64;
                if !refired || skip_after < p.skip_before * Self::SKIP_HELPED {
                    // No overload since, or clearly fewer frames skipped:
                    // the step helped; stay.
                    self.futile = 0;
                } else if self.helped(&p, p.sum / (p.n as f64)) {
                    // The load fell, but not enough: scale-bound, go on.
                    if self.scale > 1 {
                        self.step_down();
                    }
                    return self.scale;
                } else {
                    // Overloaded just the same one step lower: it doesn't
                    // depend on the scale. Stop stepping down and tolerate
                    // it a while — but never undo the step: the measures
                    // are noisy, and going back up once ran DKR at 4x at
                    // 25-35 fps for 10 s. The scale climbs back the normal
                    // way once the scene passes.
                    self.futile += 1;
                    self.tolerant = Self::TOLERANT_FRAMES << (self.futile - 1).min(3);
                    return self.scale;
                }
            }
        }
        // Outcome overloads step down even while settling: a scene that
        // turns heavy right after a step up must not wait 1.5 s with the
        // audio backlog draining.
        if overload && self.grace == 0 && self.tolerant == 0 && self.probe.is_none() && self.scale > 1 {
            self.step_down();
            return self.scale;
        }
        if self.settle > 0 {
            self.settle -= 1;
            return self.scale;
        }
        self.hot = if self.load > Self::HIGH { self.hot + 1 } else { 0 };
        // Remembered only while running smoothly: a heavy scene's load
        // kept Conker from ever climbing back once it had passed.
        if self.skip < Self::SKIP_MAX / 2.0 && self.probe.is_none() && f <= 1.0 {
            self.seen[self.scale as usize] = self.load;
        }
        // The next scale's load: the pixel-count estimate assumes all the
        // work is drawing; where most of it is the game's own (Conker:
        // 0.17 at 1x, 0.31 at 2x — estimated 0.68), the load measured
        // there earlier is the better guess. A wrong climb is caught by
        // the overload rules within seconds.
        let next = (self.scale + 1) as f64 / self.scale as f64;
        let mut predicted = self.load * self.grown(next * next);
        if let Some(&s) = self.seen.get(self.scale as usize + 1) {
            if s.is_finite() {
                predicted = predicted.min(s);
            }
        }
        // A stray catch-up now and then (a game loading data) doesn't
        // block climbing; only skipping near the step-down share does.
        let calm = predicted < self.target && self.skip < Self::SKIP_MAX / 2.0;
        self.cool = if calm { self.cool + 1 } else { 0 };
        if self.hot >= Self::HOT_FRAMES && self.scale > 1 && self.tolerant == 0 && self.probe.is_none() {
            self.step_down();
        } else if self.cool >= Self::COOL_FRAMES && self.scale < MAX_UPSCALE && self.probe.is_none() {
            let next = self.scale + 1;
            if self.ceiling.is_none_or(|(c, _)| next < c) {
                self.change(next);
            }
        }
        self.scale
    }

    fn change(&mut self, to: u32) {
        // The new scale's cost is unknown until measured: assume the
        // pixel-count ratio so one sample doesn't trigger another step.
        let r = self.grown((to * to) as f64 / (self.scale * self.scale) as f64);
        self.load = (self.load * r).min(1.0);
        // The grace is for catching up the lag that caused a step DOWN; a
        // step up that overloads must be undone at once (DKR's 4x retry
        // mid-race reached 129 ms of lag inside it — an audio gap).
        self.grace = if to < self.scale { Self::GRACE_FRAMES } else { 0 };
        self.scale = to;
        self.hot = 0;
        self.cool = 0;
        self.skip = 0.0;
        self.skip_fast = 0.0;
        self.settle = Self::SETTLE_FRAMES;
    }
}

/// Load and validate a game without starting anything — the launch
/// worker's first step (a file that is no N64 ROM fails here).
pub fn load(game: &Path) -> Result<N64, String> {
    N64::load(game).map_err(|e| format!("AruanNEX can't run this game: {e}"))
}

/// One frame of host input, everything `pad_from` needs.
#[derive(Clone, Copy, Default, Debug)]
pub struct HostInput {
    /// Keyboard keys in the shared PSX-pad layout (`pad_keys`): arrows
    /// steer the stick at full tilt.
    pub keys: u16,
    /// Keyboard C buttons (I / K / J / L), `button::C_*`.
    pub keys_c: u16,
    /// Gamepad buttons in the PSX-pad layout, the left stick NOT folded
    /// into the d-pad (`Gamepad::digital`).
    pub pad: u16,
    /// Gamepad left / right stick, -1..1, up positive.
    pub left: [f32; 2],
    pub right: [f32; 2],
}

/// Host input → controller 1. Buttons by position on a modern pad:
/// South / West are A / B, L2 (or R2) is Z, L1 / R1 are L / R, East /
/// North are C-down / C-left, the right stick is the C cluster and the
/// d-pad is the D-pad. Keyboard: Z / A = A / B, E = Z, Q / W = L / R,
/// X / S = C-down / C-left, I J K L = the C cluster, Enter = Start.
pub fn pad_from(i: &HostInput) -> Pad {
    let mut buttons = i.keys_c;
    let held = i.keys | i.pad;
    for (m, v) in [
        (b::CROSS, button::A),
        (b::SQUARE, button::B),
        (b::L2, button::Z),
        (b::R2, button::Z),
        (b::L1, button::L),
        (b::R1, button::R),
        (b::CIRCLE, button::C_DOWN),
        (b::TRIANGLE, button::C_LEFT),
        (b::START, button::START),
    ] {
        if held & m != 0 {
            buttons |= v;
        }
    }
    // The gamepad's d-pad is the controller's D-pad.
    for (m, v) in [
        (b::UP, button::D_UP),
        (b::DOWN, button::D_DOWN),
        (b::LEFT, button::D_LEFT),
        (b::RIGHT, button::D_RIGHT),
    ] {
        if i.pad & m != 0 {
            buttons |= v;
        }
    }
    let [rx, ry] = i.right;
    for (on, v) in [
        (ry > C_THRESHOLD, button::C_UP),
        (ry < -C_THRESHOLD, button::C_DOWN),
        (rx < -C_THRESHOLD, button::C_LEFT),
        (rx > C_THRESHOLD, button::C_RIGHT),
    ] {
        if on {
            buttons |= v;
        }
    }
    // Stick: the gamepad's left stick, or the arrow keys at full tilt.
    let (mut x, mut y) = stick(i.left);
    let k = i.keys;
    let kx = (k & b::RIGHT != 0) as i32 - (k & b::LEFT != 0) as i32;
    let ky = (k & b::UP != 0) as i32 - (k & b::DOWN != 0) as i32;
    if kx != 0 {
        x = (kx as f32 * STICK_MAX) as i8;
    }
    if ky != 0 {
        y = (ky as f32 * STICK_MAX) as i8;
    }
    Pad { buttons, x, y, connected: true }
}

/// A host stick (-1..1) → controller units, with a radial dead zone
/// rescaled so the travel past it still reaches full deflection.
fn stick([x, y]: [f32; 2]) -> (i8, i8) {
    let m = (x * x + y * y).sqrt();
    if m <= DEAD_ZONE {
        return (0, 0);
    }
    let k = ((m - DEAD_ZONE) / (1.0 - DEAD_ZONE)).min(1.0) / m;
    let q = |v: f32| (v * k * STICK_MAX).round().clamp(-STICK_MAX, STICK_MAX) as i8;
    (q(x), q(y))
}

fn pack(p: Pad) -> u32 {
    (p.buttons as u32) << 16 | (p.x as u8 as u32) << 8 | p.y as u8 as u32
}

fn unpack(v: u32) -> Pad {
    Pad { buttons: (v >> 16) as u16, x: (v >> 8) as u8 as i8, y: v as u8 as i8, connected: true }
}

/// `<data>/Emulators/N64/AruanNEX/saves/<stem>-<crc32 of the image>.sav`
/// — the cartridge save chip followed by the Controller Paks
/// (`N64::nvram`); the checksum keeps two dumps of one game apart.
fn save_path(game: &Path) -> Option<PathBuf> {
    let data = std::fs::read(game).ok()?;
    let stem = game.file_stem().map_or("game".into(), |s| s.to_string_lossy().into_owned());
    Some(save_root()?.join(format!("{stem}-{:08x}.sav", crc32fast::hash(&data))))
}

/// `<data>/Emulators/N64/AruanNEX/saves` — a temp folder under test, so
/// a test session never writes the user's saves.
fn save_root() -> Option<PathBuf> {
    if cfg!(test) {
        return Some(std::env::temp_dir().join(format!("aes-n64-test-saves-{}", std::process::id())));
    }
    Some(crate::settings::data_root()?.join("Emulators").join("N64").join("AruanNEX").join("saves"))
}

/// The upscaled pictures are drawn on the host GPU unless
/// `AES_N64_RENDERER=software` (the software drawing is the reference,
/// and the fallback without a usable GPU). The native picture — what the
/// game sees in RDRAM — is the software rasterizer's either way.
fn want_gpu() -> bool {
    !std::env::var("AES_N64_RENDERER").is_ok_and(|v| v.eq_ignore_ascii_case("software"))
}

/// `<data>/Emulators/N64/AruanNEX/gpu_cache` — the driver's compiled
/// kernels of the GPU renderer, kept between runs. Tests use a temp
/// folder.
pub fn gpu_cache_dir() -> PathBuf {
    if cfg!(test) {
        return std::env::temp_dir().join(format!("aes-n64-test-gpu-cache-{}", std::process::id()));
    }
    crate::settings::data_root()
        .map(|p| p.join("Emulators").join("N64").join("AruanNEX").join("gpu_cache"))
        .unwrap_or_else(|| std::env::temp_dir().join("aes-n64-gpu-cache"))
}

/// Share of the N64's frame work that grows with the internal scale on
/// the GPU renderer (`AutoScale::with_cost`; software keeps the default
/// pixel-bound model, `AutoScale::new`). The shadows are drawn and
/// scanned out on the GPU; what grows on the worker is the picture's
/// conversion for the screen (the read-back runs on the core's drawing
/// thread).
const GPU_DRAW_SHARE: f64 = 0.15;
/// Climb under this predicted load on the GPU: the next scale costs
/// nearly the same, so it may climb closer to the step-down threshold.
const GPU_TARGET: f64 = 0.75;

/// The worker's internal resolution: a fixed setting, or Auto with the
/// cost model of the renderer drawing (a change of renderer starts Auto
/// over).
struct ScaleCtl {
    auto: Option<AutoScale>,
    gpu: bool,
}

impl ScaleCtl {
    fn new() -> Self {
        ScaleCtl { auto: None, gpu: false }
    }

    fn pick(&mut self, setting: u32, gpu: bool) -> u32 {
        if gpu != self.gpu {
            self.gpu = gpu;
            self.auto = None;
        }
        if setting == AUTO {
            self.auto
                .get_or_insert_with(|| {
                    if gpu { AutoScale::with_cost(2, GPU_DRAW_SHARE, GPU_TARGET) } else { AutoScale::new(2) }
                })
                .scale()
        } else {
            self.auto = None;
            setting.max(1)
        }
    }
}

/// Save files another emulator left next to the ROM under the same
/// stem (`<stem>.eeprom`, `.eep`, `.sra`, `.ram`, `.fla`, `.flash`,
/// `.mpk`, `.pak`) — imported once, when AES has no save of its own.
fn sibling_saves(game: &Path) -> Vec<PathBuf> {
    let (Some(dir), Some(stem)) = (game.parent(), game.file_stem()) else {
        return Vec::new();
    };
    ["eeprom", "eep", "sra", "ram", "srm", "fla", "flash", "mpk", "pak"]
        .iter()
        .map(|ext| dir.join(stem).with_extension(ext))
        .filter(|p| p.is_file())
        .collect()
}

/// F9 debug dump into `%TEMP%/aes_n64_dumps/<game>_<unix time>/`:
/// `core.state` (AruanNEX's `N64::load_state` replays it; AES `.stateN`
/// files carry the same blob), `frame.png`, the core's debug views and
/// `report.txt`.
fn write_dump(emu: &mut N64, game: &Path) -> std::io::Result<PathBuf> {
    let stem = game.file_stem().map_or("game".into(), |s| s.to_string_lossy().into_owned());
    let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let dir = std::env::temp_dir().join("aes_n64_dumps").join(format!("{stem}_{secs}"));
    std::fs::create_dir_all(&dir)?;
    std::fs::write(dir.join("core.state"), emu.save_state())?;
    let png = |name: &str, px: &[u32], w: usize, h: usize| -> std::io::Result<()> {
        let bytes = psx::encode_png(px, w, h).ok_or_else(|| std::io::Error::other("png encode"))?;
        std::fs::write(dir.join(name), bytes)
    };
    let (px, w, h) = emu.framebuffer();
    png("frame.png", px, w, h)?;
    for (name, w, h, px) in emu.debug_views() {
        png(&format!("{name}.png"), &px, w, h)?;
    }
    let report = format!("game: {}\n{}", game.display(), emu.debug_report());
    std::fs::write(dir.join("report.txt"), report)?;
    Ok(dir)
}

struct Shared {
    status: xenia::Status,
    /// The worker loaded the game (a `Failed` status before that is the
    /// loader refusing the file).
    loaded: bool,
}

/// A running embedded N64.
pub struct Session {
    pub game: PathBuf,
    status: Arc<Mutex<Shared>>,
    frames: Arc<Mutex<wgc::FrameSlot>>,
    gpu: Arc<wgc::GpuState>,
    render: Arc<wgc::RenderShared>,
    stop: Arc<AtomicBool>,
    paused: Arc<AtomicBool>,
    /// Controller 1, `pack`ed.
    pad: Arc<AtomicU32>,
    turbo: Arc<AtomicBool>,
    state_req: Arc<Mutex<Option<StateReq>>>,
    state_msg: Arc<Mutex<Option<String>>>,
    dump_req: Arc<AtomicBool>,
    reset_req: Arc<AtomicBool>,
    /// Internal resolution multiplier (1 = native) and the VI filters,
    /// applied by the worker between frames.
    upscale: Arc<AtomicU32>,
    vi_filters: Arc<AtomicBool>,
    /// The scale in use (follows the load under `AUTO`).
    active: Arc<AtomicU32>,
    /// The upscaled pictures are drawn on the host GPU.
    on_gpu: Arc<AtomicBool>,
    quick_slot: AtomicU8,
    pak: Arc<PakShared>,
    pub gamepad: psx::Gamepad,
    worker: Option<JoinHandle<()>>,
}

impl Session {
    /// Start the emulation worker, which loads the game itself: the
    /// session (and with it the game viewport) exists at once, even when
    /// reading a large ROM from a slow drive takes seconds. A file the
    /// core refuses ends the session with `load_error`.
    pub fn start(game: &Path) -> Result<Self, String> {
        let status = Arc::new(Mutex::new(Shared { status: xenia::Status::Resolving, loaded: false }));
        let frames = Arc::new(Mutex::new(wgc::FrameSlot::default()));
        let gpu = Arc::new(wgc::GpuState::default());
        let render = Arc::new(wgc::RenderShared::default());
        let stop = Arc::new(AtomicBool::new(false));
        let paused = Arc::new(AtomicBool::new(false));
        let pad = Arc::new(AtomicU32::new(0));
        let turbo = Arc::new(AtomicBool::new(false));
        let state_req: Arc<Mutex<Option<StateReq>>> = Arc::new(Mutex::new(None));
        let state_msg: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let dump_req = Arc::new(AtomicBool::new(false));
        let reset_req = Arc::new(AtomicBool::new(false));
        let upscale = Arc::new(AtomicU32::new(1));
        let vi_filters = Arc::new(AtomicBool::new(true));
        let active = Arc::new(AtomicU32::new(1));
        let on_gpu = Arc::new(AtomicBool::new(false));
        let pak = Arc::new(PakShared::default());
        // The GPU renderer's device and kernels get ready while the game
        // loads.
        if want_gpu() {
            let _ = std::thread::Builder::new().name("aes-n64-gpu".into()).spawn(|| {
                aruannex::n64::rdp::gpu::set_cache_dir(Some(gpu_cache_dir()));
                if let Err(e) = aruannex::n64::rdp::gpu::warm_up() {
                    xenia::session_log(&format!("n64: no GPU renderer: {e}"));
                }
            });
        }
        let worker = {
            let w = Worker {
                game: game.to_path_buf(),
                status: status.clone(),
                frames: frames.clone(),
                render: render.clone(),
                gpu: gpu.clone(),
                stop: stop.clone(),
                paused: paused.clone(),
                pad: pad.clone(),
                turbo: turbo.clone(),
                state_req: state_req.clone(),
                state_msg: state_msg.clone(),
                dump_req: dump_req.clone(),
                reset_req: reset_req.clone(),
                upscale: upscale.clone(),
                vi_filters: vi_filters.clone(),
                active: active.clone(),
                on_gpu: on_gpu.clone(),
                pak: pak.clone(),
            };
            std::thread::Builder::new()
                .name("aes-n64".into())
                .spawn(move || match load(&w.game) {
                    Ok(emu) => run(emu, w),
                    Err(e) => w.status.lock().unwrap_or_else(|p| p.into_inner()).status = xenia::Status::Failed(e),
                })
                .map_err(|e| format!("N64 worker spawn failed: {e}"))?
        };
        Ok(Self {
            game: game.to_path_buf(),
            status,
            frames,
            gpu,
            render,
            stop,
            paused,
            pad,
            turbo,
            state_req,
            state_msg,
            dump_req,
            reset_req,
            upscale,
            vi_filters,
            active,
            on_gpu,
            quick_slot: AtomicU8::new(1),
            pak,
            gamepad: psx::Gamepad::new(),
            worker: Some(worker),
        })
    }

    pub fn status(&self) -> xenia::Status {
        self.status.lock().unwrap_or_else(|p| p.into_inner()).status.clone()
    }

    /// The loader's refusal of the game, once the worker gave up on it
    /// (not a ROM, unsupported format) — the cue for the RetroArch
    /// fallback.
    pub fn load_error(&self) -> Option<String> {
        let sh = self.status.lock().unwrap_or_else(|p| p.into_inner());
        match &sh.status {
            xenia::Status::Failed(e) if !sh.loaded => Some(e.clone()),
            _ => None,
        }
    }

    /// The worker has the game loaded (the launch can no longer fall
    /// back to RetroArch).
    pub fn loaded(&self) -> bool {
        self.status.lock().unwrap_or_else(|p| p.into_inner()).loaded
    }

    pub fn frames(&self) -> &Arc<Mutex<wgc::FrameSlot>> {
        &self.frames
    }

    /// Always empty — frames are CPU-side, the view stays on the
    /// CPU-mirror path.
    pub fn gpu_state(&self) -> &Arc<wgc::GpuState> {
        &self.gpu
    }

    pub fn render(&self) -> &Arc<wgc::RenderShared> {
        &self.render
    }

    pub fn stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
        self.paused.store(false, Ordering::Relaxed);
        self.pak.rumble.store(0, Ordering::Relaxed);
    }

    pub fn set_paused(&self, on: bool) -> bool {
        self.paused.store(on, Ordering::Relaxed);
        true
    }

    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::Relaxed)
    }

    /// Internal resolution multiplier, clamped to `MAX_UPSCALE` (1 =
    /// native, exact; higher draws a sharper copy for the screen only),
    /// or `AUTO` to let the worker follow the load (`AutoScale`).
    pub fn set_upscale(&self, n: u32) {
        let n = if n == AUTO { AUTO } else { n.min(MAX_UPSCALE) };
        self.upscale.store(n, Ordering::Relaxed);
    }

    /// The setting (`AUTO` or a fixed scale).
    #[cfg(test)]
    pub fn upscale(&self) -> u32 {
        self.upscale.load(Ordering::Relaxed)
    }

    /// The scale the worker is drawing at right now.
    pub fn active_upscale(&self) -> u32 {
        self.active.load(Ordering::Relaxed)
    }

    /// The upscaled pictures are drawn on the host GPU (stats overlay; at
    /// 1x nothing is upscaled, so it is false there).
    pub fn gpu_active(&self) -> bool {
        self.on_gpu.load(Ordering::Relaxed)
    }

    /// The VI's anti-alias / divot / de-dither filters (on = accurate).
    pub fn set_vi_filters(&self, on: bool) {
        self.vi_filters.store(on, Ordering::Relaxed);
    }

    #[cfg(test)]
    pub fn vi_filters(&self) -> bool {
        self.vi_filters.load(Ordering::Relaxed)
    }

    /// Controller 1 for the next frames (`pad_from`).
    pub fn set_pad(&self, p: Pad) {
        self.pad.store(pack(p), Ordering::Relaxed);
    }

    pub fn set_turbo(&self, on: bool) {
        self.turbo.store(on, Ordering::Relaxed);
    }

    /// Port 1's accessory (`ACC_*`), switched live: the game sees the
    /// old pak pulled and the new one inserted on its next controller
    /// poll and identifies it again (most games re-check paks when they
    /// next use one; some only at boot or in their options menu).
    pub fn set_accessory(&self, choice: u8) {
        self.pak.choice.store(choice.min(ACC_NONE), Ordering::Relaxed);
    }

    #[cfg(test)]
    pub fn accessory_choice(&self) -> u8 {
        self.pak.choice.load(Ordering::Relaxed)
    }

    /// What is plugged into port 1 right now (Auto resolved).
    pub fn accessory(&self) -> Accessory {
        Accessory::from_code(self.pak.plugged.load(Ordering::Relaxed)).unwrap_or(Accessory::ControllerPak)
    }

    /// The Rumble Pak motor's level (0..1) over the last frames.
    pub fn rumble_level(&self) -> f32 {
        f32::from_bits(self.pak.rumble.load(Ordering::Relaxed))
    }

    pub fn request_state(&self, req: StateReq) {
        *self.state_req.lock().unwrap_or_else(|p| p.into_inner()) = Some(req);
    }

    /// F9: ask the worker for a debug dump of the current frame (its
    /// path comes back through `take_state_msg`).
    pub fn request_dump(&self) {
        self.dump_req.store(true, Ordering::Relaxed);
    }

    /// The console's reset button (between frames).
    pub fn request_reset(&self) {
        self.reset_req.store(true, Ordering::Relaxed);
    }

    pub fn take_state_msg(&self) -> Option<String> {
        self.state_msg.lock().unwrap_or_else(|p| p.into_inner()).take()
    }

    /// Age of a slot's file, `None` when empty.
    pub fn state_age(&self, slot: u8) -> Option<Duration> {
        std::fs::metadata(psx::state_path(&self.game, slot))
            .and_then(|m| m.modified())
            .ok()
            .map(|t| t.elapsed().unwrap_or_default())
    }

    pub fn quick_slot(&self) -> u8 {
        self.quick_slot.load(Ordering::Relaxed).clamp(1, psx::STATE_SLOTS)
    }

    pub fn set_quick_slot(&self, n: u8) {
        self.quick_slot.store(n.clamp(1, psx::STATE_SLOTS), Ordering::Relaxed);
    }

    pub fn finished(&mut self) -> bool {
        matches!(self.status(), xenia::Status::Exited | xenia::Status::Failed(_))
            || self.worker.as_ref().is_some_and(|w| w.is_finished())
    }

    /// A session shell with no worker, for view-state tests.
    #[cfg(test)]
    pub(crate) fn dummy(game: PathBuf) -> Self {
        Self {
            game,
            status: Arc::new(Mutex::new(Shared { status: xenia::Status::Capturing, loaded: true })),
            frames: Arc::new(Mutex::new(wgc::FrameSlot::default())),
            gpu: Arc::new(wgc::GpuState::default()),
            render: Arc::new(wgc::RenderShared::default()),
            stop: Arc::new(AtomicBool::new(false)),
            paused: Arc::new(AtomicBool::new(false)),
            pad: Arc::new(AtomicU32::new(0)),
            turbo: Arc::new(AtomicBool::new(false)),
            state_req: Arc::new(Mutex::new(None)),
            state_msg: Arc::new(Mutex::new(None)),
            dump_req: Arc::new(AtomicBool::new(false)),
            reset_req: Arc::new(AtomicBool::new(false)),
            upscale: Arc::new(AtomicU32::new(1)),
            vi_filters: Arc::new(AtomicBool::new(true)),
            active: Arc::new(AtomicU32::new(1)),
            on_gpu: Arc::new(AtomicBool::new(false)),
            quick_slot: AtomicU8::new(1),
            pak: Arc::new(PakShared::default()),
            gamepad: psx::Gamepad::new(),
            worker: None,
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.stop();
        if let Some(w) = self.worker.take() {
            let _ = w.join();
        }
    }
}

/// The worker's shared handles.
struct Worker {
    game: PathBuf,
    status: Arc<Mutex<Shared>>,
    frames: Arc<Mutex<wgc::FrameSlot>>,
    gpu: Arc<wgc::GpuState>,
    render: Arc<wgc::RenderShared>,
    stop: Arc<AtomicBool>,
    paused: Arc<AtomicBool>,
    pad: Arc<AtomicU32>,
    turbo: Arc<AtomicBool>,
    state_req: Arc<Mutex<Option<StateReq>>>,
    state_msg: Arc<Mutex<Option<String>>>,
    dump_req: Arc<AtomicBool>,
    reset_req: Arc<AtomicBool>,
    upscale: Arc<AtomicU32>,
    vi_filters: Arc<AtomicBool>,
    active: Arc<AtomicU32>,
    on_gpu: Arc<AtomicBool>,
    pak: Arc<PakShared>,
}

impl Worker {
    /// Present the VI's output at 4:3.
    fn publish(&self, emu: &N64, scratch: &mut Vec<u8>) {
        let (px, w, h) = emu.framebuffer();
        psx::publish_frame(&self.frames, &self.render, px, w, h, scratch, 4.0 / 3.0);
    }
}

/// Run a save/load request against the machine. States use the PSX
/// container (`AESSTATE` + PNG screenshot + core blob) and live next to
/// the game as `<game>.state<N>`.
fn handle_state(emu: &mut N64, game: &Path, req: StateReq) -> String {
    match req {
        StateReq::Save(n) => {
            let (px, w, h) = emu.framebuffer();
            let png = psx::encode_png(px, w, h).unwrap_or_default();
            let bytes = psx::pack_state(&png, &emu.save_state());
            match psx::write_atomic(&psx::state_path(game, n), &bytes) {
                Ok(()) => format!("State saved to slot {n}"),
                Err(e) => format!("Save state failed: {e}"),
            }
        }
        StateReq::Load(n) => match std::fs::read(psx::state_path(game, n)) {
            Err(_) => format!("Slot {n} is empty"),
            Ok(bytes) => match emu.load_state(psx::unpack_state(&bytes).1) {
                Ok(()) => format!("State loaded from slot {n}"),
                Err(e) => format!("Load state failed: {e}"),
            },
        },
    }
}

/// Write the save data when it differs from what is on disk.
fn flush_saves(emu: &N64, path: Option<&PathBuf>, last: &mut Option<Vec<u8>>) {
    let (Some(p), Some(bytes)) = (path, emu.nvram()) else {
        return;
    };
    if last.as_ref() == Some(&bytes) {
        return;
    }
    if let Some(dir) = p.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if psx::write_atomic(p, &bytes).is_ok() {
        *last = Some(bytes);
    }
}

/// The emulation worker — one `run_frame` (one VI field) per paced tick,
/// audio ~100ms ahead of wallclock like the other cores.
fn run(mut emu: N64, w: Worker) {
    let save_file = save_path(&w.game);
    let mut saved: Option<Vec<u8>> = None;
    match save_file.as_ref().and_then(|p| std::fs::read(p).ok()) {
        Some(bytes) => {
            emu.set_nvram(&bytes);
            saved = Some(bytes);
        }
        None => {
            for p in sibling_saves(&w.game) {
                if let Err(e) = emu.import_save_file(&p) {
                    xenia::session_log(&format!("n64 save import skipped: {e}"));
                }
            }
        }
    }
    // Auto is decided once, from the saves as loaded: a pak that fills
    // up during play must not swap the accessory under the game.
    let auto_pick = resolve_accessory(ACC_AUTO, emu.save_type(), emu.pak_in_use(0));
    let mut meter = RumbleMeter::default();
    if want_gpu() {
        aruannex::n64::rdp::gpu::set_cache_dir(Some(gpu_cache_dir()));
        match emu.set_renderer(n64::Renderer::Gpu) {
            Ok(()) => xenia::session_log(&format!(
                "n64: upscaled pictures on the GPU ({})",
                emu.gpu_adapter().unwrap_or_default()
            )),
            Err(e) => xenia::session_log(&format!("n64: software renderer ({e})")),
        }
    }
    let audio: AudioQueue = Arc::new(Mutex::new(VecDeque::with_capacity(16384)));
    let _stream = psx::start_audio(audio.clone(), n64::AUDIO_HZ as f64);
    {
        let mut sh = w.status.lock().unwrap_or_else(|p| p.into_inner());
        sh.loaded = true;
        sh.status = xenia::Status::Capturing;
    }
    let max_q = n64::AUDIO_HZ as usize * 15 / 100;
    let mut scratch = Vec::new();
    let mut pacer = psx::Pacer::new();
    let mut vi_on = true;
    let mut scale_ctl = ScaleCtl::new();
    // Diagnostics (`AES_N64_AQLOG`): audio queue low point, underruns and
    // frames skipped while catching up, every 300 frames to session.log.
    let aq_log = std::env::var_os("AES_N64_AQLOG").is_some();
    let (mut aq_min, mut skipped, mut pushed, mut wmax) = (usize::MAX, 0u32, 0usize, Duration::ZERO);
    while !w.stop.load(Ordering::Relaxed) {
        let req = w.state_req.lock().unwrap_or_else(|p| p.into_inner()).take();
        if let Some(req) = req {
            let msg = handle_state(&mut emu, &w.game, req);
            if matches!(req, StateReq::Load(_)) {
                // The state's motor counts from its next frame on.
                meter.clear();
                w.pak.rumble.store(0, Ordering::Relaxed);
                audio.lock().unwrap_or_else(|p| p.into_inner()).clear();
                pacer.restart();
                // Show the restored picture even while paused.
                w.publish(&emu, &mut scratch);
            }
            *w.state_msg.lock().unwrap_or_else(|p| p.into_inner()) = Some(msg);
        }
        if w.dump_req.swap(false, Ordering::Relaxed) {
            let msg = match write_dump(&mut emu, &w.game) {
                Ok(dir) => format!("Debug dump saved to {}", dir.display()),
                Err(e) => format!("Debug dump failed: {e}"),
            };
            *w.state_msg.lock().unwrap_or_else(|p| p.into_inner()) = Some(msg);
        }
        if w.reset_req.swap(false, Ordering::Relaxed) {
            emu.reset();
        }
        // The core falls back to software by itself if the GPU fails.
        let on_gpu = emu.renderer() == n64::Renderer::Gpu;
        let scale = scale_ctl.pick(w.upscale.load(Ordering::Relaxed), on_gpu);
        // At 1x nothing is upscaled: the picture is the software one.
        w.on_gpu.store(on_gpu && scale > 1, Ordering::Relaxed);
        if emu.upscale() != scale {
            emu.set_upscale(scale);
        }
        w.active.store(scale, Ordering::Relaxed);
        let filters = w.vi_filters.load(Ordering::Relaxed);
        if filters != vi_on {
            emu.set_vi_filters(filters);
            vi_on = filters;
        }
        // Port 1's accessory, live (a loaded state brings its own: the
        // user's choice is put back in, which the game sees as a swap).
        let want = match w.pak.choice.load(Ordering::Relaxed) {
            ACC_AUTO => auto_pick,
            c => resolve_accessory(c, emu.save_type(), false),
        };
        if emu.accessory(0) != want {
            emu.set_accessory(0, want);
        }
        w.pak.plugged.store(want.code(), Ordering::Relaxed);
        if w.paused.load(Ordering::Relaxed) {
            meter.clear();
            w.pak.rumble.store(0, Ordering::Relaxed);
            pacer.restart();
            std::thread::sleep(Duration::from_millis(10));
            continue;
        }
        let mut inputs = Inputs::default();
        inputs.pads[0] = unpack(w.pad.load(Ordering::Relaxed));
        emu.set_inputs(inputs);
        let work_start = Instant::now();
        emu.run_frame();
        let level = meter.push(emu.rumble_duty(0));
        w.pak.rumble.store(level.to_bits(), Ordering::Relaxed);
        let samples = emu.take_audio();
        // The rate follows the video mode (and alternates per interlaced
        // field) — pacing at a fixed start-up rate made the game produce
        // its audio slightly faster or slower than it plays.
        let rate = emu.refresh_rate();
        let budget = Duration::from_secs_f64(1.0 / rate);
        let mut show = true;
        let mut lag = Duration::ZERO;
        let mut slept = Duration::ZERO;
        if w.turbo.load(Ordering::Relaxed) {
            audio.lock().unwrap_or_else(|p| p.into_inner()).clear();
            pacer.restart();
        } else {
            {
                let mut q = audio.lock().unwrap_or_else(|p| p.into_inner());
                psx::keep_audio_lead(&mut q, n64::AUDIO_HZ);
                for s in samples.chunks_exact(2) {
                    q.push_back((s[0], s[1]));
                }
                while q.len() > max_q {
                    q.pop_front();
                }
                aq_min = aq_min.min(q.len());
            }
            let pace = pacer.next(rate);
            if !pace.wait.is_zero() {
                let t = Instant::now();
                std::thread::sleep(pace.wait);
                slept = t.elapsed();
            }
            // Catching up: emulated (its audio counts) but not shown.
            show = pace.show;
            lag = pace.lag;
        }
        // Saves go to disk every ~5 s when they changed, so a crash or a
        // killed process can't lose them.
        if emu.frame_count() % 300 == 0 {
            flush_saves(&emu, save_file.as_ref(), &mut saved);
        }
        if show {
            w.publish(&emu, &mut scratch);
            w.gpu.arrived.fetch_add(1, Ordering::Relaxed);
        } else {
            skipped += 1;
        }
        // The pacing sleep sits between run_frame and publish: measure
        // the two work parts only.
        let work = work_start.elapsed().saturating_sub(slept);
        if let Some(a) = scale_ctl.auto.as_mut() {
            let (from, probing) = (
                a.scale,
                a.probe.as_ref().map(|p| (p.before, p.sum / (p.n.max(1) as f64), p.skip_before, p.skipped as f64 / p.n.max(1) as f64, p.n)),
            );
            a.frame(work, budget, !show, lag);
            if aq_log && a.scale != from {
                xenia::session_log(&format!(
                    "n64 auto f={} {from}x->{}x load={:.2} skip={:.3} lag={:.0}ms probe(before,after)={probing:.2?} tolerant={}",
                    emu.frame_count(),
                    a.scale,
                    a.load,
                    a.skip,
                    lag.as_secs_f64() * 1000.0,
                    a.tolerant
                ));
            }
        }
        if aq_log {
            wmax = wmax.max(work);
            pushed += samples.len() / 2;
            if emu.frame_count() % 60 == 0 {
                xenia::session_log(&format!(
                    "n64 aq f={} qmin={aq_min} underrun={} padded={} skipped={skipped} pushed={pushed} wmax={:.1}ms rate={rate:.3} scale={scale} {}",
                    emu.frame_count(),
                    psx::AUDIO_UNDERRUNS.swap(0, Ordering::Relaxed),
                    psx::AUDIO_PADDED.swap(0, Ordering::Relaxed),
                    wmax.as_secs_f64() * 1000.0,
                    if on_gpu { "gpu" } else { "software" },
                ));
                (aq_min, skipped, pushed, wmax) = (usize::MAX, 0, 0, Duration::ZERO);
            }
        }
    }
    w.pak.rumble.store(0, Ordering::Relaxed);
    flush_saves(&emu, save_file.as_ref(), &mut saved);
    w.status.lock().unwrap_or_else(|p| p.into_inner()).status = xenia::Status::Exited;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buttons_map_by_position() {
        let p = pad_from(&HostInput { keys: b::CROSS | b::L2 | b::START, ..Default::default() });
        assert_eq!(p.buttons, button::A | button::Z | button::START);
        let p = pad_from(&HostInput {
            pad: b::SQUARE | b::L1 | b::R1 | b::CIRCLE | b::TRIANGLE | b::UP,
            ..Default::default()
        });
        assert_eq!(
            p.buttons,
            button::B | button::L | button::R | button::C_DOWN | button::C_LEFT | button::D_UP
        );
        // The gamepad d-pad is the D-pad, never the stick.
        assert_eq!((p.x, p.y), (0, 0));
    }

    #[test]
    fn arrows_and_left_stick_drive_the_analog_stick() {
        let p = pad_from(&HostInput { keys: b::RIGHT | b::UP, ..Default::default() });
        assert_eq!((p.x, p.y), (80, 80));
        assert_eq!(p.buttons, 0, "arrow keys are not the D-pad");
        let p = pad_from(&HostInput { left: [1.0, 0.0], ..Default::default() });
        assert_eq!((p.x, p.y), (80, 0));
        let p = pad_from(&HostInput { left: [0.0, -0.5], ..Default::default() });
        assert!(p.y < -30 && p.y > -50, "half tilt: {}", p.y);
        // Inside the dead zone: centred.
        let p = pad_from(&HostInput { left: [0.05, 0.08], ..Default::default() });
        assert_eq!((p.x, p.y), (0, 0));
    }

    #[test]
    fn right_stick_and_ijkl_are_the_c_buttons() {
        let p = pad_from(&HostInput { right: [0.9, -0.9], ..Default::default() });
        assert_eq!(p.buttons, button::C_RIGHT | button::C_DOWN);
        let p = pad_from(&HostInput { keys_c: button::C_UP, ..Default::default() });
        assert_eq!(p.buttons, button::C_UP);
    }

    #[test]
    fn pad_survives_packing() {
        for p in [
            Pad { buttons: 0xFFFF, x: -80, y: 80, connected: true },
            Pad { buttons: button::A, x: 0, y: -1, connected: true },
        ] {
            assert_eq!(unpack(pack(p)), p);
        }
    }

    #[test]
    fn gpu_cache_stays_out_of_the_user_data_in_tests() {
        let d = gpu_cache_dir();
        assert!(d.starts_with(std::env::temp_dir()), "{}", d.display());
    }

    /// Auto's cost model follows the renderer: on the GPU the next scale
    /// is predicted to cost little more, so it climbs at loads where the
    /// pixel-bound software model must not; a change of renderer starts
    /// Auto over.
    #[test]
    fn auto_follows_the_renderer_cost_model() {
        let mut c = ScaleCtl::new();
        assert_eq!(c.pick(AUTO, true), 2);
        assert!(c.auto.as_ref().is_some_and(|a| (a.share - GPU_DRAW_SHARE).abs() < 1e-9));
        c.auto.as_mut().unwrap().scale = 3;
        assert_eq!(c.pick(AUTO, false), 2, "renderer changed: Auto starts over");
        assert!(c.auto.as_ref().is_some_and(|a| a.share == 1.0));
        assert_eq!(c.pick(3, false), 3);
        assert!(c.auto.is_none());
        // At 0.45 of the budget the software model predicts 2x -> 3x at
        // 0.45 * 2.25 = 1.01 (no climb); the GPU model 0.45 * 1.19 = 0.54.
        let gpu = AutoScale::with_cost(2, GPU_DRAW_SHARE, GPU_TARGET);
        let sw = AutoScale::new(2);
        let next = 2.25;
        assert!(0.45 * gpu.grown(next) < GPU_TARGET);
        assert!(0.45 * sw.grown(next) > AutoScale::TARGET);
    }

    /// The worker's loop without the window: real pacing, real picture
    /// conversion (`publish`), Auto with the GPU cost model, and an audio
    /// sink draining the queue at the output rate on the wall clock
    /// (silent; counts underruns). Prints every scale change and the
    /// audio low points. `--ignored`; `AES_N64_GAMES` (default the local
    /// collection), `AES_N64_SECONDS` per game (default 40). Writes
    /// nothing outside the temp dir.
    #[test]
    #[ignore]
    fn auto_climbs_on_the_gpu_with_clean_audio() {
        let dir = std::env::var("AES_N64_GAMES").unwrap_or_else(|_| r"F:\Games\Consoles\Nintendo\N64".into());
        let secs: u64 = std::env::var("AES_N64_SECONDS").ok().and_then(|s| s.parse().ok()).unwrap_or(40);
        aruannex::n64::rdp::gpu::set_cache_dir(Some(gpu_cache_dir()));
        for name in [
            "Super Mario 64 (USA).zip",
            "Banjo-Kazooie.zip",
            "Conker's Bad Fur Day.zip",
            "Diddy Kong Racing.zip",
            "Legend of Zelda, The - Ocarina of Time (USA).zip",
        ] {
            // `AES_N64_ONLY=<part of a name>`, `AES_N64_FIXED=<scale>` (no
            // Auto), `AES_N64_RENDERER=software` (comparisons).
            if std::env::var("AES_N64_ONLY").is_ok_and(|o| !name.contains(o.as_str())) {
                continue;
            }
            let fixed: u32 = std::env::var("AES_N64_FIXED").ok().and_then(|s| s.parse().ok()).unwrap_or(AUTO);
            let path = Path::new(&dir).join(name);
            let Ok(mut emu) = load(&path) else {
                eprintln!("skipped: {name}");
                continue;
            };
            if want_gpu()
                && let Err(e) = emu.set_renderer(n64::Renderer::Gpu)
            {
                eprintln!("skipped: {e}");
                return;
            }
            let audio: AudioQueue = Arc::new(Mutex::new(VecDeque::new()));
            let stop = Arc::new(AtomicBool::new(false));
            let underruns = Arc::new(AtomicU32::new(0));
            let low = Arc::new(AtomicU32::new(u32::MAX));
            let sink = {
                let (audio, stop, underruns, low) = (audio.clone(), stop.clone(), underruns.clone(), low.clone());
                std::thread::spawn(move || {
                    let t0 = Instant::now();
                    let mut taken = 0u64;
                    // Starts after the first 100 ms of lead, like a stream.
                    std::thread::sleep(Duration::from_millis(100));
                    while !stop.load(Ordering::Relaxed) {
                        std::thread::sleep(Duration::from_millis(5));
                        let want = (t0.elapsed().as_secs_f64() - 0.1) * n64::AUDIO_HZ as f64;
                        let n = (want as u64).saturating_sub(taken);
                        let mut q = audio.lock().unwrap();
                        if (q.len() as u64) < n {
                            underruns.fetch_add(1, Ordering::Relaxed);
                        }
                        let k = (n as usize).min(q.len());
                        q.drain(..k);
                        taken += n;
                        low.fetch_min(q.len() as u32, Ordering::Relaxed);
                    }
                })
            };
            let frames = Arc::new(Mutex::new(wgc::FrameSlot::default()));
            let render = Arc::new(wgc::RenderShared::default());
            let mut scratch = Vec::new();
            let mut ctl = ScaleCtl::new();
            let mut pacer = psx::Pacer::new();
            let max_q = n64::AUDIO_HZ as usize * 15 / 100;
            let (mut skipped, mut shown, mut top) = (0u32, 0u32, 1u32);
            let mut changes = Vec::new();
            let start = Instant::now();
            let mut inputs = Inputs::default();
            while start.elapsed().as_secs() < secs {
                let f = emu.frame_count();
                inputs.pads[0] = Pad {
                    buttons: if f % 120 >= 100 { button::START | button::A } else { 0 },
                    x: 0,
                    y: 0,
                    connected: true,
                };
                emu.set_inputs(inputs);
                let scale = ctl.pick(fixed, emu.renderer() == n64::Renderer::Gpu);
                if emu.upscale() != scale {
                    changes.push(format!("{:.1}s {}x->{scale}x", start.elapsed().as_secs_f64(), emu.upscale()));
                    emu.set_upscale(scale);
                }
                top = top.max(scale);
                let work_start = Instant::now();
                emu.run_frame();
                let samples = emu.take_audio();
                let rate = emu.refresh_rate();
                let budget = Duration::from_secs_f64(1.0 / rate);
                {
                    let mut q = audio.lock().unwrap();
                    psx::keep_audio_lead(&mut q, n64::AUDIO_HZ);
                    for s in samples.chunks_exact(2) {
                        q.push_back((s[0], s[1]));
                    }
                    while q.len() > max_q {
                        q.pop_front();
                    }
                }
                let pace = pacer.next(rate);
                let mut slept = Duration::ZERO;
                if !pace.wait.is_zero() {
                    let t = Instant::now();
                    std::thread::sleep(pace.wait);
                    slept = t.elapsed();
                }
                if pace.show {
                    let (px, w, h) = emu.framebuffer();
                    psx::publish_frame(&frames, &render, px, w, h, &mut scratch, 4.0 / 3.0);
                    shown += 1;
                } else {
                    skipped += 1;
                }
                let work = work_start.elapsed().saturating_sub(slept);
                if let Some(a) = ctl.auto.as_mut() {
                    a.frame(work, budget, !pace.show, pace.lag);
                }
            }
            stop.store(true, Ordering::Relaxed);
            sink.join().unwrap();
            let load = ctl.auto.as_ref().map_or(0.0, |a| a.load());
            eprintln!(
                "{name}: final {}x (top {top}x), load {load:.2}, shown {shown}, skipped {skipped}, audio underruns {}, queue low {} samples; changes {changes:?}",
                emu.upscale(),
                underruns.load(Ordering::Relaxed),
                low.load(Ordering::Relaxed),
            );
        }
    }

    #[test]
    fn upscale_is_clamped_to_the_menu_range() {
        let s = Session::dummy(PathBuf::from("sm64.z64"));
        assert_eq!(s.upscale(), 1);
        s.set_upscale(AUTO);
        assert_eq!(s.upscale(), AUTO);
        s.set_upscale(9);
        assert_eq!(s.upscale(), MAX_UPSCALE);
        assert!(s.vi_filters());
        s.set_vi_filters(false);
        assert!(!s.vi_filters());
    }

    fn ms(v: f64) -> Duration {
        Duration::from_secs_f64(v / 1000.0)
    }

    /// Light frames climb to the top scale, one step at a time.
    #[test]
    fn auto_scale_climbs_with_headroom() {
        let mut a = AutoScale::new(1);
        let budget = ms(16.7);
        let mut seen = vec![1];
        for _ in 0..5000 {
            let s = a.frame(ms(2.0), budget, false, Duration::ZERO);
            if *seen.last().unwrap() != s {
                seen.push(s);
            }
        }
        assert_eq!(seen, [1, 2, 3, 4]);
    }

    /// Frames that run long drop the scale quickly, and the scale that
    /// overloaded isn't retried right away (no oscillation).
    #[test]
    fn auto_scale_backs_off_and_holds() {
        let mut a = AutoScale::new(3);
        let budget = ms(16.7);
        // Cost model: 4 ms base + 2 ms per unit of scale^2.
        let cost = |s: u32| ms(4.0 + 2.0 * (s * s) as f64);
        let mut changes = 0;
        let mut last = a.scale();
        for _ in 0..600 {
            let s = a.frame(cost(last), budget, false, Duration::ZERO);
            if s != last {
                changes += 1;
                last = s;
            }
        }
        // 3x costs 22 ms > budget → 2x (12 ms, 72%): stays there.
        assert_eq!(a.scale(), 2);
        assert_eq!(changes, 1);
        // Even with headroom right after, 3x stays blocked for the hold
        // time (CEILING_FRAMES from the step, early in the 600 above)…
        for _ in 0..50 {
            a.frame(ms(2.0), budget, false, Duration::ZERO);
        }
        assert_eq!(a.scale(), 2);
        // … and is tried again after it.
        for _ in 0..AutoScale::CEILING_FRAMES {
            a.frame(ms(2.0), budget, false, Duration::ZERO);
        }
        assert!(a.scale() > 2);
    }

    /// A climb into a scale that overloads is undone as soon as the lag
    /// shows it: the 30-frame grace (meant for catching up after a step
    /// DOWN) applied to step ups too, and DKR's 4x retry reached 129 ms
    /// of lag before it was undone.
    #[test]
    fn auto_scale_undoes_an_overloading_climb_without_grace() {
        let mut a = AutoScale::new(3);
        let budget = ms(16.7);
        a.change(4);
        // 4x: 5 ms over budget each frame.
        let mut n = 0;
        while a.scale() == 4 {
            n += 1;
            a.frame(ms(21.7), budget, false, ms(5.0 * n as f64));
            assert!(n < 100);
        }
        // Undone once 3 frames behind and growing for 10: ~60 ms, not 130.
        assert!(5.0 * n as f64 <= 70.0, "{n} frames");
    }

    /// A scale that overloads again is held back twice as long: DKR
    /// retried 4x mid-race after a flat 10 s and lost audio.
    #[test]
    fn auto_scale_holds_a_repeatedly_failing_scale_longer() {
        let mut a = AutoScale::new(4);
        let budget = ms(16.7);
        // 4x costs 22 ms (sustained overload), 3x 4 ms.
        let cost = |s: u32| ms(if s >= 4 { 22.0 } else { 4.0 });
        let mut climbs = Vec::new();
        let mut last = a.scale();
        for i in 0..12_000u32 {
            let s = a.scale();
            a.frame(cost(s), budget, false, Duration::ZERO);
            if a.scale() > last {
                climbs.push(i);
            }
            last = a.scale();
        }
        // Retries of 4x come further and further apart.
        assert!(climbs.len() >= 3, "{climbs:?}");
        let gaps: Vec<u32> = climbs.windows(2).map(|w| w[1] - w[0]).collect();
        assert!(gaps.windows(2).all(|g| g[1] > g[0]), "{gaps:?}");
    }

    /// Climbing from 1x in a game whose work is mostly its own (Conker:
    /// 0.17 at 1x, measured 0.31 at 2x and 0.42 at 3x): the pixel-count
    /// estimate (x4 → 0.68) kept it at 1x for good; the loads measured
    /// there before let it climb back.
    #[test]
    fn auto_scale_climbs_on_loads_measured_before() {
        let mut a = AutoScale::new(1);
        a.seen[2] = 0.31;
        a.seen[3] = 0.42;
        let budget = ms(16.7);
        let cost = |s: u32| ms(16.7 * [0.0, 0.17, 0.31, 0.42, 0.6][s as usize]);
        for _ in 0..2000 {
            let s = a.scale();
            a.frame(cost(s), budget, false, Duration::ZERO);
        }
        assert_eq!(a.scale(), 3);
    }

    /// 35% at 2x predicts ~79% at 3x: Auto stays at 2x instead of trying
    /// 3x, overloading on a busy host and falling back with an audio gap.
    #[test]
    fn auto_scale_does_not_climb_into_a_predicted_overload() {
        let mut a = AutoScale::new(2);
        let budget = ms(16.7);
        let cost = |s: u32| ms(16.7 * 0.35 / 4.0 * (s * s) as f64);
        for _ in 0..3000 {
            let s = a.scale();
            a.frame(cost(s), budget, false, Duration::ZERO);
        }
        assert_eq!(a.scale(), 2);
    }

    /// A sudden overload steps down within OVER_FRAMES frames, without
    /// waiting for the smoothed load.
    #[test]
    fn auto_scale_steps_down_fast_on_raw_overload() {
        let mut a = AutoScale::new(3);
        let budget = ms(16.7);
        for _ in 0..400 {
            a.frame(ms(7.0), budget, false, Duration::ZERO);
        }
        assert_eq!(a.scale(), 3);
        // 20 ms frames: emulation falls 3.3 ms further behind each one.
        let mut n = 0;
        while a.scale() == 3 {
            n += 1;
            a.frame(ms(20.0), budget, true, ms(3.3 * n as f64));
            assert!(n < 1000);
        }
        assert!(n <= 16, "{n} frames");
        // Also right after a change, while still settling.
        let mut a = AutoScale::new(3);
        for n in 1..=16 {
            a.frame(ms(20.0), budget, true, ms(3.3 * n as f64));
        }
        assert_eq!(a.scale(), 2);
    }

    /// DKR at 4x: every frame's own work is under budget (the upscaled
    /// drawing runs on helper threads), yet the pacer keeps skipping
    /// frames — a visible stutter. That alone steps down within a few
    /// seconds, and skipping near that share blocks climbing.
    #[test]
    fn auto_scale_steps_down_when_frames_keep_being_skipped() {
        let mut a = AutoScale::new(4);
        let budget = ms(16.7);
        let mut n = 0;
        while a.scale() == 4 {
            // 1 frame in 8 skipped, work a comfortable 50%.
            a.frame(ms(8.0), budget, n % 8 == 0, Duration::ZERO);
            n += 1;
            assert!(n < 1000);
        }
        assert!(n <= 240, "stepped down after {n} frames");
        // Light work but 1 frame in 12 skipped: no climb.
        let mut a = AutoScale::new(2);
        for i in 0..2000 {
            a.frame(ms(1.0), budget, i % 12 == 0, Duration::ZERO);
        }
        assert_eq!(a.scale(), 2);
    }

    /// A scene cut leaves emulation 3+ frames behind: one immediate step
    /// down, and the lag still being caught up right after it doesn't
    /// cascade into a second one (DKR went 4x straight to 2x).
    #[test]
    fn auto_scale_steps_down_once_on_a_lag_spike() {
        let mut a = AutoScale::new(4);
        let budget = ms(16.7);
        // Lag growing 6 ms a frame: past 3 frames (50 ms) at frame 9, but
        // only a 10-frame run counts as sustained (a game's own burst is
        // shorter).
        for k in 1..=9 {
            a.frame(ms(22.0), budget, true, ms(6.0 * k as f64));
        }
        assert_eq!(a.scale(), 4, "growing for 9 frames only");
        a.frame(ms(22.0), budget, true, ms(60.0));
        assert_eq!(a.scale(), 3);
        // Catching up over the next frames: lag shrinking from 60 ms.
        for i in 0..20 {
            a.frame(ms(8.0), budget, true, ms(55.0 - 2.5 * i as f64));
        }
        assert_eq!(a.scale(), 3);
    }

    /// One long frame (a game loading data) is caught up over a few
    /// skipped frames: no step down. Counting each skipped frame stepped
    /// Conker down to 1x over a few loads.
    #[test]
    fn auto_scale_ignores_a_single_hitch() {
        let mut a = AutoScale::new(3);
        let budget = ms(16.7);
        for _ in 0..200 {
            a.frame(ms(7.0), budget, false, Duration::ZERO);
        }
        for _ in 0..5 {
            // 120 ms frame, then the catch-up: lag jumps, then shrinks.
            a.frame(ms(120.0), budget, false, ms(103.0));
            for i in 0..8 {
                a.frame(ms(4.0), budget, true, ms(90.0 - 12.0 * i as f64));
            }
            for _ in 0..120 {
                a.frame(ms(7.0), budget, false, Duration::ZERO);
            }
        }
        assert_eq!(a.scale(), 3);
    }

    /// Conker: a scene costs the same at every scale (the game's own
    /// work). The step down doesn't lower the load, so Auto stops there
    /// and tolerates the overload instead of sinking to 1x — and climbs
    /// back once the scene has passed.
    #[test]
    fn auto_scale_stops_stepping_down_when_a_step_did_not_help() {
        let mut a = AutoScale::new(3);
        let budget = ms(16.7);
        for _ in 0..300 {
            a.frame(ms(7.0), budget, false, Duration::ZERO);
        }
        // 25 ms frames at any scale: emulation keeps falling behind until
        // the pacer gives the time up (past 250 ms) and starts over.
        // A heavy scene of ~10 s (the first tolerance).
        let mut lowest = 3;
        let mut lag = 0.0;
        for _ in 0..600 {
            lag = if lag > 250.0 { 0.0 } else { lag + 8.3 };
            a.frame(ms(25.0), budget, true, ms(lag));
            lowest = lowest.min(a.scale());
        }
        assert_eq!(lowest, 2, "one step, then tolerated");
        // The scene passes: back up (5 ms at any scale — even past 3x).
        for _ in 0..2400 {
            a.frame(ms(5.0), budget, false, Duration::ZERO);
        }
        assert!(a.scale() >= 3);
    }

    /// Conker's loading bursts (8 frames at ~40 ms, the same at every
    /// scale) every 5 s: Auto stays at 3x. Counted as overload they
    /// stepped it down and corrupted the probes until it sat at 1x.
    #[test]
    fn auto_scale_ignores_loading_bursts() {
        let mut a = AutoScale::new(3);
        let budget = ms(16.7);
        let mut lowest = 3;
        let mut lag = 0.0f64;
        for i in 0..3000 {
            // Every other burst is moderately slow (25 ms: under the hitch
            // line, so only the run length keeps it from counting).
            let burst = i % 300 >= 280 && i % 300 < 288;
            let heavy = (i / 300) % 2 == 0;
            let w = match (burst, heavy) {
                (false, _) => 7.0,
                (true, true) => 40.0,
                (true, false) => 25.0,
            };
            // Lag builds over the burst (every slow frame shown), then is
            // caught up: fast frames, every other one shown.
            let catching_up = !burst && lag > 0.0;
            lag = if burst { lag + w - 16.7 } else { (lag - 9.7).max(0.0) };
            a.frame(ms(w), budget, catching_up && i % 2 == 0, ms(lag));
            lowest = lowest.min(a.scale());
        }
        assert_eq!(lowest, 3);
    }

    /// The probe's verdict on measured loads: Conker's heavy scene fell
    /// 6% from 3x to 2x (not the scale), a busy host's drawing 41% from
    /// 4x to 3x (the scale).
    #[test]
    fn auto_scale_probe_judges_against_the_expected_saving() {
        let p = |from: u32, before: f64| Probe { from, before, skip_before: 0.0, left: 0, sum: 0.0, skipped: 0, n: 0 };
        let a = AutoScale::new(1);
        assert!(!a.helped(&p(3, 0.69), 0.65));
        assert!(!a.helped(&p(4, 0.67), 0.66));
        assert!(a.helped(&p(4, 1.84), 1.09));
        assert!(a.helped(&p(2, 1.0), 0.6));
    }

    /// A core whose drawing is on the host GPU (`with_cost`, a small
    /// share growing with the scale): light frames climb to the top
    /// scale — the pixel-count estimate kept the 3DS at 1x for good — and
    /// a step down that barely lowers the load is not scale-bound.
    #[test]
    fn auto_scale_with_a_flat_cost_climbs_to_the_top() {
        let budget = Duration::from_secs_f64(1.0 / 60.0);
        // ALBW's heavy scene on the GPU: ~6.5 ms of 16.7 at any scale.
        let mut a = AutoScale::with_cost(1, 0.1, 0.55);
        for _ in 0..2000 {
            a.frame(budget.mul_f64(0.39), budget, false, Duration::ZERO);
        }
        assert_eq!(a.scale(), MAX_UPSCALE);
        // The same frames with the pixel-count model never leave 1x.
        let mut n = AutoScale::new(1);
        for _ in 0..2000 {
            n.frame(budget.mul_f64(0.39), budget, false, Duration::ZERO);
        }
        assert_eq!(n.scale(), 1);
        let p = Probe { from: 4, before: 0.9, skip_before: 0.0, left: 0, sum: 0.0, skipped: 0, n: 0 };
        assert!(!a.helped(&p, 0.86), "4% lower is noise, not what a scale-bound step saves");
        assert!(a.helped(&p, 0.80), "11% lower is");
    }

    /// Conker's heavy scene at 4x: a quarter of the frames skipped. At 3x
    /// only a few are, but its loading catch-ups still come 3+ times a
    /// second, and the emulation thread's work is the same at both scales
    /// (the drawing that 4x adds runs on helper threads). The step stays:
    /// the skips fell. Judged on work alone it went back to 4x and ran
    /// the scene at ~46 fps.
    #[test]
    fn auto_scale_keeps_a_step_that_cut_the_skipped_frames() {
        let mut a = AutoScale::new(4);
        let budget = ms(16.7);
        for _ in 0..200 {
            a.frame(ms(11.0), budget, false, Duration::ZERO);
        }
        let mut i = 0u32;
        while a.scale() == 4 {
            // 4x: every 4th frame skipped, in separate episodes.
            a.frame(ms(11.0), budget, i % 4 == 0, ms(10.0));
            i += 1;
            assert!(i < 1000);
        }
        for i in 0..600 {
            // 3x: an episode of 1 skipped frame every 18 frames.
            a.frame(ms(11.0), budget, i % 18 == 0, ms(5.0));
        }
        assert_eq!(a.scale(), 3);
    }

    /// Resolution-bound overload (a busy host): the first step lowers the
    /// load but not enough, so it keeps stepping down until it fits.
    #[test]
    fn auto_scale_keeps_stepping_down_while_each_step_helps() {
        let mut a = AutoScale::new(4);
        let budget = ms(16.7);
        let cost = |s: u32| ms(2.0 + 1.8 * (s * s) as f64); // 31, 18, 9 ms
        for _ in 0..1500 {
            let s = a.scale();
            a.frame(cost(s), budget, false, Duration::ZERO);
        }
        assert_eq!(a.scale(), 2);
    }

    /// A stray catch-up every 2 s (a game loading data) doesn't keep
    /// Auto from climbing: Conker sat at 1x though 3x ran at 60 fps.
    #[test]
    fn auto_scale_climbs_despite_occasional_hitches() {
        let mut a = AutoScale::new(1);
        let budget = ms(16.7);
        for i in 0..6000 {
            a.frame(ms(2.0), budget, i % 120 == 0, Duration::ZERO);
        }
        assert_eq!(a.scale(), 4);
    }

    /// The worker applies the internal resolution between frames: a 2x
    /// session publishes 1280x960 pictures (skipped without the dump).
    #[test]
    fn session_publishes_upscaled_frames() {
        let game = PathBuf::from("F:/Games/Consoles/Nintendo/N64/Super Mario 64 (USA).zip");
        if !game.exists() {
            eprintln!("skipped: {} not found", game.display());
            return;
        }
        let dir = std::env::temp_dir().join(format!("aes_n64_up_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let copy = dir.join("sm64.zip");
        std::fs::copy(&game, &copy).unwrap();
        let s = Session::start(&copy).unwrap();
        s.set_upscale(2);
        s.set_turbo(true);
        let t = Instant::now();
        while s.frames().lock().unwrap().seq < 120 && t.elapsed() < Duration::from_secs(60) {
            std::thread::sleep(Duration::from_millis(10));
        }
        {
            let f = s.frames().lock().unwrap();
            assert!(f.seq >= 120, "frames are published");
            assert_eq!((f.w, f.h), (1280, 960));
        }
        drop(s);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Non-N64 files are refused by the loader — that refusal is what
    /// routes an unpinned N64 launch to RetroArch.
    #[test]
    fn load_refuses_non_n64_files() {
        let dir = std::env::temp_dir().join("aes_n64_load_test");
        let _ = std::fs::create_dir_all(&dir);
        let p = dir.join("notagame.z64");
        std::fs::write(&p, b"not an image").unwrap();
        assert!(load(&p).is_err());
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn sibling_saves_match_the_rom_stem() {
        let dir = std::env::temp_dir().join(format!("aes_n64_sib_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let rom = dir.join("Game (USA).zip");
        std::fs::write(&rom, b"x").unwrap();
        std::fs::write(dir.join("Game (USA).eeprom"), [0u8; 512]).unwrap();
        std::fs::write(dir.join("Game (USA).pak"), [0u8; 32768]).unwrap();
        std::fs::write(dir.join("Other.eeprom"), [0u8; 512]).unwrap();
        let mut found: Vec<String> =
            sibling_saves(&rom).iter().map(|p| p.file_name().unwrap().to_string_lossy().into_owned()).collect();
        found.sort();
        assert_eq!(found, ["Game (USA).eeprom", "Game (USA).pak"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The game's own accessory choice wins over the section default;
    /// unknown values fall back to it.
    #[test]
    fn accessory_choice_prefers_the_game() {
        assert_eq!(accessory_choice(None, ACC_RUMBLE), ACC_RUMBLE);
        assert_eq!(accessory_choice(Some(ACC_PAK), ACC_RUMBLE), ACC_PAK);
        assert_eq!(accessory_choice(Some(ACC_AUTO), ACC_NONE), ACC_AUTO);
        assert_eq!(accessory_choice(Some(9), ACC_NONE), ACC_NONE);
        assert_eq!(accessory_choice(None, 9), ACC_NONE);
    }

    /// Auto = Rumble Pak, except for games that save on the Controller
    /// Pak (no save chip, or notes already on the pak).
    #[test]
    fn auto_accessory_keeps_controller_pak_saves() {
        assert_eq!(resolve_accessory(ACC_AUTO, SaveType::Eeprom4k, false), Accessory::RumblePak);
        assert_eq!(resolve_accessory(ACC_AUTO, SaveType::None, false), Accessory::ControllerPak);
        assert_eq!(resolve_accessory(ACC_AUTO, SaveType::Sram, true), Accessory::ControllerPak);
        assert_eq!(resolve_accessory(ACC_PAK, SaveType::Sram, false), Accessory::ControllerPak);
        assert_eq!(resolve_accessory(ACC_RUMBLE, SaveType::None, true), Accessory::RumblePak);
        assert_eq!(resolve_accessory(ACC_NONE, SaveType::None, true), Accessory::None);
    }

    /// The meter averages the motor's on/off patterns into a strength and
    /// lets a single short pulse through for a few frames.
    #[test]
    fn rumble_meter_turns_pulses_into_a_level() {
        let mut m = RumbleMeter::default();
        let mut last = 0.0;
        for f in 0..16 {
            last = m.push(if f % 2 == 0 { 1.0 } else { 0.0 });
        }
        assert!((last - 0.5).abs() < 1e-6);
        m.clear();
        assert!(m.push(1.0) > 0.0);
        for _ in 0..RUMBLE_WINDOW - 1 {
            assert!(m.push(0.0) > 0.0, "a one-frame pulse is felt");
        }
        assert_eq!(m.push(0.0), 0.0);
        assert_eq!(m.push(7.0), 0.25, "duty is clamped");
    }

    /// Level → pad strength: off unless enabled and live (paused, view
    /// hidden, unfocused or ended = still), a floor so weak duty is felt,
    /// full at full duty, scaled by the user's strength.
    #[test]
    fn rumble_strength_maps_level_and_stops_when_not_live() {
        assert_eq!(rumble_strength(1.0, true, 1.0, true), 1.0);
        assert_eq!(rumble_strength(0.0, true, 1.0, true), 0.0);
        assert_eq!(rumble_strength(0.005, true, 1.0, true), 0.0);
        assert!((rumble_strength(0.25, true, 1.0, true) - 0.475).abs() < 1e-6);
        assert!((rumble_strength(1.0, true, 0.5, true) - 0.5).abs() < 1e-6);
        assert_eq!(rumble_strength(1.0, false, 1.0, true), 0.0, "disabled");
        assert_eq!(rumble_strength(1.0, true, 1.0, false), 0.0, "paused / hidden / unfocused");
        assert_eq!(rumble_strength(1.0, true, 0.0, true), 0.0);
        assert_eq!(rumble_strength(f32::NAN, true, 1.0, true), 0.0);
    }

    /// Stopping a session drops the motor level at once (the pad must not
    /// keep the last level while the worker winds down).
    #[test]
    fn stopping_the_session_stops_the_motor() {
        let s = Session::dummy(PathBuf::from("oot.z64"));
        s.pak.rumble.store(1.0f32.to_bits(), Ordering::Relaxed);
        assert_eq!(s.rumble_level(), 1.0);
        s.stop();
        assert_eq!(s.rumble_level(), 0.0);
        s.set_accessory(42);
        assert_eq!(s.accessory_choice(), ACC_NONE);
    }

    /// Test sessions keep their battery saves out of the user's data.
    #[test]
    fn test_saves_stay_in_a_temp_folder() {
        assert!(save_root().unwrap().starts_with(std::env::temp_dir()));
    }

    /// A real rumble game (skipped when absent): with the Rumble Pak in,
    /// the session reports it plugged and the motor level comes through
    /// once the game is played.
    #[test]
    #[ignore]
    fn rumble_reaches_the_session_on_a_real_game() {
        let game = PathBuf::from("F:/Games/Consoles/Nintendo/N64/Legend of Zelda, The - Ocarina of Time (USA).zip");
        if !game.exists() {
            eprintln!("skipped: {} not found", game.display());
            return;
        }
        let dir = std::env::temp_dir().join(format!("aes_n64_rumble_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let copy = dir.join("oot.zip");
        std::fs::copy(&game, &copy).unwrap();
        let s = Session::start(&copy).unwrap();
        s.set_accessory(ACC_RUMBLE);
        s.set_turbo(true);
        let (t, mut felt) = (Instant::now(), 0.0f32);
        loop {
            let f = s.frames().lock().unwrap().seq;
            if f >= 5000 || t.elapsed() > Duration::from_secs(240) {
                break;
            }
            let buttons = if f < 2400 {
                match f % 60 {
                    0..=4 => button::START,
                    30..=34 => button::A,
                    _ => 0,
                }
            } else {
                button::A | if (f / 90) % 2 == 0 { button::D_LEFT } else { 0 } | if f % 300 < 3 { button::Z } else { 0 }
            };
            s.set_pad(Pad { buttons, connected: true, ..Pad::default() });
            felt = felt.max(s.rumble_level());
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(s.accessory(), Accessory::RumblePak);
        assert!(felt > 0.0, "the game's motor never reached the session");
        s.set_paused(true);
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(s.rumble_level(), 0.0, "paused = still");
        drop(s);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// End to end on a real game (skipped when the local dump is
    /// absent): the worker publishes frames at 4:3 and a slot save holds
    /// a real picture.
    #[test]
    fn session_runs_a_real_game_and_its_states() {
        let game = PathBuf::from("F:/Games/Consoles/Nintendo/N64/Super Mario 64 (USA).zip");
        if !game.exists() {
            eprintln!("skipped: {} not found", game.display());
            return;
        }
        let dir = std::env::temp_dir().join(format!("aes_n64_run_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let copy = dir.join("sm64.zip");
        std::fs::copy(&game, &copy).unwrap();
        let s = Session::start(&copy).unwrap();
        s.set_turbo(true);
        let t = Instant::now();
        while s.frames().lock().unwrap().seq < 240 && t.elapsed() < Duration::from_secs(60) {
            std::thread::sleep(Duration::from_millis(10));
        }
        {
            let f = s.frames().lock().unwrap();
            assert!(f.seq >= 240, "frames are published");
            assert!((f.aspect - 4.0 / 3.0).abs() < 1e-6);
        }
        s.set_paused(true);
        std::thread::sleep(Duration::from_millis(100));
        s.request_state(StateReq::Save(9));
        let t = Instant::now();
        let msg = loop {
            if let Some(m) = s.take_state_msg() {
                break m;
            }
            assert!(t.elapsed() < Duration::from_secs(10));
            std::thread::sleep(Duration::from_millis(10));
        };
        assert!(msg.contains("saved"), "{msg}");
        let bytes = std::fs::read(psx::state_path(&copy, 9)).unwrap();
        let mut probe = load(&copy).unwrap();
        probe.load_state(psx::unpack_state(&bytes).1).unwrap();
        let (px, _, _) = probe.framebuffer();
        assert!(px.iter().any(|&p| p != px[0]), "the state holds a real picture");
        drop(s);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
