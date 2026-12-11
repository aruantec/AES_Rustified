//! Embedded AruanNEX Nintendo 3DS core — 3DS games run in-process. The
//! two screens are combined into one picture by the session's screen
//! layout (the same choices the RetroArch 3DS cores offer: top / bottom,
//! single screen, large + small, side by side, swappable), chosen per
//! game from the capture context menu and kept in the game's metadata.
//!
//! The core loads decrypted images (.3ds / .cci / .cxi / .cia / .3dsx);
//! a file it refuses ends the session with `load_error`, which an
//! unpinned launch turns into a RetroArch launch.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use aruannex::n3ds::console::N3ds;
use aruannex::n3ds::kernel::{BootOptions, Inputs, button};
use aruanpsx::buttons as b;

use crate::emulation::n64::AutoScale;
use crate::emulation::retro_layout::Layout;
use crate::emulation::psx::StateReq;
use crate::emulation::{psx, wgc, xenia};

/// The 3DS refresh rate (one top-screen V-blank).
const REFRESH_HZ: f64 = 59.831;

/// Highest internal resolution the menu offers (the core draws the 3D
/// at up to 8x; past 4x the cost far outgrows what a display shows).
pub const MAX_UPSCALE: u32 = 4;
/// `set_upscale(AUTO)`: the worker picks the scale from its own load.
pub const AUTO: u32 = 0;

/// `<data>/Emulators/3DS/AruanNEX/saves` — save data, extdata and the SD
/// card the games see. Tests use a folder in the temp dir: they must
/// never write into the user's saves.
pub fn save_root() -> PathBuf {
    if cfg!(test) {
        return std::env::temp_dir().join(format!("aes-3ds-test-saves-{}", std::process::id()));
    }
    crate::settings::data_root()
        .map(|p| p.join("Emulators").join("3DS").join("AruanNEX").join("saves"))
        .unwrap_or_else(|| std::env::temp_dir().join("aes-3ds-saves"))
}

/// `<data>/Emulators/3DS/AruanNEX/gpu_cache` — the GPU renderer's record
/// of the pipelines every game used, compiled again in the background at
/// the next start so no frame waits for a shader compile. Tests use a
/// temp folder.
pub fn gpu_cache_dir() -> PathBuf {
    if cfg!(test) {
        return std::env::temp_dir().join(format!("aes-3ds-test-gpu-cache-{}", std::process::id()));
    }
    crate::settings::data_root()
        .map(|p| p.join("Emulators").join("3DS").join("AruanNEX").join("gpu_cache"))
        .unwrap_or_else(|| std::env::temp_dir().join("aes-3ds-gpu-cache"))
}

/// Load a game (the worker's first step — a file that is no 3DS game,
/// or an encrypted one, fails here).
pub fn load(game: &Path) -> Result<N3ds, String> {
    let opts = BootOptions { save_root: save_root(), ..Default::default() };
    N3ds::load(game, opts).map_err(|e| format!("AruanNEX can't run this game: {e}"))
}

/// Layout + swap packed in one byte (bit 7 = swapped) — the form
/// `settings::Emulation::three_ds_layout` keeps it in.
pub fn pack_layout(l: Layout, swapped: bool) -> u8 {
    Layout::ALL.iter().position(|&x| x == l).unwrap_or(0) as u8 | (swapped as u8) << 7
}

pub fn unpack_layout(v: u8) -> (Layout, bool) {
    (Layout::ALL[((v & 0x7F) as usize).min(3)], v & 0x80 != 0)
}

/// A screen's spot in the composed picture: x, y, width, height.
type Spot = (usize, usize, usize, usize);

/// Size of the composed picture relative to the native one for screens
/// drawn at internal scale `k`. Every layout but Large shows the screens
/// at their own pixels (k). Large keeps its proportions (the small screen
/// a third of the large one's height) at the smallest size where the
/// small screen is a whole-pixel box average of its own pixels — `k / d`
/// with d the largest of 1, 2, 3 dividing k — so a one-pixel stroke of
/// the native screen still covers whole output pixels at full strength,
/// and the large screen is never shrunk: 1x, 2x, 3x -> the native size
/// (large screen 3x, 1.5x, 1x of its pixels; small 1:1, 2:1, 3:1 boxes),
/// 4x -> twice it (large 1.5x, small 2:1).
pub fn canvas_scale(layout: Layout, k: usize) -> usize {
    let k = k.max(1);
    if layout != Layout::Large {
        return k;
    }
    let d = [3, 2, 1].into_iter().find(|d| k % d == 0).unwrap_or(1);
    k / d
}

/// The composed picture's size and where each screen lands (None when the
/// layout hides it) for screens drawn at internal scale `k`. `compose`
/// draws by it and `touch_point` reads it, so the two can't disagree;
/// every spot scales with `canvas_scale`, so the touch mapping (which
/// works in fractions of the picture) is the same at every scale.
///
/// Large + small: the large screen is drawn at exactly 3x and the small
/// one at its own pixels (at 1x), docked at the lower right — a third of
/// the large one's height, and no pixel of it lost before the display
/// scales the whole picture. (The old half-size copy dropped every other
/// pixel and made text unreadable; any non-box downscale here halves the
/// brightness of one-pixel strokes.)
fn places(layout: Layout, swapped: bool, k: usize) -> (usize, usize, Option<Spot>, Option<Spot>) {
    let c = canvas_scale(layout, k);
    let (w, h, a, b) = native_places(layout, swapped);
    let s = |p: Option<Spot>| p.map(|(x, y, w, h)| (x * c, y * c, w * c, h * c));
    (w * c, h * c, s(a), s(b))
}

/// `places` of the native screens.
fn native_places(layout: Layout, swapped: bool) -> (usize, usize, Option<Spot>, Option<Spot>) {
    const TOP: (usize, usize) = (400, 240);
    const BOTTOM: (usize, usize) = (320, 240);
    let (main, sub) = if swapped { (BOTTOM, TOP) } else { (TOP, BOTTOM) };
    let (w, h, m, s): (usize, usize, Spot, Option<Spot>) = match layout {
        Layout::Default => (400, 480, ((400 - main.0) / 2, 0, main.0, 240), Some(((400 - sub.0) / 2, 240, sub.0, 240))),
        Layout::Single => (main.0, 240, (0, 0, main.0, 240), None),
        Layout::Large => {
            let (mw, mh) = (main.0 * 3, main.1 * 3);
            let (sw, sh) = sub;
            (mw + sw, mh, (0, 0, mw, mh), Some((mw, mh - sh, sw, sh)))
        }
        Layout::SideBySide => (720, 240, (0, 0, main.0, 240), Some((main.0, 0, sub.0, 240))),
    };
    if swapped { (w, h, s, Some(m)) } else { (w, h, Some(m), s) }
}

/// One frame of the two screens drawn at internal scale `k` (top 400k x
/// 240k, bottom 320k x 240k, RGBA with red in the low byte) as a single
/// 0x00RRGGBB picture for the layout.
pub fn compose(top: &[u32], bottom: &[u32], k: usize, layout: Layout, swapped: bool) -> (Vec<u32>, usize, usize) {
    let k = k.max(1);
    let (w, h, top_at, bottom_at) = places(layout, swapped, k);
    let mut out = vec![0u32; w * h];
    for (src, sw, at) in [(top, 400 * k, top_at), (bottom, 320 * k, bottom_at)] {
        if let Some(at) = at {
            draw_screen(&mut out, w, src, sw, 240 * k, at);
        }
    }
    (out, w, h)
}

/// The screens at their native size (a box average of each k x k block)
/// — savestate previews stay small at every scale.
fn native_screens(top: &[u32], bottom: &[u32], k: usize) -> (Vec<u32>, Vec<u32>) {
    let k = k.max(1);
    let down = |src: &[u32], w: usize| -> Vec<u32> {
        let mut out = vec![0u32; w * 240];
        draw_screen_rgba(&mut out, w, src, w * k, 240 * k, (0, 0, w, 240));
        out
    };
    (down(top, 400), down(bottom, 320))
}

/// `draw_screen` keeping RGBA (red low) instead of 0x00RRGGBB.
fn draw_screen_rgba(out: &mut [u32], ow: usize, src: &[u32], sw: usize, sh: usize, at: Spot) {
    draw_screen(out, ow, src, sw, sh, at);
    let (x0, y0, dw, dh) = at;
    for y in y0..y0 + dh {
        for p in &mut out[y * ow + x0..][..dw] {
            *p = (*p & 0xFF) << 16 | (*p & 0xFF00) | (*p >> 16) & 0xFF | 0xFF00_0000;
        }
    }
}

/// Draw one screen into its spot: a plain copy at 1x, pixel replication
/// at whole multiples, a box average at whole fractions, else an
/// area-weighted resample (every source pixel counts by how much of the
/// output pixel it covers — no dropped pixels, so thin text strokes
/// survive a downscale). Large pictures are drawn on several threads.
fn draw_screen(out: &mut [u32], ow: usize, src: &[u32], sw: usize, sh: usize, (x0, y0, dw, dh): Spot) {
    let rgb = |p: u32| (p & 0xFF) << 16 | (p & 0xFF00) | (p >> 16) & 0xFF;
    if src.len() < sw * sh || dw == 0 || dh == 0 {
        return;
    }
    let region = &mut out[y0 * ow..(y0 + dh) * ow];
    if dw % sw == 0 && dh % sh == 0 && dw / sw == dh / sh {
        let k = dw / sw;
        rows_par(region, ow, &|y, dst| {
            let row = &src[(y / k) * sw..][..sw];
            for (x, d) in dst[x0..x0 + dw].iter_mut().enumerate() {
                *d = rgb(row[x / k]);
            }
        });
        return;
    }
    if sw % dw == 0 && sh % dh == 0 && sw / dw == sh / dh {
        let d = sw / dw;
        let (n, half) = ((d * d) as u32, (d * d) as u32 / 2);
        rows_par(region, ow, &|y, dst| {
            for (x, o) in dst[x0..x0 + dw].iter_mut().enumerate() {
                let mut acc = [0u32; 3];
                for sy in y * d..y * d + d {
                    for &p in &src[sy * sw + x * d..][..d] {
                        acc[0] += p & 0xFF;
                        acc[1] += p >> 8 & 0xFF;
                        acc[2] += p >> 16 & 0xFF;
                    }
                }
                let c = |v: u32| (v + half) / n;
                *o = c(acc[0]) << 16 | c(acc[1]) << 8 | c(acc[2]);
            }
        });
        return;
    }
    // Per output column/row: the source spans it covers, with weights in
    // 1/256 (each list sums to 256).
    let spans = |n_src: usize, n_dst: usize| -> Vec<Vec<(usize, u32)>> {
        let step = n_src as f64 / n_dst as f64;
        (0..n_dst)
            .map(|d| {
                let (a, b) = (d as f64 * step, (d + 1) as f64 * step);
                let mut v: Vec<(usize, u32)> = Vec::new();
                let mut i = a.floor() as usize;
                while (i as f64) < b && i < n_src {
                    let cover = (b.min(i as f64 + 1.0) - a.max(i as f64)) / step;
                    let w = (cover * 256.0).round() as u32;
                    if w > 0 {
                        v.push((i, w));
                    }
                    i += 1;
                }
                let sum: u32 = v.iter().map(|p| p.1).sum();
                if let Some(l) = v.last_mut() {
                    l.1 = (l.1 + 256).saturating_sub(sum);
                }
                v
            })
            .collect()
    };
    let (cols, rows) = (spans(sw, dw), spans(sh, dh));
    rows_par(region, ow, &|y, dst| {
        for (x, cx) in cols.iter().enumerate() {
            let mut acc = [0u32; 3];
            for &(sy, wy) in &rows[y] {
                let row = &src[sy * sw..];
                for &(sx, wx) in cx {
                    let p = row[sx];
                    let wgt = wy * wx;
                    acc[0] += (p & 0xFF) * wgt;
                    acc[1] += (p >> 8 & 0xFF) * wgt;
                    acc[2] += (p >> 16 & 0xFF) * wgt;
                }
            }
            let c = |v: u32| ((v + 32768) >> 16).min(255);
            dst[x0 + x] = c(acc[0]) << 16 | c(acc[1]) << 8 | c(acc[2]);
        }
    });
}

/// `f(row, pixels of that row)` for every row of `region` (rows `ow`
/// wide), spread over a few threads when there are many pixels.
fn rows_par(region: &mut [u32], ow: usize, f: &(dyn Fn(usize, &mut [u32]) + Sync)) {
    let rows = region.len() / ow.max(1);
    let threads = if region.len() < 200_000 {
        1
    } else {
        std::thread::available_parallelism().map_or(1, |n| n.get()).clamp(1, 8)
    };
    if threads == 1 {
        for (y, r) in region.chunks_mut(ow).enumerate() {
            f(y, r);
        }
        return;
    }
    let per = rows.div_ceil(threads);
    std::thread::scope(|s| {
        for (t, part) in region.chunks_mut(per * ow).enumerate() {
            s.spawn(move || {
                for (i, r) in part.chunks_mut(ow).enumerate() {
                    f(t * per + i, r);
                }
            });
        }
    });
}

/// A point of the composed picture, as fractions (0..1) of its width and
/// height, to a bottom-screen pixel (native, 320x240) — None when it lies
/// off that screen. The same at every internal scale.
pub fn touch_point(layout: Layout, swapped: bool, u: f32, v: f32) -> Option<(u16, u16)> {
    let (w, h, _, bottom) = places(layout, swapped, 1);
    let (x0, y0, bw, bh) = bottom?;
    let (px, py) = (u * w as f32 - x0 as f32, v * h as f32 - y0 as f32);
    let (x, y) = (px * 320.0 / bw as f32, py * 240.0 / bh as f32);
    (x >= 0.0 && y >= 0.0 && x < 320.0 && y < 240.0).then(|| (x as u16, y as u16))
}

/// PSX-pad bits (keyboard + gamepad buttons) → the 3DS buttons, by
/// position: Circle / Cross / Triangle / Square are A / B / X / Y (X / Z
/// / S / A on the keyboard), L1 / R1 are L / R (Q / W).
pub fn pad_buttons(bits: u16) -> u32 {
    let mut keys = 0u32;
    for (m, v) in [
        (b::RIGHT, button::RIGHT),
        (b::LEFT, button::LEFT),
        (b::DOWN, button::DOWN),
        (b::UP, button::UP),
        (b::CIRCLE, button::A),
        (b::CROSS, button::B),
        (b::TRIANGLE, button::X),
        (b::SQUARE, button::Y),
        (b::L1, button::L),
        (b::R1, button::R),
        (b::START, button::START),
        (b::SELECT, button::SELECT),
    ] {
        if bits & m != 0 {
            keys |= v;
        }
    }
    keys
}

/// Buttons and the circle pad in one word: buttons in the low 32 bits,
/// x / y as i16 above them.
fn pack_pad(buttons: u32, x: i16, y: i16) -> u64 {
    buttons as u64 | (x as u16 as u64) << 32 | (y as u16 as u64) << 48
}

fn unpack_pad(v: u64) -> Inputs {
    Inputs {
        buttons: v as u32,
        circle: ((v >> 32) as u16 as i16, (v >> 48) as u16 as i16),
        ..Default::default()
    }
}

struct Shared {
    status: xenia::Status,
    loaded: bool,
}

/// A running embedded 3DS.
pub struct Session {
    pub game: PathBuf,
    status: Arc<Mutex<Shared>>,
    frames: Arc<Mutex<wgc::FrameSlot>>,
    gpu: Arc<wgc::GpuState>,
    render: Arc<wgc::RenderShared>,
    stop: Arc<AtomicBool>,
    paused: Arc<AtomicBool>,
    pad: Arc<AtomicU64>,
    turbo: Arc<AtomicBool>,
    layout: Arc<AtomicU8>,
    /// Touch point: bit 31 = touching, x << 16 | y.
    touch: Arc<AtomicU32>,
    state_req: Arc<Mutex<Option<StateReq>>>,
    state_msg: Arc<Mutex<Option<String>>>,
    /// F9: write a debug dump between frames (`write_dump`).
    dump_req: Arc<AtomicBool>,
    /// Internal resolution setting (`AUTO` or 1..=`MAX_UPSCALE`), and the
    /// scale the worker draws at right now.
    upscale: Arc<AtomicU32>,
    active: Arc<AtomicU32>,
    /// The core draws on the host GPU (else its software renderer).
    on_gpu: Arc<AtomicBool>,
    quick_slot: AtomicU8,
    pub gamepad: psx::Gamepad,
    worker: Option<JoinHandle<()>>,
}

impl Session {
    /// Start the worker, which loads the game itself: the session (and
    /// the game viewport) exists at once.
    /// `layout` = the section's packed screen layout (`pack_layout`).
    pub fn start(game: &Path, layout: u8) -> Result<Self, String> {
        let status = Arc::new(Mutex::new(Shared { status: xenia::Status::Resolving, loaded: false }));
        let frames = Arc::new(Mutex::new(wgc::FrameSlot::default()));
        let gpu = Arc::new(wgc::GpuState::default());
        let render = Arc::new(wgc::RenderShared::default());
        let stop = Arc::new(AtomicBool::new(false));
        let paused = Arc::new(AtomicBool::new(false));
        let pad = Arc::new(AtomicU64::new(0));
        let turbo = Arc::new(AtomicBool::new(false));
        let layout = Arc::new(AtomicU8::new(layout));
        let touch = Arc::new(AtomicU32::new(0));
        let state_req: Arc<Mutex<Option<StateReq>>> = Arc::new(Mutex::new(None));
        let state_msg: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let dump_req = Arc::new(AtomicBool::new(false));
        let upscale = Arc::new(AtomicU32::new(AUTO));
        let active = Arc::new(AtomicU32::new(1));
        let on_gpu = Arc::new(AtomicBool::new(false));
        // The GPU renderer's device and shaders get ready while the game
        // loads (seconds on a cold driver cache), not on the first frame.
        if want_gpu() {
            // Before the device opens (once per process); later sessions
            // keep the first dir.
            aruannex::n3ds::gpu::host::set_gpu_cache_dir(Some(gpu_cache_dir()));
            let _ = std::thread::Builder::new().name("aes-3ds-gpu".into()).spawn(|| {
                if let Err(e) = aruannex::n3ds::gpu::host::warm_up() {
                    note(&format!("3ds: no GPU renderer: {e}"));
                }
            });
        }
        let w = Worker {
            game: game.to_path_buf(),
            status: status.clone(),
            frames: frames.clone(),
            gpu: gpu.clone(),
            render: render.clone(),
            stop: stop.clone(),
            paused: paused.clone(),
            pad: pad.clone(),
            turbo: turbo.clone(),
            layout: layout.clone(),
            touch: touch.clone(),
            state_req: state_req.clone(),
            state_msg: state_msg.clone(),
            dump_req: dump_req.clone(),
            upscale: upscale.clone(),
            active: active.clone(),
            on_gpu: on_gpu.clone(),
        };
        let worker = std::thread::Builder::new()
            .name("aes-3ds".into())
            .spawn(move || match load(&w.game) {
                Ok(emu) => run(emu, w),
                Err(e) => w.status.lock().unwrap_or_else(|p| p.into_inner()).status = xenia::Status::Failed(e),
            })
            .map_err(|e| format!("3DS worker spawn failed: {e}"))?;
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
            layout,
            touch,
            state_req,
            state_msg,
            dump_req,
            upscale,
            active,
            on_gpu,
            quick_slot: AtomicU8::new(1),
            gamepad: psx::Gamepad::new(),
            worker: Some(worker),
        })
    }

    pub fn status(&self) -> xenia::Status {
        self.status.lock().unwrap_or_else(|p| p.into_inner()).status.clone()
    }

    /// The loader's refusal, once the worker gave up on the file.
    pub fn load_error(&self) -> Option<String> {
        let sh = self.status.lock().unwrap_or_else(|p| p.into_inner());
        match &sh.status {
            xenia::Status::Failed(e) if !sh.loaded => Some(e.clone()),
            _ => None,
        }
    }

    pub fn loaded(&self) -> bool {
        self.status.lock().unwrap_or_else(|p| p.into_inner()).loaded
    }

    pub fn frames(&self) -> &Arc<Mutex<wgc::FrameSlot>> {
        &self.frames
    }

    pub fn gpu_state(&self) -> &Arc<wgc::GpuState> {
        &self.gpu
    }

    pub fn render(&self) -> &Arc<wgc::RenderShared> {
        &self.render
    }

    pub fn stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
        self.paused.store(false, Ordering::Relaxed);
    }

    pub fn set_paused(&self, on: bool) -> bool {
        self.paused.store(on, Ordering::Relaxed);
        true
    }

    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::Relaxed)
    }

    /// Buttons (`pad_buttons`) and the circle pad (-0x9C..0x9C, +y up).
    pub fn set_pad(&self, buttons: u32, circle: (i16, i16)) {
        self.pad.store(pack_pad(buttons, circle.0, circle.1), Ordering::Relaxed);
    }

    /// The stylus on the bottom screen (its pixels, origin top-left), or
    /// lifted.
    pub fn set_touch(&self, at: Option<(u16, u16)>) {
        let v = at.map_or(0, |(x, y)| 1 << 31 | (x as u32) << 16 | y as u32);
        self.touch.store(v, Ordering::Relaxed);
    }

    /// Save / load a slot (between frames, by the worker).
    pub fn request_state(&self, req: StateReq) {
        *self.state_req.lock().unwrap_or_else(|p| p.into_inner()) = Some(req);
    }

    /// F9: ask the worker for a debug dump (its path comes back through
    /// `take_state_msg`).
    pub fn request_dump(&self) {
        self.dump_req.store(true, Ordering::Relaxed);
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

    pub fn set_turbo(&self, on: bool) {
        self.turbo.store(on, Ordering::Relaxed);
    }

    /// Internal resolution of the 3D drawing, clamped to `MAX_UPSCALE`
    /// (1 = native), or `AUTO` to let the worker follow its load.
    pub fn set_upscale(&self, n: u32) {
        let n = if n == AUTO { AUTO } else { n.min(MAX_UPSCALE) };
        self.upscale.store(n, Ordering::Relaxed);
    }

    /// The scale the worker is drawing at right now.
    pub fn active_upscale(&self) -> u32 {
        self.active.load(Ordering::Relaxed)
    }

    /// The screen layout and whether the screens are swapped.
    pub fn layout(&self) -> (Layout, bool) {
        unpack_layout(self.layout.load(Ordering::Relaxed))
    }

    /// Change the layout live (the caller keeps it in the settings).
    pub fn set_layout(&self, l: Layout, swapped: bool) {
        self.layout.store(pack_layout(l, swapped), Ordering::Relaxed);
    }

    /// The core draws on the host GPU (the stats overlay says so).
    pub fn gpu_active(&self) -> bool {
        self.on_gpu.load(Ordering::Relaxed)
    }

    pub fn finished(&mut self) -> bool {
        matches!(self.status(), xenia::Status::Exited | xenia::Status::Failed(_))
            || self.worker.as_ref().is_some_and(|w| w.is_finished())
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

struct Worker {
    game: PathBuf,
    status: Arc<Mutex<Shared>>,
    frames: Arc<Mutex<wgc::FrameSlot>>,
    gpu: Arc<wgc::GpuState>,
    render: Arc<wgc::RenderShared>,
    stop: Arc<AtomicBool>,
    paused: Arc<AtomicBool>,
    pad: Arc<AtomicU64>,
    turbo: Arc<AtomicBool>,
    layout: Arc<AtomicU8>,
    touch: Arc<AtomicU32>,
    state_req: Arc<Mutex<Option<StateReq>>>,
    state_msg: Arc<Mutex<Option<String>>>,
    dump_req: Arc<AtomicBool>,
    upscale: Arc<AtomicU32>,
    active: Arc<AtomicU32>,
    on_gpu: Arc<AtomicBool>,
}

/// A line for session.log — on stderr in tests, which must never write
/// into the user's data folder.
fn note(msg: &str) {
    if cfg!(test) {
        eprintln!("{msg}");
    } else {
        xenia::session_log(msg);
    }
}

/// The 3DS draws on the host GPU unless `AES_3DS_RENDERER=software` (the
/// software renderer is the reference, and the fallback when there is no
/// usable GPU).
fn want_gpu() -> bool {
    !std::env::var("AES_3DS_RENDERER").is_ok_and(|v| v.eq_ignore_ascii_case("software"))
}

/// Whether a frame counts as skipped for Auto: not shown AND emulation
/// really behind. 30 Hz scenes (Star Fox 64's hangar) alternate a heavy
/// frame holding all the drawing (~21 ms) with a nearly empty one
/// (~3.5 ms) that lands too close to the heavy one to be shown — at any
/// scale, with emulation on time and not a sample of audio lost. Counted
/// as catching up, they stepped Auto from 4x down to 1x.
fn catching_up(show: bool, lag: Duration, budget: Duration) -> bool {
    !show && lag > budget / 2
}

/// Share of the 3DS's frame work that grows with the internal scale, per
/// renderer (`AutoScale::with_cost`). Software: the drawing, ~3.5-4x per
/// step from 1x to 2x. GPU: measured flat in all six local games from 1x
/// to 4x (ALBW's heavy scene 152-156 fps uncapped at every scale); what
/// grows is the screens' read-back and composition, a few percent.
const SOFTWARE_DRAW_SHARE: f64 = 1.0;
const GPU_DRAW_SHARE: f64 = 0.1;
/// Predicted load Auto climbs under: the pixel-bound default (0.55)
/// keeps a wide margin because that prediction is rough; on the GPU the
/// next scale costs nearly the same (ALBW's heavy scene: 0.6 at 3x, full
/// speed at 4x), so it may climb closer to the step-down threshold (0.85).
const SOFTWARE_TARGET: f64 = 0.55;
const GPU_TARGET: f64 = 0.75;

/// The worker's internal resolution: a fixed setting, or Auto — the
/// N64 core's `AutoScale` fed with this worker's pacing outcome (frames
/// skipped while catching up, lag behind the wall clock) and work time.
/// Auto starts at native: the 3DS's drawing is heavy, and a start above
/// what the host keeps up with would cost an audible gap before the
/// first step down.
#[derive(Default)]
struct ScaleCtl {
    auto: Option<AutoScale>,
    /// The renderer Auto's cost model is for (true = GPU).
    gpu: bool,
}

impl ScaleCtl {
    /// The scale to draw the next frame at for `setting`, drawing on the
    /// GPU or not (a change of renderer starts Auto over).
    fn pick(&mut self, setting: u32, gpu: bool) -> u32 {
        if gpu != self.gpu {
            self.gpu = gpu;
            self.auto = None;
        }
        if setting == AUTO {
            let (share, target) = if gpu { (GPU_DRAW_SHARE, GPU_TARGET) } else { (SOFTWARE_DRAW_SHARE, SOFTWARE_TARGET) };
            self.auto.get_or_insert_with(|| AutoScale::with_cost(1, share, target)).scale()
        } else {
            self.auto = None;
            setting.clamp(1, MAX_UPSCALE)
        }
    }

    /// One frame's outcome (Auto only).
    fn frame(&mut self, work: Duration, budget: Duration, skipped: bool, lag: Duration) {
        if let Some(a) = self.auto.as_mut() {
            a.frame(work, budget, skipped, lag);
        }
    }
}

/// F9: everything needed to look at a frame offline, in
/// `%TEMP%/aes_3ds_dumps/<game>_<unix>/` — `core.state` (loads into the
/// core like a slot's state), `frame.png` (the composed screens as shown),
/// `top.png` / `bottom.png` at the internal scale, and `report.txt` (the
/// kernel's report: threads, waits, services, last notes).
fn write_dump(emu: &N3ds, game: &Path, layout: (Layout, bool)) -> std::io::Result<PathBuf> {
    let stem = game.file_stem().map_or("game".into(), |s| s.to_string_lossy().into_owned());
    let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let dir = std::env::temp_dir().join("aes_3ds_dumps").join(format!("{stem}_{secs}"));
    std::fs::create_dir_all(&dir)?;
    std::fs::write(dir.join("core.state"), emu.save_state())?;
    let png = |name: &str, (px, w, h): (Vec<u32>, usize, usize)| -> std::io::Result<()> {
        let bytes = psx::encode_png(&px, w, h).ok_or_else(|| std::io::Error::other("png encode"))?;
        std::fs::write(dir.join(name), bytes)
    };
    let s = emu.screens();
    let k = s.scale as usize;
    png("frame.png", compose(&s.top, &s.bottom, k, layout.0, layout.1))?;
    png("top.png", compose(&s.top, &s.bottom, k, Layout::Single, false))?;
    png("bottom.png", compose(&s.top, &s.bottom, k, Layout::Single, true))?;
    let report = format!(
        "game: {}
layout: {:?}{}
internal resolution: {k}x

{}",
        game.display(),
        layout.0,
        if layout.1 { " (swapped)" } else { "" },
        emu.sys.report()
    );
    std::fs::write(dir.join("report.txt"), report)?;
    Ok(dir)
}

/// Savestates use the shared container (`AESSTATE` + PNG of the composed
/// screens + the core's state) next to the game as `<game>.state<N>`.
fn handle_state(emu: &mut N3ds, game: &Path, req: StateReq, layout: (Layout, bool)) -> String {
    match req {
        StateReq::Save(n) => {
            // The preview at native size, whatever the internal scale.
            let s = emu.screens();
            let (top, bottom) = native_screens(&s.top, &s.bottom, s.scale as usize);
            let (px, w, h) = compose(&top, &bottom, 1, layout.0, layout.1);
            let png = psx::encode_png(&px, w, h).unwrap_or_default();
            let bytes = psx::pack_state(&png, &emu.save_state());
            match psx::write_atomic(&psx::state_path(game, n), &bytes) {
                Ok(()) => format!("State saved to slot {n}"),
                Err(e) => format!("Save state failed: {e}"),
            }
        }
        // `N3ds::load_state` checks everything before applying it.
        StateReq::Load(n) => match std::fs::read(psx::state_path(game, n)) {
            Err(_) => format!("Slot {n} is empty"),
            Ok(bytes) => match emu.load_state(psx::unpack_state(&bytes).1) {
                Ok(()) => format!("State loaded from slot {n}"),
                Err(e) => format!("Load state failed: {e}"),
            },
        },
    }
}

/// Composes the screens into the layout's picture and hands it to the
/// view, on its own thread: at 4x that is ~3 ms a frame (a 1600x1920
/// picture built and converted) the emulation thread no longer waits
/// for — the next frame is emulated meanwhile. Latest frame wins: a
/// frame that arrives while the previous one is still being composed
/// replaces any waiting one.
struct Publisher {
    mailbox: Arc<(Mutex<Option<aruannex::n3ds::gpu::Screens>>, std::sync::Condvar)>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Publisher {
    fn new(w: &Worker) -> Publisher {
        let mailbox: Arc<(Mutex<Option<aruannex::n3ds::gpu::Screens>>, std::sync::Condvar)> = Arc::default();
        let stop = Arc::new(AtomicBool::new(false));
        let (mb, st) = (mailbox.clone(), stop.clone());
        let (frames, render, layout, gpu) = (w.frames.clone(), w.render.clone(), w.layout.clone(), w.gpu.clone());
        let thread = std::thread::Builder::new()
            .name("aes-3ds-publish".into())
            .spawn(move || {
                let mut scratch = Vec::new();
                loop {
                    let s = {
                        let mut g = mb.0.lock().unwrap_or_else(|p| p.into_inner());
                        loop {
                            if let Some(s) = g.take() {
                                break s;
                            }
                            if st.load(Ordering::Relaxed) {
                                return;
                            }
                            g = mb.1.wait(g).unwrap_or_else(|p| p.into_inner());
                        }
                    };
                    let (l, sw) = unpack_layout(layout.load(Ordering::Relaxed));
                    let (px, w, h) = compose(&s.top, &s.bottom, s.scale as usize, l, sw);
                    psx::publish_frame(&frames, &render, &px, w, h, &mut scratch, w as f32 / h as f32);
                    gpu.arrived.fetch_add(1, Ordering::Relaxed);
                }
            })
            .ok();
        Publisher { mailbox, stop, thread }
    }

    /// Hands a frame over (replacing one still waiting).
    fn send(&self, s: aruannex::n3ds::gpu::Screens) {
        *self.mailbox.0.lock().unwrap_or_else(|p| p.into_inner()) = Some(s);
        self.mailbox.1.notify_one();
    }
}

impl Drop for Publisher {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        {
            let _g = self.mailbox.0.lock().unwrap_or_else(|p| p.into_inner());
            self.mailbox.1.notify_one();
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// Audio / pacing diagnostics (`AES_3DS_AQLOG`): `1` = session.log, any
/// other value = a file path to append to. Every 300 frames: the audio
/// queue's low point, underruns, silence padded, samples trimmed off an
/// overfull queue, frames skipped while catching up, samples pushed, the
/// longest frame's work, the scale and the renderer.
struct AqLog {
    to: Option<String>,
    qmin: usize,
    trimmed: usize,
    skipped: u32,
    pushed: usize,
    wmax: Duration,
    /// Time spent publishing frames (screens read back + composed).
    publish: Duration,
    load: f64,
    /// When the window of 300 frames began (emulated frames per second).
    since: std::time::Instant,
}

impl AqLog {
    fn new() -> Self {
        AqLog {
            to: std::env::var("AES_3DS_AQLOG").ok(),
            qmin: usize::MAX,
            trimmed: 0,
            skipped: 0,
            pushed: 0,
            wmax: Duration::ZERO,
            publish: Duration::ZERO,
            load: f64::NAN,
            since: std::time::Instant::now(),
        }
    }

    fn line(&mut self, frame: u64, scale: u32, gpu: bool) {
        let Some(to) = &self.to else { return };
        let msg = format!(
            "3ds aq f={frame} qmin={} underrun={} padded={} trimmed={} skipped={} pushed={} wmax={:.1}ms publish={:.2}ms/frame load={:.2} emu={:.1}fps scale={scale} {}",
            self.qmin,
            psx::AUDIO_UNDERRUNS.swap(0, Ordering::Relaxed),
            psx::AUDIO_PADDED.swap(0, Ordering::Relaxed),
            self.trimmed,
            self.skipped,
            self.pushed,
            self.wmax.as_secs_f64() * 1000.0,
            self.publish.as_secs_f64() * 1000.0 / 300.0,
            self.load,
            300.0 / self.since.elapsed().as_secs_f64(),
            if gpu { "gpu" } else { "software" }
        );
        if to == "1" {
            note(&msg);
        } else if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(to) {
            use std::io::Write;
            let _ = writeln!(f, "{msg}");
        }
        (self.qmin, self.trimmed, self.skipped, self.pushed, self.wmax) = (usize::MAX, 0, 0, 0, Duration::ZERO);
        self.publish = Duration::ZERO;
        self.since = std::time::Instant::now();
    }
}

/// The emulation worker — one `run_frame` per paced tick, audio ~100ms
/// ahead of wallclock like the other cores.
fn run(mut emu: N3ds, w: Worker) {
    if want_gpu() {
        match emu.set_renderer(aruannex::n3ds::gpu::Renderer::Gpu) {
            Ok(()) => {
                // The pipelines this game used before are being compiled
                // since the load; from a warm driver cache that is done
                // already, after a driver update or from a new install
                // path it takes ~1-2 s — spent here, behind the loading
                // card, instead of leaving draws out while the game runs.
                let t = std::time::Instant::now();
                let ready = aruannex::n3ds::gpu::host::wait_title_pipelines(Duration::from_secs(10));
                note(&format!(
                    "3ds: drawing on the GPU ({}), pipelines {} in {} ms",
                    emu.sys.gx.pica.gpu_adapter().unwrap_or_default(),
                    if ready { "ready" } else { "still compiling" },
                    t.elapsed().as_millis()
                ))
            }
            Err(e) => note(&format!("3ds: software renderer ({e})")),
        }
    }
    // Real-game tests: `AES_3DS_STATE=<file>` (a slot's `.stateN`) starts
    // the session from that savestate.
    #[cfg(test)]
    if let Some(p) = std::env::var_os("AES_3DS_STATE") {
        let bytes = std::fs::read(&p).expect("AES_3DS_STATE is readable");
        emu.load_state(psx::unpack_state(&bytes).1).expect("AES_3DS_STATE loads");
    }
    let audio: psx::AudioQueue = Arc::new(Mutex::new(std::collections::VecDeque::with_capacity(16384)));
    let _stream = psx::start_audio(audio.clone(), aruannex::n3ds::console::AUDIO_HZ as f64);
    // ~150ms of stereo pairs at the DSP's output rate.
    let max_q = aruannex::n3ds::console::AUDIO_HZ as usize * 15 / 100;
    {
        let mut sh = w.status.lock().unwrap_or_else(|p| p.into_inner());
        sh.loaded = true;
        sh.status = xenia::Status::Capturing;
    }
    let publisher = Publisher::new(&w);
    let mut pacer = psx::Pacer::new();
    let mut scale = ScaleCtl::default();
    let budget = Duration::from_secs_f64(1.0 / REFRESH_HZ);
    let mut aq = AqLog::new();
    let mut frame_no = 0u64;
    while !w.stop.load(Ordering::Relaxed) {
        let req = w.state_req.lock().unwrap_or_else(|p| p.into_inner()).take();
        if let Some(req) = req {
            let layout = unpack_layout(w.layout.load(Ordering::Relaxed));
            let msg = handle_state(&mut emu, &w.game, req, layout);
            if matches!(req, StateReq::Load(_)) {
                audio.lock().unwrap_or_else(|p| p.into_inner()).clear();
                pacer.restart();
                // The state carries the picture: show it even while paused.
                publisher.send(emu.screens());
            }
            *w.state_msg.lock().unwrap_or_else(|p| p.into_inner()) = Some(msg);
        }
        // Works while paused too: the dump is of the frame on screen.
        if w.dump_req.swap(false, Ordering::Relaxed) {
            let layout = unpack_layout(w.layout.load(Ordering::Relaxed));
            let msg = match write_dump(&emu, &w.game, layout) {
                Ok(dir) => format!("Debug dump saved to {}", dir.display()),
                Err(e) => format!("Debug dump failed: {e}"),
            };
            *w.state_msg.lock().unwrap_or_else(|p| p.into_inner()) = Some(msg);
        }
        // The scale changes between frames (the core draws the next one
        // at it; memory holds the native picture all along).
        // The core falls back to software by itself if the GPU fails.
        let on_gpu = emu.renderer() == aruannex::n3ds::gpu::Renderer::Gpu;
        w.on_gpu.store(on_gpu, Ordering::Relaxed);
        let k = scale.pick(w.upscale.load(Ordering::Relaxed), on_gpu);
        if emu.scale() != k {
            let t = std::time::Instant::now();
            let from = emu.scale();
            emu.set_scale(k);
            if aq.to.is_some() {
                note(&format!("3ds: scale {from}x -> {k}x in {:.1} ms", t.elapsed().as_secs_f64() * 1000.0));
            }
        }
        w.active.store(k, Ordering::Relaxed);
        if w.paused.load(Ordering::Relaxed) {
            pacer.restart();
            // The layout can change while paused: show it.
            publisher.send(emu.screens());
            std::thread::sleep(Duration::from_millis(30));
            continue;
        }
        emu.set_inputs(unpack_pad(w.pad.load(Ordering::Relaxed)));
        let t = w.touch.load(Ordering::Relaxed);
        emu.set_touch((t >> 31 != 0).then(|| ((t >> 16 & 0x7FFF) as u16, t as u16)));
        let work_start = std::time::Instant::now();
        emu.run_frame();
        let samples = emu.take_audio();
        let mut show = true;
        let mut lag = Duration::ZERO;
        let mut slept = Duration::ZERO;
        let turbo = w.turbo.load(Ordering::Relaxed);
        if turbo {
            audio.lock().unwrap_or_else(|p| p.into_inner()).clear();
            pacer.restart();
        } else {
            {
                let mut q = audio.lock().unwrap_or_else(|p| p.into_inner());
                psx::keep_audio_lead(&mut q, aruannex::n3ds::console::AUDIO_HZ);
                aq.qmin = aq.qmin.min(q.len());
                for s in samples.chunks_exact(2) {
                    q.push_back((s[0], s[1]));
                }
                aq.pushed += samples.len() / 2;
                while q.len() > max_q {
                    q.pop_front();
                    aq.trimmed += 1;
                }
            }
            let pace = pacer.next(REFRESH_HZ);
            if !pace.wait.is_zero() {
                let t = std::time::Instant::now();
                std::thread::sleep(pace.wait);
                slept = t.elapsed();
            }
            show = pace.show;
            lag = pace.lag;
        }
        if show {
            let t = std::time::Instant::now();
            publisher.send(emu.screens());
            aq.publish += t.elapsed();
        }
        // Auto judges the pacing outcome; fast-forward has none.
        if !turbo {
            let work = work_start.elapsed().saturating_sub(slept);
            scale.frame(work, budget, catching_up(show, lag, budget), lag);
            aq.wmax = aq.wmax.max(work);
            aq.load = scale.auto.as_ref().map_or(f64::NAN, |a| a.load());
            aq.skipped += !show as u32;
        }
        frame_no += 1;
        if frame_no % 300 == 0 {
            aq.line(frame_no, k, on_gpu);
        }
    }
    w.status.lock().unwrap_or_else(|p| p.into_inner()).status = xenia::Status::Exited;
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The touch mapping must agree with where `compose` puts the bottom
    /// screen, for every layout and swap: a marked bottom pixel maps back
    /// to itself, and the top screen is never a touch.
    #[test]
    fn gpu_cache_stays_out_of_the_user_data_in_tests() {
        let d = gpu_cache_dir();
        assert!(d.starts_with(std::env::temp_dir()), "{}", d.display());
        assert_ne!(d, save_root());
    }

    #[test]
    fn touch_point_follows_the_composed_layout() {
        let top = vec![0u32; 400 * 240];
        for &(bx, by) in &[(0usize, 0usize), (100, 50), (318, 238)] {
            let mut bottom = vec![0u32; 320 * 240];
            // Mark a 2x2 block so the half-size layout keeps a pixel of it.
            for (dx, dy) in [(0, 0), (1, 0), (0, 1), (1, 1)] {
                bottom[(by + dy) * 320 + bx + dx] = 0xFF;
            }
            for l in Layout::ALL {
                for sw in [false, true] {
                    let (px, w, h) = compose(&top, &bottom, 1, l, sw);
                    let Some(i) = px.iter().position(|&p| p != 0) else {
                        assert_eq!(places(l, sw, 1).3, None, "{l:?} {sw}");
                        continue;
                    };
                    let (x, y) = (i % w, i / w);
                    let (u, v) = ((x as f32 + 0.5) / w as f32, (y as f32 + 0.5) / h as f32);
                    let (tx, ty) = touch_point(l, sw, u, v).expect("on the bottom screen");
                    assert!(tx.abs_diff(bx as u16) <= 2 && ty.abs_diff(by as u16) <= 2, "{l:?} {sw}: {tx},{ty}");
                }
            }
        }
        // The top screen's middle never touches (unswapped Default).
        assert_eq!(touch_point(Layout::Default, false, 0.5, 0.25), None);
    }

    #[test]
    fn layouts_compose_both_screens() {
        // Top all red, bottom all blue (RGBA, red in the low byte).
        let top = vec![0xFF00_00FFu32; 400 * 240];
        let bottom = vec![0xFFFF_0000u32; 320 * 240];
        let (px, w, h) = compose(&top, &bottom, 1, Layout::Default, false);
        assert_eq!((w, h), (400, 480));
        assert_eq!(px[0], 0xFF0000, "top screen first, as 0x00RRGGBB");
        assert_eq!(px[300 * 400 + 200], 0x0000FF, "bottom screen centred below");
        assert_eq!(px[300 * 400 + 10], 0, "beside the narrower bottom screen");
        let (px, w, h) = compose(&top, &bottom, 1, Layout::Default, true);
        assert_eq!((w, h, px[100 * 400 + 200]), (400, 480, 0x0000FF), "swapped: bottom first");
        assert_eq!(compose(&top, &bottom, 1, Layout::Single, true).1, 320);
        let (_, w, h) = compose(&top, &bottom, 1, Layout::SideBySide, false);
        assert_eq!((w, h), (720, 240));
        // Large: the top screen at 3x, the bottom at its own size docked
        // at the lower right — the whole of it inside the picture.
        let (px, w, h) = compose(&top, &bottom, 1, Layout::Large, false);
        assert_eq!((w, h), (1200 + 320, 720));
        assert_eq!(px[600 * w + 1300], 0x0000FF, "small bottom at the lower right");
        assert_eq!(px[719 * w + 1519], 0x0000FF, "its last pixel is in the picture");
        assert_eq!(px[100 * w + 1300], 0, "nothing above it");
        assert_eq!(px[719 * w + 1199], 0xFF0000, "3x top screen");
        let (_, w, h) = compose(&top, &bottom, 1, Layout::Large, true);
        assert_eq!((w, h), (960 + 400, 720), "swapped: 3x bottom + 1x top");
    }

    /// The small screen keeps one-pixel strokes (text) at full strength —
    /// the old half-size copy dropped every other column — at every
    /// internal scale (a native pixel is k x k pixels of the screens).
    #[test]
    fn small_screen_keeps_thin_strokes() {
        for k in 1..=MAX_UPSCALE as usize {
            let top = vec![0u32; 400 * 240 * k * k];
            for line in 0..4 {
                let mut bottom = vec![0u32; 320 * 240 * k * k];
                let x = (101 + line) * k;
                for y in 0..240 * k {
                    for dx in 0..k {
                        bottom[y * 320 * k + x + dx] = 0xFFFF_FFFF;
                    }
                }
                let (px, w, h) = compose(&top, &bottom, k, Layout::Large, false);
                let c = canvas_scale(Layout::Large, k);
                let row = &px[(h - 120 * c) * w + 1200 * c..][..320 * c];
                let peak = row.iter().map(|p| p & 0xFF).max().unwrap();
                assert_eq!(peak, 0xFF, "{k}x: stroke at x {} kept at full strength", 101 + line);
            }
        }
    }

    /// Screens drawn at k x: every layout shows them whole, each at its
    /// own pixels, Large keeps its proportions (and never shrinks the
    /// large screen), and the picture is the native one scaled.
    #[test]
    fn compose_scales_every_layout() {
        for k in 1..=MAX_UPSCALE as usize {
            let top = vec![0xFF00_00FFu32; 400 * 240 * k * k];
            let bottom = vec![0xFFFF_0000u32; 320 * 240 * k * k];
            for l in Layout::ALL {
                for sw in [false, true] {
                    let (px, w, h) = compose(&top, &bottom, k, l, sw);
                    let (nw, nh, nt, nb) = places(l, sw, 1);
                    let c = canvas_scale(l, k);
                    assert_eq!((w, h), (nw * c, nh * c), "{k}x {l:?} {sw}");
                    for (spot, want, sw_px) in [(nt, 0xFF0000, 400), (nb, 0x0000FF, 320)] {
                        let Some((x, y, dw, dh)) = spot else { continue };
                        let (x, y, dw, dh) = (x * c, y * c, dw * c, dh * c);
                        for (px_x, px_y) in [(x, y), (x + dw - 1, y + dh - 1), (x + dw / 2, y + dh / 2)] {
                            assert_eq!(px[px_y * w + px_x], want, "{k}x {l:?} {sw} at ({px_x}, {px_y})");
                        }
                        if l != Layout::Large {
                            assert_eq!(dw, sw_px * k, "{k}x {l:?}: the screen at its own pixels");
                        }
                    }
                }
            }
            let (_, w, h) = compose(&top, &bottom, k, Layout::Large, false);
            let main = 1200 * canvas_scale(Layout::Large, k);
            assert!(main >= 400 * k, "{k}x: the large screen is never shrunk");
            assert_eq!(h * 3, 720 * 3 * canvas_scale(Layout::Large, k));
            assert_eq!(w, (1200 + 320) * canvas_scale(Layout::Large, k));
        }
        // 1x-3x stay at the native Large size; 4x doubles it.
        assert_eq!([1, 2, 3, 4].map(|k| canvas_scale(Layout::Large, k)), [1, 1, 1, 2]);
        assert_eq!(canvas_scale(Layout::Default, 3), 3);
    }

    /// The touch mapping is the same at every scale: a bottom-screen
    /// pixel drawn at k x is found where `touch_point` says.
    #[test]
    fn touch_point_holds_at_every_scale() {
        for k in 1..=MAX_UPSCALE as usize {
            let top = vec![0u32; 400 * 240 * k * k];
            let (bx, by) = (100usize, 50usize);
            let mut bottom = vec![0u32; 320 * 240 * k * k];
            for y in by * k..(by + 2) * k {
                for x in bx * k..(bx + 2) * k {
                    bottom[y * 320 * k + x] = 0xFF;
                }
            }
            for l in Layout::ALL {
                for sw in [false, true] {
                    let (px, w, h) = compose(&top, &bottom, k, l, sw);
                    let Some(i) = px.iter().position(|&p| p != 0) else {
                        assert_eq!(places(l, sw, k).3, None);
                        continue;
                    };
                    let (x, y) = (i % w, i / w);
                    let (u, v) = ((x as f32 + 0.5) / w as f32, (y as f32 + 0.5) / h as f32);
                    let (tx, ty) = touch_point(l, sw, u, v).expect("on the bottom screen");
                    assert!(tx.abs_diff(bx as u16) <= 2 && ty.abs_diff(by as u16) <= 2, "{k}x {l:?} {sw}: {tx},{ty}");
                }
            }
        }
    }

    /// Savestate previews: screens at any scale boxed down to native.
    #[test]
    fn native_screens_average_each_block() {
        let k = 2;
        let mut top = vec![0xFF00_0000u32; 400 * 240 * k * k];
        // Native pixel (3, 1): two of its four pixels white.
        top[2 * 800 + 6] = 0xFFFF_FFFF;
        top[3 * 800 + 7] = 0xFFFF_FFFF;
        let bottom = vec![0xFF12_3456u32; 320 * 240 * k * k];
        let (t, b) = native_screens(&top, &bottom, k);
        assert_eq!((t.len(), b.len()), (400 * 240, 320 * 240));
        assert_eq!(t[400 + 3], 0xFF80_8080);
        assert_eq!(t[0], 0xFF00_0000);
        assert!(b.iter().all(|&p| p == 0xFF12_3456));
        let (t1, _) = native_screens(&t, &b, 1);
        assert_eq!(t1, t, "1x is a copy");
    }

    /// Auto internal resolution in the 3DS worker: starts native, climbs
    /// with headroom, steps down when frames are skipped; a fixed setting
    /// overrides it and Auto starts over afterwards.
    #[test]
    fn auto_scale_steps_for_the_3ds_worker() {
        let budget = Duration::from_secs_f64(1.0 / REFRESH_HZ);
        let light = budget.mul_f64(0.12);
        let mut c = ScaleCtl::default();
        assert_eq!(c.pick(AUTO, false), 1, "Auto starts at native");
        let mut k = 1;
        for _ in 0..400 {
            k = c.pick(AUTO, false);
            c.frame(light, budget, false, Duration::ZERO);
        }
        assert_eq!(k, 2, "headroom: one step up");
        // Overloaded at 2x: the pacer skips frames while catching up.
        let mut down = None;
        for f in 0..200 {
            c.frame(budget.mul_f64(1.3), budget, true, budget * 2);
            if c.pick(AUTO, false) == 1 {
                down = Some(f);
                break;
            }
        }
        assert!(down.is_some_and(|f| f < 60), "steps down within a second: {down:?}");
        assert_eq!(c.pick(3, false), 3, "a fixed setting wins");
        assert_eq!(c.pick(9, false), MAX_UPSCALE);
        assert_eq!(c.pick(AUTO, false), 1, "Auto starts over");
        // On the GPU the same light frames climb to the top scale; a
        // change of renderer starts Auto over.
        for _ in 0..2000 {
            k = c.pick(AUTO, true);
            c.frame(light, budget, false, Duration::ZERO);
        }
        assert_eq!(k, MAX_UPSCALE);
        assert_eq!(c.pick(AUTO, false), 1);
    }

    /// Star Fox 64's hangar: a heavy and an empty frame in turn, on time
    /// — the empty one not shown is no overload; frames skipped while
    /// really behind are.
    #[test]
    fn auto_ignores_the_skips_of_30hz_scenes() {
        let budget = Duration::from_secs_f64(1.0 / REFRESH_HZ);
        assert!(!catching_up(false, budget.mul_f64(0.26), budget), "4.3 ms behind after a 21 ms frame");
        assert!(catching_up(false, budget * 2, budget));
        assert!(!catching_up(true, budget * 2, budget), "shown frames never count");
        let mut c = ScaleCtl::default();
        for _ in 0..2000 {
            c.pick(AUTO, true);
            c.frame(budget.mul_f64(0.4), budget, false, Duration::ZERO);
        }
        assert_eq!(c.pick(AUTO, true), MAX_UPSCALE);
        for f in 0..1200u32 {
            let heavy = f % 2 == 0;
            let (work, lag) = if heavy { (budget.mul_f64(1.26), budget.mul_f64(0.26)) } else { (budget.mul_f64(0.21), Duration::ZERO) };
            c.frame(work, budget, catching_up(heavy, lag, budget), lag);
        }
        assert_eq!(c.pick(AUTO, true), MAX_UPSCALE, "the hangar keeps 4x");
    }

    #[test]
    fn pad_and_layout_pack_round_trip() {
        let i = unpack_pad(pack_pad(button::A | button::L, -0x9C, 0x50));
        assert_eq!((i.buttons, i.circle), (button::A | button::L, (-0x9C, 0x50)));
        assert_eq!(pad_buttons(b::CIRCLE | b::SQUARE | b::START), button::A | button::Y | button::START);
        for l in Layout::ALL {
            for sw in [false, true] {
                assert_eq!(unpack_layout(pack_layout(l, sw)), (l, sw));
            }
        }
    }

    /// End to end on a real game (skipped when the local dump is
    /// absent): the worker loads it, runs and publishes the two screens
    /// stacked (400x480) — Ocarina of Time 3D reaches its title screen
    /// within ~10 s of emulated time.
    #[test]
    fn session_runs_a_real_game() {
        let game = PathBuf::from(
            "F:/Games/Consoles/Nintendo/3DS/0033 - Legend of Zelda - Ocarina of Time 3D, The (US)(M3)-decrypted.cci",
        );
        if !game.exists() {
            eprintln!("skipped: {} not found", game.display());
            return;
        }
        let s = Session::start(&game, 0).unwrap();
        s.set_turbo(true);
        let t = std::time::Instant::now();
        while s.frames().lock().unwrap().seq < 600 && t.elapsed() < Duration::from_secs(120) {
            std::thread::sleep(Duration::from_millis(20));
        }
        let f = s.frames().lock().unwrap();
        assert!(f.seq >= 600, "frames are published ({})", f.seq);
        assert_eq!((f.w, f.h), (400, 480), "both screens stacked");
        let lit = f.rgba.chunks_exact(4).filter(|p| p[0] as u32 + p[1] as u32 + p[2] as u32 > 60).count();
        assert!(lit > 400 * 480 / 4, "a real picture on screen ({lit} lit pixels)");
    }

    /// A slot holds the composed screens as its preview and the core's
    /// state; loading it into a fresh console brings the same screens
    /// back at once. The slot file sits next to a stand-in path in the
    /// temp dir, never next to the real ROM.
    #[test]
    fn savestate_slots_round_trip_on_a_real_game() {
        let game = PathBuf::from(
            "F:/Games/Consoles/Nintendo/3DS/0033 - Legend of Zelda - Ocarina of Time 3D, The (US)(M3)-decrypted.cci",
        );
        if !game.exists() {
            eprintln!("skipped: {} not found", game.display());
            return;
        }
        let dir = std::env::temp_dir().join(format!("aes_3ds_state_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let stand_in = dir.join("oot3d.cci");
        let mut emu = load(&game).unwrap();
        for _ in 0..400 {
            emu.run_frame();
        }
        let shown = emu.screens();
        let layout = (Layout::Default, false);
        let msg = handle_state(&mut emu, &stand_in, StateReq::Save(9), layout);
        assert!(msg.contains("saved"), "{msg}");
        let bytes = std::fs::read(psx::state_path(&stand_in, 9)).unwrap();
        let (png, _) = psx::unpack_state(&bytes);
        assert!(png.is_some_and(|p| !p.is_empty()), "the slot carries a preview picture");
        let mut fresh = load(&game).unwrap();
        let msg = handle_state(&mut fresh, &stand_in, StateReq::Load(9), layout);
        assert!(msg.contains("loaded"), "{msg}");
        let back = fresh.screens();
        assert!(back.top == shown.top && back.bottom == shown.bottom, "the saved picture is back at once");
        assert!(handle_state(&mut fresh, &stand_in, StateReq::Load(8), layout).contains("empty"));
        // F9's dump: state, pictures and report next to each other; its
        // state loads back into a console.
        let dump = write_dump(&fresh, &stand_in, (Layout::Large, false)).unwrap();
        for f in ["core.state", "frame.png", "top.png", "bottom.png", "report.txt"] {
            assert!(dump.join(f).is_file(), "{f} written");
        }
        let mut again = load(&game).unwrap();
        again.load_state(&std::fs::read(dump.join("core.state")).unwrap()).unwrap();
        assert!(again.screens().top == shown.top, "the dumped state is the frame dumped");
        let _ = std::fs::remove_dir_all(&dump);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Auto on this machine, paced in real time on a real game (skipped
    /// when the dump is absent): prints the scale every second and checks
    /// the frames published follow it.
    /// `cargo test --release n3ds::tests::auto_scale_on_a_real_game -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn auto_scale_on_a_real_game() {
        let game = std::env::var_os("AES_3DS_GAME").map(PathBuf::from).unwrap_or_else(|| {
            PathBuf::from(
                "F:/Games/Consoles/Nintendo/3DS/0033 - Legend of Zelda - Ocarina of Time 3D, The (US)(M3)-decrypted.cci",
            )
        });
        if !game.exists() {
            eprintln!("skipped: {} not found", game.display());
            return;
        }
        let secs: u64 = std::env::var("AES_3DS_SECS").ok().and_then(|v| v.parse().ok()).unwrap_or(40);
        let s = Session::start(&game, 0).unwrap();
        s.set_upscale(AUTO);
        let mut seen = Vec::new();
        for t in 0..secs {
            std::thread::sleep(Duration::from_secs(1));
            let (seq, w, h) = {
                let f = s.frames().lock().unwrap();
                (f.seq, f.w, f.h)
            };
            let k = s.active_upscale();
            eprintln!("{t:3}s: {k}x, frame {seq} ({w}x{h})");
            seen.push(k);
        }
        assert!(seen.iter().all(|&k| (1..=MAX_UPSCALE).contains(&k)));
        let f = s.frames().lock().unwrap();
        assert!(f.seq > secs * 30, "frames are published ({})", f.seq);
    }

    /// Pacing, audio and the front end's responsiveness while a real game
    /// runs (skipped when the dump is absent): every second the scale,
    /// the frames shown, and the audio counters (`AES_3DS_AQLOG` lines);
    /// at the end the timing of a 60 Hz normal-priority thread standing
    /// in for the UI. Audio plays muted. `AES_3DS_GAME`, `AES_3DS_SECS`,
    /// `AES_3DS_SCALE` (0 = Auto), `AES_3DS_RENDERER=software`,
    /// `AES_3DS_STATE=<.stateN file>` (start from that savestate).
    /// `cargo test --release n3ds::tests::pacing_audio_and_ui_on_a_real_game -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn pacing_audio_and_ui_on_a_real_game() {
        let game = std::env::var_os("AES_3DS_GAME").map(PathBuf::from).unwrap_or_else(|| {
            PathBuf::from(
                "F:/Games/Consoles/Nintendo/3DS/0494 - Legend of Zelda - A Link Between Worlds, The (US)(M3)-decrypted.cci",
            )
        });
        if !game.exists() {
            eprintln!("skipped: {} not found", game.display());
            return;
        }
        let secs: u64 = std::env::var("AES_3DS_SECS").ok().and_then(|v| v.parse().ok()).unwrap_or(40);
        let setting: u32 = std::env::var("AES_3DS_SCALE").ok().and_then(|v| v.parse().ok()).unwrap_or(AUTO);
        let log = std::env::temp_dir().join(format!("aes-3ds-aq-{}.log", std::process::id()));
        let _ = std::fs::remove_file(&log);
        // SAFETY: set before the worker starts; nothing else reads them yet.
        unsafe {
            std::env::set_var("AES_3DS_AQLOG", &log);
            std::env::set_var("AES_MUTE_AUDIO", "1");
        }
        let s = Session::start(&game, 0).unwrap();
        s.set_upscale(setting);
        // The UI stand-in: wakes every 1/60 s at normal priority and
        // records how late it ran.
        let stop = Arc::new(AtomicBool::new(false));
        let ui = {
            let stop = stop.clone();
            std::thread::spawn(move || {
                let period = Duration::from_secs_f64(1.0 / 60.0);
                let t0 = std::time::Instant::now();
                let mut late = Vec::new();
                let mut n = 1u32;
                while !stop.load(Ordering::Relaxed) {
                    let due = t0 + period * n;
                    if let Some(d) = due.checked_duration_since(std::time::Instant::now()) {
                        std::thread::sleep(d);
                    }
                    late.push(std::time::Instant::now().saturating_duration_since(due));
                    n += 1;
                }
                late
            })
        };
        let mut last = 0;
        // `AES_3DS_SWITCH=1`: a fixed scale stepping 1x..4x every 5 s.
        let switch = std::env::var_os("AES_3DS_SWITCH").is_some();
        for t in 0..secs {
            if switch && t % 5 == 0 {
                s.set_upscale((t / 5) as u32 % MAX_UPSCALE + 1);
            }
            std::thread::sleep(Duration::from_secs(1));
            let seq = s.frames().lock().unwrap().seq;
            eprintln!(
                "{t:3}s: {}x {} shown {}",
                s.active_upscale(),
                if s.gpu_active() { "gpu" } else { "software" },
                seq - last
            );
            last = seq;
        }
        stop.store(true, Ordering::Relaxed);
        let mut late = ui.join().unwrap();
        drop(s);
        late.sort();
        let pct = |p: f64| late[((late.len() - 1) as f64 * p) as usize].as_secs_f64() * 1000.0;
        eprintln!(
            "UI stand-in: {} wakes, late median {:.2} ms, p99 {:.2} ms, max {:.2} ms",
            late.len(),
            pct(0.5),
            pct(0.99),
            pct(1.0)
        );
        eprintln!("{}", std::fs::read_to_string(&log).unwrap_or_default());
        let _ = std::fs::remove_file(&log);
    }

    /// The layout is the section's setting: a new session starts with the
    /// one last picked (it used to be per game and looked reset whenever
    /// another game started).
    #[test]
    fn new_sessions_start_with_the_section_layout() {
        let dir = std::env::temp_dir().join(format!("aes_3ds_layout_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let other_game = dir.join("another.3ds");
        std::fs::write(&other_game, b"not an image").unwrap();
        let picked = pack_layout(Layout::Large, true);
        let s = Session::start(&other_game, picked).unwrap();
        assert_eq!(s.layout(), (Layout::Large, true));
        drop(s);
        let mut cfg = crate::settings::Emulation::default();
        assert_eq!(unpack_layout(cfg.three_ds_layout), (Layout::Default, false), "default layout");
        cfg.three_ds_layout = picked;
        let back: crate::settings::Emulation = serde_json::from_str(&serde_json::to_string(&cfg).unwrap()).unwrap();
        assert_eq!(back.three_ds_layout, picked, "kept in the settings file");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_refuses_non_3ds_files() {
        let dir = std::env::temp_dir().join("aes_3ds_load_test");
        let _ = std::fs::create_dir_all(&dir);
        let p = dir.join("notagame.3ds");
        std::fs::write(&p, b"not an image").unwrap();
        assert!(load(&p).is_err());
        let _ = std::fs::remove_file(&p);
    }
}
