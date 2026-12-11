//! Embedded AruanPSX session — the PSX core runs in-process on a
//! worker thread instead of an external emulator + WGC capture. It
//! publishes frames into the same `wgc::FrameSlot` contract the
//! capture path fills (CPU mirror only — there's no shared-texture
//! ring), so the presentation layer treats it identically.
//!
//! Frames are paced to `Emulator::refresh_rate` by [`Pacer`] (shared by
//! every embedded core): each one is presented on its own deadline and
//! a hitch drops frames instead of bursting to catch up; Tab
//! fast-forwards by skipping the pacing sleep and the audio push.

use std::collections::{HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use aruanpsx::disc::Disc;
use aruanpsx::gpu::HwOp;
use aruanpsx::{Emulator, PadInput};

use crate::emulation::psx_gpu::{self, HwFrame};
use crate::emulation::{emu_dl, wgc, xenia};
use crate::settings;

/// The embedded handler's data dir — `<data>/Emulators/PSX/AruanPSX`,
/// the same `Emulators/<Section>/<Handler>` layout managed installs
/// use (there's just nothing to download into it).
pub fn handler_dir() -> Option<PathBuf> {
    settings::data_root().map(|d| d.join("Emulators").join("PSX").join("AruanPSX"))
}

/// `<handler>/bios` — where users drop a PSX BIOS dump.
pub fn bios_dir() -> Option<PathBuf> {
    handler_dir().map(|d| d.join("bios"))
}

const BIOS_LEN: u64 = 512 * 1024;
/// The SPU mixes at the PSX's native rate.
const SRC_RATE: f64 = 44_100.0;
/// Every PSX video mode (256–640 px wide, 240p/480i) scans out on a
/// 4:3 CRT — the framebuffer's pixel aspect is never the display
/// aspect, which is why the crate's own frontends letterbox to 4:3.
pub(crate) const PSX_DISPLAY_ASPECT: f32 = 4.0 / 3.0;

/// Clamp an arbitrary scale request to what the core accepts — the
/// CPU path serves anything outside the hw set (1 = native).
fn norm_scale(v: u32) -> u32 {
    match v {
        2 | 4 | 6 | 8 => v,
        _ => 1,
    }
}

fn is_bios_sized(p: &Path) -> bool {
    p.is_file() && p.metadata().is_ok_and(|m| m.len() == BIOS_LEN)
}

/// Every BIOS-looking file in `dir` — flat 512 KiB images, scph*/bios*
/// names first.
fn list_bios(dir: &Path) -> Vec<PathBuf> {
    let mut hits: Vec<PathBuf> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| is_bios_sized(p))
        .collect();
    hits.sort_by_key(|p| {
        let n = p.file_name().unwrap_or_default().to_string_lossy().to_lowercase();
        (!(n.contains("scph") || n.contains("bios")) as u8, n)
    });
    hits
}

/// The selector value of the built-in AES-PSX BIOS (also what an empty
/// setting means).
pub const BUILTIN_BIOS: &str = "aes-psx";

/// The BIOS a launch uses.
#[derive(Clone, Debug, PartialEq)]
pub enum Bios {
    /// AruanBX's own AES-PSX image — the default.
    Builtin,
    /// A dump file the user picked.
    File(PathBuf),
}

impl Bios {
    pub fn bytes(&self) -> Result<Vec<u8>, String> {
        match self {
            Bios::Builtin => Ok(aruanbx::psx::IMAGE.to_vec()),
            Bios::File(p) => {
                let b = std::fs::read(p).map_err(|e| format!("BIOS read failed: {e}"))?;
                if b.len() != BIOS_LEN as usize {
                    return Err("PSX BIOS must be a raw 512 KiB dump".into());
                }
                Ok(b)
            }
        }
    }
}

/// The BIOS the AruanPSX row selects: the built-in AES-PSX unless a dump
/// file is chosen (a chosen file that went missing falls back to the
/// built-in one instead of blocking the launch).
pub fn resolve_bios(cfg: &settings::Emulation) -> Bios {
    match cfg.emulators.get(super::ARUANPSX_HANDLER).map(|p| p.trim()) {
        Some(p) if !p.is_empty() && p != BUILTIN_BIOS && is_bios_sized(Path::new(p)) => Bios::File(PathBuf::from(p)),
        _ => Bios::Builtin,
    }
}

/// What the BIOS selector offers: (label, setting value) — the built-in
/// AES-PSX first, then every dump found in the managed `AruanPSX/bios`
/// folder and in installs a user may already have populated
/// (DuckStation's `bios/`, RetroArch's `system/`), then a configured
/// file found nowhere else.
pub fn bios_choices(cfg: &settings::Emulation) -> Vec<(String, String)> {
    let mut out = vec![(aruanbx::psx::NAME.to_string(), BUILTIN_BIOS.to_string())];
    let dirs = [bios_dir(), emu_dl::duckstation_dir().map(|d| d.join("bios")), emu_dl::retroarch_dir().map(|d| d.join("system"))];
    let mut add = |p: PathBuf| {
        let v = p.to_string_lossy().into_owned();
        if !out.iter().any(|(_, o)| o.eq_ignore_ascii_case(&v)) {
            let name = p.file_name().unwrap_or_default().to_string_lossy().into_owned();
            out.push((name, v));
        }
    };
    for d in dirs.iter().flatten() {
        list_bios(d).into_iter().for_each(&mut add);
    }
    if let Bios::File(p) = resolve_bios(cfg) {
        add(p);
    }
    out
}

struct Shared {
    status: xenia::Status,
}

pub(crate) type AudioQueue = Arc<Mutex<VecDeque<(i16, i16)>>>;

/// Frame pacing for every embedded core. Emulation is kept on the wall
/// clock — each frame is due one period (at the core's CURRENT refresh
/// rate, which an N64 changes with its video mode and alternates per
/// interlaced field) after the previous one — so the game runs at full
/// speed and produces its audio on time. Presentation is decoupled from
/// it: a frame ahead of schedule waits for its deadline; a frame behind
/// (after a hitch) is emulated at once to catch up, but shown only if
/// the previous shown frame is at least 3/4 of a period old — otherwise
/// it is skipped. Catching up used to show every frame back-to-back
/// (bursts far above the refresh rate); dropping the late frames
/// instead lost their audio (stutter). More than `MAX_BEHIND` behind,
/// the schedule restarts from now.
pub(crate) struct Pacer {
    t0: Instant,
    /// Seconds since `t0` the frame just emulated is due.
    due: f64,
    /// Seconds since `t0` the last frame was shown.
    shown: f64,
}

/// How far emulation may fall behind before the missed time is given up
/// instead of caught up.
const MAX_BEHIND: f64 = 0.25;

impl Pacer {
    pub fn new() -> Self {
        Self { t0: Instant::now(), due: 0.0, shown: f64::NEG_INFINITY }
    }

    /// Restart the schedule from now (resume, state load, fast-forward).
    pub fn restart(&mut self) {
        *self = Self::new();
    }

    /// Count the frame just emulated at `rate`: how long to wait before
    /// going on, and whether to present it.
    pub fn next(&mut self, rate: f64) -> Pace {
        let el = self.t0.elapsed();
        self.next_at(el, rate)
    }

    /// [`Pacer::next`] with the time since the start given.
    pub fn next_at(&mut self, el: Duration, rate: f64) -> Pace {
        let el = el.as_secs_f64();
        let period = 1.0 / rate.max(1.0);
        self.due += period;
        if el - self.due > MAX_BEHIND {
            self.due = el;
        }
        let wait = (self.due - el).max(0.0);
        let at = el + wait;
        let show = at - self.shown >= period * 0.75;
        if show {
            self.shown = at;
        }
        let lag = Duration::from_secs_f64((el - self.due).max(0.0));
        Pace { wait: Duration::from_secs_f64(wait), show, lag }
    }
}

/// What [`Pacer::next`] decided for one frame.
pub(crate) struct Pace {
    /// Sleep this long first (the frame is ahead of its deadline).
    pub wait: Duration,
    /// Present it; false while catching up after a hitch.
    pub show: bool,
    /// How far emulation is behind the wall clock (zero when on time) —
    /// what the audio backlog has to cover.
    pub lag: Duration,
}

/// The audio backlog every core keeps (~100 ms) so a late frame or a
/// sleep overshoot never starves the output callback. The emulation runs
/// locked to the wall clock, so the backlog can't be built by running
/// frames ahead: when the queue falls under a third of it (start, after
/// a hitch or a state load) it is topped up with silence instead.
pub(crate) fn keep_audio_lead(q: &mut VecDeque<(i16, i16)>, hz: u32) {
    let lead = hz as usize / 10;
    if q.len() < lead / 3 {
        AUDIO_PADDED.fetch_add((lead - q.len()) as u64, Ordering::Relaxed);
        q.resize(lead, (0, 0));
    }
}

/// A running embedded AruanPSX core. Mirrors the `xenia::Session`
/// surface the capture view drives; `gpu_state()` always reports no
/// shared ring so the draw stays on the CPU-mirror path (the frames
/// are already CPU-side — a GPU round-trip buys nothing).
pub struct Session {
    /// The launched game's path (title/status line, `.mcd` side).
    pub game: PathBuf,
    status: Arc<Mutex<Shared>>,
    frames: Arc<Mutex<wgc::FrameSlot>>,
    gpu: Arc<wgc::GpuState>,
    render: Arc<wgc::RenderShared>,
    stop: Arc<AtomicBool>,
    paused: Arc<AtomicBool>,
    /// Pressed-button bitmask (active-high) — the worker inverts it
    /// into the pad protocol's active-low form every frame.
    pad: Arc<AtomicU32>,
    /// Tab fast-forward — skips the pacing sleep + audio push.
    turbo: Arc<AtomicBool>,
    /// Host-GPU frame mailbox — the op stream + VRAM snapshot the
    /// view's `psx_gpu` renderer replays. Ops merge while
    /// unconsumed; `kind` says which mailbox the latest frame went to.
    hw: Arc<Mutex<Option<HwFrame>>>,
    /// Last published frame kind: 0 = CPU pixels in `frames`,
    /// 1 = GPU ops in `hw`. Stored AFTER the mailbox write.
    kind: Arc<AtomicU8>,
    /// Desired internal scale (1 = native CPU path, 2/4/6/8 = the
    /// host-GPU backend) — the worker applies changes between frames.
    hw_scale: Arc<AtomicU32>,
    /// Texture filter mode (0 nearest, 1 bilinear, 2 jinc2) —
    /// view-side only (the hw backend's prim shader reads it at
    /// replay time).
    tex_filter: Arc<AtomicU32>,
    /// 24-bit output on the hw backend (skip the framebuffer's
    /// 5-bit quantization + dither) — view-side only.
    true_color: Arc<AtomicBool>,
    /// Sub-pixel vertex positions (PGXP-style wobble fix) — the
    /// worker forwards it to the core between frames; only the hw
    /// op stream carries the precise coords.
    pgxp: Arc<AtomicBool>,
    /// Pending save/load request for the worker (between frames).
    state_req: Arc<Mutex<Option<StateReq>>>,
    /// Result message of the last state operation, for the UI note.
    state_msg: Arc<Mutex<Option<String>>>,
    /// Slot used by the quick save/load keys (1..=9).
    quick_slot: std::sync::atomic::AtomicU8,
    /// gilrs gamepad state — pumped by the play view; hot-plug
    /// events become the bottom-left note.
    pub gamepad: Gamepad,
    worker: Option<JoinHandle<()>>,
}

/// Disc extensions the embedded core opens (`aruanpsx::disc::Disc::load`).
fn accepts_disc(ext: &str) -> bool {
    matches!(ext, "cue" | "bin" | "img" | "ccd" | "pbp")
}

impl Session {
    /// Load the disc and start the emulation worker with `bios`
    /// (`resolve_bios`).
    pub fn start(bios: &Bios, game: &Path) -> Result<Self, String> {
        // AruanPSX loads .cue/.bin, CloneCD .img/.ccd and PS1
        // EBOOT.PBP packages — chd/ecm are DuckStation territory; say so
        // instead of dying on a cue parse of an unrelated binary.
        let ext = game
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        if !accepts_disc(&ext) {
            return Err(format!(
                "AruanPSX loads .cue/.bin/.img/.pbp discs — set DuckStation as the PSX default for .{ext}"
            ));
        }
        let bios = bios.bytes()?;
        let disc = Disc::load(game).map_err(|e| format!("Disc load failed: {e}"))?;
        // Give the BIOS drop-in folder a concrete existence so the
        // launch notice points at a real directory.
        if let Some(d) = bios_dir() {
            let _ = std::fs::create_dir_all(&d);
        }

        let status = Arc::new(Mutex::new(Shared {
            status: xenia::Status::Resolving,
        }));
        let frames = Arc::new(Mutex::new(wgc::FrameSlot::default()));
        let gpu = Arc::new(wgc::GpuState::default());
        let render = Arc::new(wgc::RenderShared::default());
        let stop = Arc::new(AtomicBool::new(false));
        let paused = Arc::new(AtomicBool::new(false));
        let pad = Arc::new(AtomicU32::new(0));
        let turbo = Arc::new(AtomicBool::new(false));
        let hw = Arc::new(Mutex::new(None));
        let kind = Arc::new(AtomicU8::new(0));
        let hw_scale = Arc::new(AtomicU32::new(1));
        let tex_filter = Arc::new(AtomicU32::new(0));
        let true_color = Arc::new(AtomicBool::new(false));
        let pgxp = Arc::new(AtomicBool::new(false));
        let state_req: Arc<Mutex<Option<StateReq>>> = Arc::new(Mutex::new(None));
        let state_msg: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let worker = {
            let (status, frames, gpu, render, stop, paused, pad, turbo, hw, kind, hw_scale, pgxp, state_req_w, state_msg_w) = (
                status.clone(),
                frames.clone(),
                gpu.clone(),
                render.clone(),
                stop.clone(),
                paused.clone(),
                pad.clone(),
                turbo.clone(),
                hw.clone(),
                kind.clone(),
                hw_scale.clone(),
                pgxp.clone(),
                state_req.clone(),
                state_msg.clone(),
            );
            let g = game.to_path_buf();
            std::thread::Builder::new()
                .name("aes-psx".into())
                .spawn(move || {
                    run(
                        g, disc, bios, status, frames, gpu, render, stop, paused, pad, turbo, hw,
                        kind, hw_scale, pgxp, state_req_w, state_msg_w,
                    )
                })
                .map_err(|e| format!("PSX worker spawn failed: {e}"))?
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
            hw,
            kind,
            hw_scale,
            tex_filter,
            true_color,
            pgxp,
            state_req,
            state_msg,
            quick_slot: std::sync::atomic::AtomicU8::new(1),
            gamepad: Gamepad::new(),
            worker: Some(worker),
        })
    }

    pub fn status(&self) -> xenia::Status {
        self.status
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .status
            .clone()
    }

    /// The latest frame slot (`seq` bumps per emulated frame).
    pub fn frames(&self) -> &Arc<Mutex<wgc::FrameSlot>> {
        &self.frames
    }

    /// GPU shared-frame ring — always empty for the embedded core,
    /// which keeps the view on the CPU-mirror path.
    pub fn gpu_state(&self) -> &Arc<wgc::GpuState> {
        &self.gpu
    }

    /// Live render adjustments — the worker folds them into the
    /// RGB-pack pass like the WGC swizzle does.
    pub fn render(&self) -> &Arc<wgc::RenderShared> {
        &self.render
    }

    /// Ask the worker to stop. Status flips to `Exited` when the
    /// loop unwinds (Drop joins the thread).
    pub fn stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
        // A paused worker sleeps its loop out — this wakes nothing,
        // but a real pause shouldn't survive a stop request.
        self.paused.store(false, Ordering::Relaxed);
    }

    /// Lacrima's ToggleEmulatorPause equivalent — the worker parks on
    /// a short sleep instead of emulating. Always succeeds.
    pub fn set_paused(&self, on: bool) -> bool {
        self.paused.store(on, Ordering::Relaxed);
        true
    }

    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::Relaxed)
    }

    /// Feed the pad bitmask (active-high `aruanpsx::buttons` bits).
    pub fn set_pad_bits(&self, bits: u16) {
        self.pad.store(bits as u32, Ordering::Relaxed);
    }

    pub fn set_turbo(&self, on: bool) {
        self.turbo.store(on, Ordering::Relaxed);
    }

    /// Requested internal scale (1 = native CPU, 2/4/6/8 = host GPU).
    /// The worker applies it between emulated frames — live switching.
    pub fn set_hw_scale(&self, scale: u32) {
        self.hw_scale.store(norm_scale(scale), Ordering::Relaxed);
    }

    pub fn request_state(&self, req: StateReq) {
        *self.state_req.lock().unwrap_or_else(|p| p.into_inner()) = Some(req);
    }

    pub fn take_state_msg(&self) -> Option<String> {
        self.state_msg.lock().unwrap_or_else(|p| p.into_inner()).take()
    }

    pub fn state_path(&self, slot: u8) -> PathBuf {
        state_path(&self.game, slot)
    }

    /// Age of a slot's file, `None` when empty.
    pub fn state_age(&self, slot: u8) -> Option<std::time::Duration> {
        std::fs::metadata(self.state_path(slot))
            .and_then(|m| m.modified())
            .ok()
            .map(|t| t.elapsed().unwrap_or_default())
    }

    pub fn quick_slot(&self) -> u8 {
        self.quick_slot.load(Ordering::Relaxed).clamp(1, STATE_SLOTS)
    }

    pub fn set_quick_slot(&self, n: u8) {
        self.quick_slot.store(n.clamp(1, STATE_SLOTS), Ordering::Relaxed);
    }

    pub fn hw_scale(&self) -> u32 {
        self.hw_scale.load(Ordering::Relaxed)
    }

    /// Texture filter mode for the hw backend's textured prims
    /// (0 nearest, 1 bilinear, 2 jinc2).
    pub fn set_tex_filter(&self, mode: u8) {
        self.tex_filter.store(u32::from(mode.min(3)), Ordering::Relaxed);
    }

    pub fn tex_filter(&self) -> u8 {
        self.tex_filter.load(Ordering::Relaxed) as u8
    }

    /// 24-bit output on the hw backend — unquantized color kills
    /// the 5-bit banding on gradients (true-color rendering).
    pub fn set_true_color(&self, on: bool) {
        self.true_color.store(on, Ordering::Relaxed);
    }

    pub fn true_color(&self) -> bool {
        self.true_color.load(Ordering::Relaxed)
    }

    /// Sub-pixel vertex precision (PGXP-style wobble fix) on the hw
    /// backend's prim stream. A worker-side toggle — no resync needed.
    pub fn set_pgxp(&self, on: bool) {
        self.pgxp.store(on, Ordering::Relaxed);
    }

    /// True while the worker's last published frame is a GPU op
    /// batch — the view presents it via `psx_gpu` instead of the
    /// CPU slot (24bpp FMVs and the 1x path stay on CPU pixels).
    pub fn hw_active(&self) -> bool {
        self.kind.load(Ordering::Acquire) == 1
    }

    /// Consume the pending hw frame — merged ops move to the view;
    /// `None` when nothing new arrived (keep drawing the last one).
    pub fn take_hw_frame(&self) -> Option<HwFrame> {
        self.hw.lock().unwrap_or_else(|p| p.into_inner()).take()
    }

    /// True once the worker is done — on stop or an emulation panic
    /// (a dead worker is a dead session either way).
    pub fn finished(&mut self) -> bool {
        matches!(self.status(), xenia::Status::Exited | xenia::Status::Failed(_))
            || self.worker.as_ref().is_some_and(|w| w.is_finished())
    }

    /// A session shell with no worker — tests that need the enum
    /// variant (input gating, view state) without BIOS + disc.
    #[cfg(test)]
    pub(crate) fn dummy(game: PathBuf) -> Self {
        Self {
            game,
            status: Arc::new(Mutex::new(Shared {
                status: xenia::Status::Capturing,
            })),
            frames: Arc::new(Mutex::new(wgc::FrameSlot::default())),
            gpu: Arc::new(wgc::GpuState::default()),
            render: Arc::new(wgc::RenderShared::default()),
            stop: Arc::new(AtomicBool::new(false)),
            paused: Arc::new(AtomicBool::new(false)),
            pad: Arc::new(AtomicU32::new(0)),
            turbo: Arc::new(AtomicBool::new(false)),
            hw: Arc::new(Mutex::new(None)),
            kind: Arc::new(AtomicU8::new(0)),
            hw_scale: Arc::new(AtomicU32::new(1)),
            tex_filter: Arc::new(AtomicU32::new(0)),
            true_color: Arc::new(AtomicBool::new(false)),
            pgxp: Arc::new(AtomicBool::new(false)),
            state_req: Arc::new(Mutex::new(None)),
            state_msg: Arc::new(Mutex::new(None)),
            quick_slot: std::sync::atomic::AtomicU8::new(1),
            gamepad: Gamepad::new(),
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

/// Connection note for one pump: any changed pad that is connected now
/// wins ("CONNECTED — name"); otherwise a change or a vanished pad
/// (Bluetooth drop with no event) is a disconnect.
fn pad_note(changed: &[(bool, String)], count: usize, last_count: usize) -> Option<String> {
    if let Some((_, name)) = changed.iter().rev().find(|(connected, _)| *connected) {
        return Some(format!("GAMEPAD CONNECTED — {name}"));
    }
    (!changed.is_empty() || count < last_count).then(|| "GAMEPAD DISCONNECTED".into())
}

/// gilrs gamepad state for the play view — events pump once per UI
/// frame; connect/disconnect events surface as a transient note the
/// draw path shows bottom-left. Every connected pad merges into one
/// bitmask so any pad drives the game (matching the keyboard merge).
///
/// Button state: `gamepad.is_pressed` covers the standard mapping;
/// pads gilrs can't map report `Button::Unknown` — for those, held
/// raw codes are tracked and the common SDL ordinals supply
/// Select(8)/Start(9), the same fallback `play_gpu` uses.
pub struct Gamepad {
    gilrs: Option<gilrs::Gilrs>,
    pressed: HashSet<(usize, u32)>,
    unknown: HashSet<(usize, u32)>,
    /// Connected-pad count on the previous pump — a pad that vanishes
    /// without a Disconnected event (Bluetooth drop) still notes.
    last_count: usize,
    rumble: Rumble,
}

/// Force feedback on every connected pad that has it (gilrs `ff`: XInput
/// / Windows.Gaming.Input on Windows, evdev FF_RUMBLE on Linux). The
/// effect plays for `RUMBLE_HOLD_MS` from its last refresh and ends by
/// itself: a host that stops driving it (a hidden view, a stalled UI)
/// can't leave a pad vibrating.
#[derive(Default)]
struct Rumble {
    effect: Option<gilrs::ff::Effect>,
    pads: Vec<gilrs::GamepadId>,
    gain: f32,
    refreshed: Option<Instant>,
}

const RUMBLE_HOLD_MS: u32 = 300;
/// Re-arm the hold this often while vibrating.
const RUMBLE_REFRESH: Duration = Duration::from_millis(100);

impl Default for Gamepad {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for Gamepad {
    /// The force-feedback thread applies a stop on its next tick (50 ms):
    /// wait for it when the pads were vibrating, or a pad could keep
    /// its last level after the app exits.
    fn drop(&mut self) {
        self.stop_rumble_and_wait();
    }
}

impl Gamepad {
    pub fn new() -> Self {
        let gilrs = gilrs::Gilrs::new().ok();
        let last_count = gilrs
            .as_ref()
            .map_or(0, |g| g.gamepads().count());
        Self {
            gilrs,
            pressed: HashSet::new(),
            unknown: HashSet::new(),
            last_count,
            rumble: Rumble::default(),
        }
    }

    /// Vibrate the pads at `strength` (0..1; 0 = stop). Call every UI
    /// frame while it should go on — it stops `RUMBLE_HOLD_MS` after the
    /// last call by itself.
    pub fn set_rumble(&mut self, strength: f32) {
        let strength = if strength.is_finite() { strength.clamp(0.0, 1.0) } else { 0.0 };
        if strength <= 0.0 {
            self.stop_rumble();
            return;
        }
        let Some(g) = self.gilrs.as_mut() else {
            return;
        };
        let pads: Vec<gilrs::GamepadId> =
            g.gamepads().filter(|(_, p)| p.is_ff_supported()).map(|(id, _)| id).collect();
        if pads.is_empty() {
            self.stop_rumble();
            return;
        }
        let r = &mut self.rumble;
        if r.effect.is_none() || r.pads != pads {
            use gilrs::ff::{BaseEffect, BaseEffectType, EffectBuilder, Repeat, Replay, Ticks};
            if let Some(old) = r.effect.take() {
                let _ = old.stop();
            }
            let hold = Ticks::from_ms(RUMBLE_HOLD_MS);
            let replay = Replay { play_for: hold, ..Default::default() };
            // One motor on the N64; on a two-motor pad the heavy one
            // carries it and the light one adds a little buzz.
            r.effect = EffectBuilder::new()
                .add_effect(BaseEffect {
                    kind: BaseEffectType::Strong { magnitude: u16::MAX },
                    scheduling: replay,
                    ..Default::default()
                })
                .add_effect(BaseEffect {
                    kind: BaseEffectType::Weak { magnitude: u16::MAX / 3 },
                    scheduling: replay,
                    ..Default::default()
                })
                .gamepads(&pads)
                .repeat(Repeat::For(hold))
                .gain(strength)
                .finish(g)
                .ok();
            r.pads = pads;
            r.gain = strength;
            r.refreshed = None;
        }
        let Some(fx) = &r.effect else {
            return;
        };
        if (strength - r.gain).abs() > 0.02 {
            let _ = fx.set_gain(strength);
            r.gain = strength;
        }
        if r.refreshed.is_none_or(|t| t.elapsed() >= RUMBLE_REFRESH) {
            let _ = fx.play();
            r.refreshed = Some(Instant::now());
        }
    }

    /// Stop vibrating now.
    pub fn stop_rumble(&mut self) {
        if let Some(fx) = self.rumble.effect.take() {
            let _ = fx.stop();
        }
        self.rumble.refreshed = None;
        self.rumble.pads.clear();
    }

    /// Stop, and when the pads were vibrating give the force-feedback
    /// thread time to apply it (it ticks every 50 ms) — for the app's
    /// exit, which would otherwise end that thread first.
    pub fn stop_rumble_and_wait(&mut self) {
        if self.rumbling() {
            self.stop_rumble();
            std::thread::sleep(Duration::from_millis(120));
        }
    }

    /// The pads are being told to vibrate.
    pub fn rumbling(&self) -> bool {
        self.rumble.effect.is_some()
    }

    /// Pump gilrs events — REQUIRED for `is_pressed` freshness — and
    /// return a transient note when a pad connects or disconnects.
    pub fn pump(&mut self) -> Option<String> {
        let g = self.gilrs.as_mut()?;
        // Pads that reported a connection change this pump, in order.
        let mut changed: Vec<gilrs::GamepadId> = Vec::new();
        while let Some(ev) = g.next_event() {
            use gilrs::{Button, EventType};
            let id = usize::from(ev.id);
            match ev.event {
                EventType::ButtonPressed(b, code) | EventType::ButtonRepeated(b, code) => {
                    let code = code.into_u32();
                    self.pressed.insert((id, code));
                    if b == Button::Unknown {
                        self.unknown.insert((id, code));
                    }
                }
                EventType::ButtonChanged(b, v, code) => {
                    let code = code.into_u32();
                    if v > 0.5 {
                        self.pressed.insert((id, code));
                        if b == Button::Unknown {
                            self.unknown.insert((id, code));
                        }
                    } else {
                        self.pressed.remove(&(id, code));
                        self.unknown.remove(&(id, code));
                    }
                }
                EventType::ButtonReleased(_, code) => {
                    let code = code.into_u32();
                    self.pressed.remove(&(id, code));
                    self.unknown.remove(&(id, code));
                }
                EventType::Connected => changed.push(ev.id),
                EventType::Disconnected => {
                    self.pressed.retain(|&(p, _)| p != id);
                    self.unknown.retain(|&(p, _)| p != id);
                    changed.push(ev.id);
                }
                _ => {}
            }
        }
        // Judge by each pad's state AFTER the whole batch, not by the
        // last event: powering a pad on can also report a Disconnected
        // for a stale backend entry (Windows' XInput/WGI duplicates), and
        // "last event wins" then announced a fresh pad as disconnected.
        let states: Vec<(bool, String)> = changed
            .iter()
            .map(|&id| {
                let p = g.gamepad(id);
                (p.is_connected(), p.name().to_string())
            })
            .collect();
        let count = g.gamepads().count();
        let note = pad_note(&states, count, self.last_count);
        self.last_count = count;
        note
    }

    /// Merged pad bitmask (aruanpsx `buttons::*` layout) across all
    /// connected pads — d-pad, face buttons, triggers, Select/Start,
    /// plus the left stick as a digital d-pad at 0.5.
    pub fn bits(&self) -> u16 {
        self.collect(true)
    }

    /// `bits` without the left stick folded into the d-pad — for a core
    /// with a real analog stick (`sticks`).
    pub fn digital(&self) -> u16 {
        self.collect(false)
    }

    /// Left and right stick (-1..1, up positive), each the most
    /// deflected one across connected pads.
    pub fn sticks(&self) -> ([f32; 2], [f32; 2]) {
        use gilrs::Axis;
        let (mut l, mut r) = ([0.0f32; 2], [0.0f32; 2]);
        let Some(g) = &self.gilrs else {
            return (l, r);
        };
        let mag = |v: [f32; 2]| v[0] * v[0] + v[1] * v[1];
        for (_, pad) in g.gamepads() {
            let pl = [pad.value(Axis::LeftStickX), pad.value(Axis::LeftStickY)];
            let pr = [pad.value(Axis::RightStickX), pad.value(Axis::RightStickY)];
            if mag(pl) > mag(l) {
                l = pl;
            }
            if mag(pr) > mag(r) {
                r = pr;
            }
        }
        (l, r)
    }

    fn collect(&self, stick_dpad: bool) -> u16 {
        use aruanpsx::buttons as b;
        use gilrs::{Axis, Button};
        let mut bits = 0u16;
        let Some(g) = &self.gilrs else {
            return bits;
        };
        for (id, pad) in g.gamepads() {
            let id = usize::from(id);
            for (btn, mask) in [
                (Button::DPadUp, b::UP),
                (Button::DPadDown, b::DOWN),
                (Button::DPadLeft, b::LEFT),
                (Button::DPadRight, b::RIGHT),
                (Button::South, b::CROSS),
                (Button::East, b::CIRCLE),
                (Button::West, b::SQUARE),
                (Button::North, b::TRIANGLE),
                (Button::LeftTrigger, b::L1),
                (Button::RightTrigger, b::R1),
                (Button::LeftTrigger2, b::L2),
                (Button::RightTrigger2, b::R2),
                (Button::Start, b::START),
                (Button::Select, b::SELECT),
            ] {
                if pad.is_pressed(btn) {
                    bits |= mask;
                }
            }
            // Generic-HID fallback — SDL ordinals when gilrs reports
            // the menu buttons as unknown.
            if self.unknown.contains(&(id, 8)) {
                bits |= b::SELECT;
            }
            if self.unknown.contains(&(id, 9)) {
                bits |= b::START;
            }
            if !stick_dpad {
                continue;
            }
            let (x, y) = (pad.value(Axis::LeftStickX), pad.value(Axis::LeftStickY));
            if x < -0.5 {
                bits |= b::LEFT;
            }
            if x > 0.5 {
                bits |= b::RIGHT;
            }
            if y > 0.5 {
                bits |= b::UP;
            }
            if y < -0.5 {
                bits |= b::DOWN;
            }
        }
        bits
    }
}

/// The emulation worker — one `run_frame` per paced tick, frames
/// packed into the shared slot (or recorded as GPU ops when the
/// host-GPU backend is engaged), SPU output pushed to the audio
/// queue, slot-1 memory card flushed on the core's dirty flag.
#[allow(clippy::too_many_arguments)]
fn run(
    game: PathBuf,
    disc: Disc,
    bios: Vec<u8>,
    status: Arc<Mutex<Shared>>,
    frames: Arc<Mutex<wgc::FrameSlot>>,
    gpu: Arc<wgc::GpuState>,
    render: Arc<wgc::RenderShared>,
    stop: Arc<AtomicBool>,
    paused: Arc<AtomicBool>,
    pad: Arc<AtomicU32>,
    turbo: Arc<AtomicBool>,
    hw: Arc<Mutex<Option<HwFrame>>>,
    kind: Arc<AtomicU8>,
    hw_scale: Arc<AtomicU32>,
    pgxp: Arc<AtomicBool>,
    state_req: Arc<Mutex<Option<StateReq>>>,
    state_msg: Arc<Mutex<Option<String>>>,
) {
    let mut emu = Emulator::new(bios);
    emu.insert_disc(disc);
    // Slot-1 memory card lives next to the game as `<cue>.mcd` —
    // the same scheme the crate's own play frontend uses.
    let mut card_name = game.clone().into_os_string();
    card_name.push(".mcd");
    let card_path = PathBuf::from(card_name);
    if let Ok(img) = std::fs::read(&card_path) {
        emu.bus.sio.set_card_image(0, &img);
    }
    let audio: AudioQueue = Arc::new(Mutex::new(VecDeque::with_capacity(16384)));
    let _stream = start_audio(audio.clone(), SRC_RATE);
    status.lock().unwrap_or_else(|p| p.into_inner()).status = xenia::Status::Capturing;

    let mut fb = Vec::new();
    let mut scratch = Vec::new();
    // Host-GPU backend state — `cur_scale` tracks what's applied to
    // the core; `last_vram` is the shared CPU-mirror snapshot the
    // Upload/Resolve ops need (re-taken only when one appears).
    let mut cur_scale = 1u32;
    let mut last_vram: Option<Arc<Vec<u16>>> = None;
    let mut hw_seq = 0u64;
    // Non-zero: the next hw frame re-seeds the renderer (`resync_op`).
    // 1 after FMV (24bpp frames dropped their ops), 2 after a state load.
    let mut hw_resync = 0u8;
    let mut pacer = Pacer::new();
    let mut emulated = 0u64;
    let aq_log = std::env::var_os("AES_PSX_AQLOG").is_some();
    let mut aq_min = usize::MAX;
    let mut rf_max = Duration::ZERO;
    while !stop.load(Ordering::Relaxed) {
        let req = state_req.lock().unwrap_or_else(|p| p.into_inner()).take();
        if let Some(req) = req {
            let msg = match req {
                StateReq::Save(n) => {
                    // Screenshot of the current display, embedded for
                    // the state manager (native res, both render paths).
                    let (w, h) = emu.framebuffer(&mut fb);
                    let png = encode_png(&fb[..w * h], w, h).unwrap_or_default();
                    let bytes = pack_state(&png, &emu.save_state());
                    match write_atomic(&state_path(&game, n), &bytes) {
                        Ok(()) => format!("State saved to slot {n}"),
                        Err(e) => format!("Save state failed: {e}"),
                    }
                }
                StateReq::Load(n) => match std::fs::read(state_path(&game, n)) {
                    Err(_) => format!("Slot {n} is empty"),
                    Ok(bytes) => match emu.load_state(unpack_state(&bytes).1) {
                        Err(e) => format!("Load state failed: {e}"),
                        Ok(()) => {
                            // Renderer: drop queued frames, rebuild its
                            // VRAM + target from the restored machine.
                            hw.lock().unwrap_or_else(|p| p.into_inner()).take();
                            last_vram = None;
                            hw_resync = 2;
                            audio.lock().unwrap_or_else(|p| p.into_inner()).clear();
                            pacer.restart();
                            // Show the restored picture at once (even while
                            // paused) through the CPU path, as FMV frames
                            // do; the next frame resumes the hw path.
                            let (w, h) = emu.framebuffer(&mut fb);
                            publish_frame(&frames, &render, &fb[..w * h], w, h, &mut scratch, PSX_DISPLAY_ASPECT);
                            kind.store(0, Ordering::Release);
                            gpu.arrived.fetch_add(1, Ordering::Relaxed);
                            format!("State loaded from slot {n}")
                        }
                    },
                },
            };
            *state_msg.lock().unwrap_or_else(|p| p.into_inner()) = Some(msg);
        }
        if paused.load(Ordering::Relaxed) {
            // Keep the pacing baseline current so resume doesn't
            // burst frames to catch up; the audio ring drains to
            // silence on its own.
            pacer.restart();
            std::thread::sleep(Duration::from_millis(10));
            continue;
        }
        // Live resolution switching — the context menu writes the
        // atomic; attach/detach the hw backend between frames.
        let want = norm_scale(hw_scale.load(Ordering::Relaxed));
        if want != cur_scale {
            emu.set_hw_render(want > 1);
            let _ = emu.set_internal_resolution_scale(want as u8);
            cur_scale = want;
            last_vram = None;
            hw.lock().unwrap_or_else(|p| p.into_inner()).take();
        }
        // PGXP is a data-flow flag — no surface rebuild, safe to
        // reapply every frame.
        emu.set_pgxp(pgxp.load(Ordering::Relaxed));
        emu.set_pad(PadInput(!(pad.load(Ordering::Relaxed) as u16)));
        let rf_t = Instant::now();
        emu.run_frame();
        if aq_log {
            rf_max = rf_max.max(rf_t.elapsed());
        }
        emulated += 1;
        if turbo.load(Ordering::Relaxed) {
            audio.lock().unwrap_or_else(|p| p.into_inner()).clear();
            pacer.restart();
        } else {
            {
                let mut q = audio.lock().unwrap_or_else(|p| p.into_inner());
                keep_audio_lead(&mut q, SRC_RATE as u32);
                for s in emu.take_audio().chunks_exact(2) {
                    q.push_back((s[0], s[1]));
                }
                // Cap latency at ~150 ms — drop the oldest pairs.
                while q.len() > 6615 {
                    q.pop_front();
                }
                if aq_log {
                    aq_min = aq_min.min(q.len());
                    if emulated % 120 == 0 {
                        let uu = AUDIO_UNDERRUNS.swap(0, Ordering::Relaxed);
                        xenia::session_log(&format!(
                            "aq f={emulated} qmin={aq_min} qnow={} rfmax={:?} underrun={uu} scale={cur_scale}",
                            q.len(),
                            rf_max
                        ));
                        aq_min = usize::MAX;
                        rf_max = Duration::ZERO;
                    }
                }
            }
            // Present on the frame's deadline. The hw path can't skip a
            // frame (its op stream must be replayed in full), so frames
            // run to catch up are shown at once.
            let pace = pacer.next(emu.refresh_rate());
            if !pace.wait.is_zero() {
                std::thread::sleep(pace.wait);
            }
        }
        if emu.hw_render() && !emu.gpu_display_is_24bpp() {
            // Host-GPU path — the draw commands are an op stream the
            // view's `psx_gpu` renderer replays. 24bpp display reads
            // packed VRAM the backend can't present, so FMVs fall
            // through to the CPU framebuffer like `play_gpu` does.
            let mut ops = emu.take_gpu_hw_ops();
            // Frames drained while the display was 24bpp (FMV) or a
            // state load took their ops with them — push the whole
            // mirror once on the next presentable frame.
            if std::mem::take(&mut hw_resync) != 0 {
                emu.bus.gpu.sync_native_vram();
                ops.insert(0, resync_op(Arc::new(emu.bus.gpu.vram.clone())));
            }
            if DUMP_REQ.load(Ordering::Relaxed) > 0 {
                let left = DUMP_REQ.fetch_sub(1, Ordering::Relaxed);
                emu.bus.gpu.sync_native_vram();
                dump_hw_frame(left, &ops, &emu.bus.gpu.vram, emu.gpu_display_crop());
            }
            // Upload/Resolve ops carry their own pixels; the full
            // snapshot only seeds a fresh renderer.
            if last_vram.is_none() {
                last_vram = Some(Arc::new(emu.bus.gpu.vram.clone()));
            }
            hw_seq += 1;
            let frame = HwFrame {
                ops,
                vram: last_vram.clone().unwrap(),
                crop: emu.gpu_display_crop(),
                seq: hw_seq,
                display_on: emu.bus.gpu.display_enabled(),
            };
            psx_gpu::merge_frame(
                &mut hw.lock().unwrap_or_else(|p| p.into_inner()),
                frame,
            );
            kind.store(1, Ordering::Release);
        } else {
            // 24bpp frame — the ops exist but are unpresentable;
            // drain so they don't accumulate into the next batch.
            let ops = if emu.hw_render() {
                if hw_resync == 0 {
                    hw_resync = 1;
                }
                emu.take_gpu_hw_ops()
            } else {
                Vec::new()
            };
            let (w, h) = emu.framebuffer(&mut fb);
            if DUMP_REQ.load(Ordering::Relaxed) > 0 {
                // F9 during FMV / the 1x path: same files as the hw
                // dump plus the displayed frame itself — the op stream
                // alone can't show a 24bpp movie.
                let left = DUMP_REQ.fetch_sub(1, Ordering::Relaxed);
                dump_hw_frame(left, &ops, &emu.bus.gpu.vram, emu.gpu_display_crop());
                dump_cpu_frame(left, &fb[..w * h], w, h, emu.gpu_display_is_24bpp());
            }
            publish_frame(&frames, &render, &fb[..w * h], w, h, &mut scratch, PSX_DISPLAY_ASPECT);
            kind.store(0, Ordering::Release);
        }
        gpu.arrived.fetch_add(1, Ordering::Relaxed);
        if emu.bus.sio.take_card_dirty(0) {
            let _ = std::fs::write(&card_path, emu.bus.sio.card_image(0));
        }
    }
    if emu.bus.sio.take_card_dirty(0) {
        let _ = std::fs::write(&card_path, emu.bus.sio.card_image(0));
    }
    status.lock().unwrap_or_else(|p| p.into_inner()).status = xenia::Status::Exited;
}

/// Pack the core's 0x00RRGGBB framebuffer into the slot's RGBA
/// buffer, folding in brightness/saturation/tint exactly like the
/// Savestate request handled by the worker between frames.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum StateReq {
    Save(u8),
    Load(u8),
}

/// Number of savestate slots offered by the menu.
pub const STATE_SLOTS: u8 = 9;

/// `<disc image>.state<N>` next to the game, like the `.mcd` card.
pub fn state_path(game: &Path, slot: u8) -> PathBuf {
    let mut n = game.as_os_str().to_owned();
    n.push(format!(".state{slot}"));
    PathBuf::from(n)
}

/// Save-state container: `AESSTATE`, u32 version, u32 PNG length, the
/// PNG screenshot taken at save time, then the core's state verbatim.
/// Files without the magic are pre-screenshot states (raw core bytes).
const STATE_MAGIC: &[u8; 8] = b"AESSTATE";
const STATE_VERSION: u32 = 1;

pub(crate) fn pack_state(png: &[u8], core: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(16 + png.len() + core.len());
    out.extend_from_slice(STATE_MAGIC);
    out.extend_from_slice(&STATE_VERSION.to_le_bytes());
    out.extend_from_slice(&(png.len() as u32).to_le_bytes());
    out.extend_from_slice(png);
    out.extend_from_slice(core);
    out
}

/// Split a state file into `(screenshot PNG, core state)`. Legacy raw
/// states (and a truncated header) pass through whole with no PNG.
pub(crate) fn unpack_state(bytes: &[u8]) -> (Option<&[u8]>, &[u8]) {
    if bytes.len() < 16 || &bytes[..8] != STATE_MAGIC {
        return (None, bytes);
    }
    let len = u32::from_le_bytes(bytes[12..16].try_into().unwrap()) as usize;
    match bytes.get(16..16 + len) {
        Some(png) => (Some(png).filter(|p| !p.is_empty()), &bytes[16 + len..]),
        None => (None, bytes),
    }
}

/// The screenshot embedded in a slot's state — for the state manager.
/// `None` for an empty slot or a state saved before screenshots.
#[allow(dead_code)] // consumer (state manager UI) not built yet
pub fn state_screenshot(game: &Path, slot: u8) -> Option<image::RgbaImage> {
    let bytes = std::fs::read(state_path(game, slot)).ok()?;
    let png = unpack_state(&bytes).0?;
    image::load_from_memory_with_format(png, image::ImageFormat::Png)
        .ok()
        .map(|i| i.to_rgba8())
}

/// The core's 0x00RRGGBB frame as an RGB PNG.
pub(crate) fn encode_png(fb: &[u32], w: usize, h: usize) -> Option<Vec<u8>> {
    if w == 0 || h == 0 || fb.len() < w * h {
        return None;
    }
    let rgb: Vec<u8> = fb[..w * h]
        .iter()
        .flat_map(|&p| [(p >> 16) as u8, (p >> 8) as u8, p as u8])
        .collect();
    let mut out = Vec::new();
    image::ImageEncoder::write_image(
        image::codecs::png::PngEncoder::new(&mut out),
        &rgb,
        w as u32,
        h as u32,
        image::ExtendedColorType::Rgb8,
    )
    .ok()?;
    Some(out)
}

/// Write via a temp file + rename so a crash never leaves half a state.
pub(crate) fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(&tmp, path)
}

/// The op that re-seeds the host renderer after frames whose ops were
/// dropped. It must be a Resolve (VRAM texture AND scaled target): a
/// texture-only Upload left the target stale wherever the game cleared
/// or drew during the dropped frames — Parasite Eve flips to 24bpp for
/// a few frames before its publisher screen, then redraws only the text
/// sprite each frame, so the stale target (palette/texture-looking
/// garbage along the bottom) stayed until the intro movie.
fn resync_op(vram: Arc<Vec<u16>>) -> HwOp {
    HwOp::Resolve { x0: 0, y0: 0, x1: 1024, y1: 512, data: vram }
}

/// Frames still to be written by the diagnostic dump (F9 requests a
/// few consecutive ones) - see `dump_hw_frame`.
pub static DUMP_REQ: AtomicU32 = AtomicU32::new(0);

/// Ask the worker to dump the next few host-GPU frames (op stream +
/// VRAM) into `%TEMP%es_psx_dumps` for offline replay.
pub fn request_dump(frames: u32) {
    DUMP_REQ.store(frames, Ordering::Relaxed);
}

/// Same layout as AruanPSX's `headless --hw-dump`, so `hw_shot_render`
/// can replay it: ops (tag + rect + pixels, or a prim record), the
/// full VRAM and the display crop.
fn dump_hw_frame(idx: u32, ops: &[HwOp], vram: &[u16], crop: (u32, u32, u32, u32)) {
    let dir = std::env::temp_dir().join("aes_psx_dumps");
    let _ = std::fs::create_dir_all(&dir);
    let mut b = Vec::new();
    for op in ops {
        match op {
            HwOp::Resolve { x0, y0, x1, y1, data } | HwOp::Upload { x0, y0, x1, y1, data } => {
                b.push(if matches!(op, HwOp::Resolve { .. }) { 0u8 } else { 1u8 });
                for v in [x0, y0, x1, y1] {
                    b.extend(v.to_le_bytes());
                }
                for v in data.iter() {
                    b.extend(v.to_le_bytes());
                }
            }
            HwOp::Prim(p) => {
                b.push(2u8);
                for v in &p.verts {
                    b.extend(v.x.to_le_bytes());
                    b.extend(v.y.to_le_bytes());
                    b.extend(v.xf.to_le_bytes());
                    b.extend(v.yf.to_le_bytes());
                    b.extend(v.u.to_le_bytes());
                    b.extend(v.v.to_le_bytes());
                    b.extend([v.r, v.g, v.b, v.pad]);
                }
                b.extend([p.n, p.pad]);
                b.extend(p.tpage.to_le_bytes());
                b.extend(p.clut.to_le_bytes());
                b.extend(p.texwin.to_le_bytes());
                b.extend(p.col.to_le_bytes());
                b.extend(p.flags.to_le_bytes());
                b.extend(p.pad2.to_le_bytes());
                for v in p.clip {
                    b.extend(v.to_le_bytes());
                }
                for v in p.uv_bounds {
                    b.extend(v.to_le_bytes());
                }
            }
        }
    }
    let stem = dir.join(format!("f{idx}"));
    let p = |suffix: &str| format!("{}_{suffix}", stem.display());
    let _ = std::fs::write(p("ops.bin"), &b);
    let v: Vec<u8> = vram.iter().flat_map(|c| c.to_le_bytes()).collect();
    let _ = std::fs::write(p("vram.bin"), v);
    let _ = std::fs::write(
        p("crop.txt"),
        format!("{} {} {} {}", crop.0, crop.1, crop.2, crop.3),
    );
}

/// CPU-path companion to `dump_hw_frame`: the frame as displayed
/// (`f<idx>_frame.png`) and the display mode (`f<idx>_mode.txt`).
fn dump_cpu_frame(idx: u32, fb: &[u32], w: usize, h: usize, is_24bpp: bool) {
    let dir = std::env::temp_dir().join("aes_psx_dumps");
    let _ = std::fs::create_dir_all(&dir);
    if let Some(png) = encode_png(fb, w, h) {
        let _ = std::fs::write(dir.join(format!("f{idx}_frame.png")), png);
    }
    let mode = if is_24bpp { "24bpp" } else { "15bpp-cpu" };
    let _ = std::fs::write(dir.join(format!("f{idx}_mode.txt")), format!("{mode} {w}x{h}"));
}

/// WGC BGRA→RGBA swizzle (identical math, same fast path). The frame
/// is published whole at a fixed 4:3 — the PSX's display aspect; the
/// context-menu aspect options stay the manual override.
pub(crate) fn publish_frame(
    frames: &Arc<Mutex<wgc::FrameSlot>>,
    render: &Arc<wgc::RenderShared>,
    fb: &[u32],
    w: usize,
    h: usize,
    scratch: &mut Vec<u8>,
    aspect: f32,
) {
    let bright = f32::from_bits(render.brightness.load(Ordering::Relaxed));
    let sat = f32::from_bits(render.saturation.load(Ordering::Relaxed));
    let tint = render.tint.load(Ordering::Relaxed);
    let adjust =
        (bright - 1.0).abs() > 0.001 || (sat - 1.0).abs() > 0.001 || tint != 0xFF_FF_FF;
    scratch.clear();
    scratch.resize(w * h * 4, 0);
    let dst: &mut [u32] = bytemuck::cast_slice_mut(scratch);
    let convert = |dst: &mut [u32], fb: &[u32]| convert_pixels(dst, fb, adjust, bright, sat, tint);
    // Upscaled pictures (the 3DS at 4x: ~3 Mpx) on a few threads.
    if dst.len() >= 1 << 20 {
        let parts = std::thread::available_parallelism().map_or(1, |n| n.get()).clamp(1, 4);
        let per = dst.len().div_ceil(parts);
        std::thread::scope(|s| {
            for (d, f) in dst.chunks_mut(per).zip(fb.chunks(per)) {
                s.spawn(move || convert(d, f));
            }
        });
    } else {
        convert(dst, fb);
    }
    let mut slot = frames.lock().unwrap_or_else(|p| p.into_inner());
    slot.w = w;
    slot.h = h;
    slot.aspect = aspect;
    std::mem::swap(scratch, &mut slot.rgba);
    slot.seq += 1;
}

/// 0x00RRGGBB -> RGBA (red low), with the brightness / saturation / tint
/// adjustment when `adjust`.
fn convert_pixels(dst: &mut [u32], fb: &[u32], adjust: bool, bright: f32, sat: f32, tint: u32) {
    for (d, &p) in dst.iter_mut().zip(fb.iter()) {
        let r = ((p >> 16) & 0xFF) as f32;
        let g = ((p >> 8) & 0xFF) as f32;
        let b = (p & 0xFF) as f32;
        *d = if !adjust {
            // 0xRRGGBB → RGBA u32 (R in the low byte): swap R and B.
            ((p & 0xFF) << 16) | (p & 0xFF00) | ((p >> 16) & 0xFF) | 0xFF00_0000
        } else {
            let luma = 0.299 * r + 0.587 * g + 0.114 * b;
            let adj = |c: f32, t: u32| {
                ((luma + (c - luma) * sat) * bright * t as f32 / 255.0).clamp(0.0, 255.0) as u32
            };
            adj(r, (tint >> 16) & 0xFF)
                | (adj(g, (tint >> 8) & 0xFF) << 8)
                | (adj(b, tint & 0xFF) << 16)
                | 0xFF00_0000
        };
    }
}

/// Samples dropped by the callback hitting an empty queue (diag).
pub(crate) static AUDIO_UNDERRUNS: AtomicU64 = AtomicU64::new(0);
/// Silence samples `keep_audio_lead` inserted (a gap the listener hears
/// just like an underrun) — diagnostics.
pub(crate) static AUDIO_PADDED: AtomicU64 = AtomicU64::new(0);

/// Open the default output device; the callback linearly resamples
/// the `src_rate` stereo queue to the device rate (same shape as the
/// crate's own frontends). `None` runs the session silent.
/// Dynamic rate control for the audio output: the emulation runs on the
/// wall clock and the sound card on its own crystal, so a fixed
/// resampling step slowly drains or overfills the queue (an underrun —
/// a held sample, audible as a stutter — or a cap drop). Playing up to
/// 0.5% faster/slower, in proportion to how far the queue is from its
/// target, keeps it there; 0.5% is far below an audible pitch change.
pub(crate) fn rate_trim(fill: usize, target: f64) -> f64 {
    1.0 + ((fill as f64 - target) / target * 0.005).clamp(-0.005, 0.005)
}

pub(crate) fn start_audio(queue: AudioQueue, src_rate: f64) -> Option<cpal::Stream> {
    use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
    let dev = cpal::default_host().default_output_device()?;
    let cfg = dev.default_output_config().ok()?;
    let config = cfg.config();
    let rate = config.sample_rate;
    let channels = config.channels as usize;
    if channels == 0 {
        return None;
    }
    let base = src_rate / rate as f64;
    let target = src_rate / 10.0;
    // `AES_MUTE_AUDIO`: play silence but consume the queue as usual
    // (timing / underrun measurements without sound).
    let gain = if std::env::var_os("AES_MUTE_AUDIO").is_some() { 0.0 } else { 1.0 };
    let mut pos = 0.0f64;
    let mut cur = (0i16, 0i16);
    let mut next = (0i16, 0i16);
    let mut pull = move |q: &mut VecDeque<(i16, i16)>, step: f64| -> (f32, f32) {
        pos += step;
        while pos >= 1.0 {
            pos -= 1.0;
            cur = next;
            match q.pop_front() {
                Some(s) => next = s,
                None => {
                    AUDIO_UNDERRUNS.fetch_add(1, Ordering::Relaxed);
                }
            }
        }
        let t = pos as f32;
        let l = cur.0 as f32 + (next.0 as f32 - cur.0 as f32) * t;
        let r = cur.1 as f32 + (next.1 as f32 - cur.1 as f32) * t;
        (gain * l / 32768.0, gain * r / 32768.0)
    };
    let err = |e| xenia::session_log(&format!("psx audio error: {e}"));
    let stream = match cfg.sample_format() {
        cpal::SampleFormat::F32 => dev
            .build_output_stream(
                config.clone(),
                move |out: &mut [f32], _| {
                    let mut q = queue.lock().unwrap_or_else(|p| p.into_inner());
                    let step = base * rate_trim(q.len(), target);
                    for frame in out.chunks_mut(channels) {
                        let (l, r) = pull(&mut q, step);
                        frame[0] = l;
                        for s in frame.iter_mut().skip(1) {
                            *s = r;
                        }
                    }
                },
                err,
                None,
            )
            .ok()?,
        cpal::SampleFormat::I16 => {
            let queue = queue.clone();
            dev.build_output_stream(
                config,
                move |out: &mut [i16], _| {
                    let mut q = queue.lock().unwrap_or_else(|p| p.into_inner());
                    let step = base * rate_trim(q.len(), target);
                    for frame in out.chunks_mut(channels) {
                        let (l, r) = pull(&mut q, step);
                        frame[0] = (l * 32767.0) as i16;
                        for s in frame.iter_mut().skip(1) {
                            *s = (r * 32767.0) as i16;
                        }
                    }
                },
                err,
                None,
            )
            .ok()?
        }
        _ => return None,
    };
    stream.play().ok()?;
    Some(stream)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Runs `works` (per-frame emulation times) through the pacer on a
    /// simulated clock; returns the gaps between presented frames and the
    /// simulated time at the end.
    fn simulate(rate: f64, works: &[Duration]) -> (Vec<Duration>, Duration) {
        let mut p = Pacer::new();
        let mut t = Duration::ZERO;
        let mut shown = Vec::new();
        for &w in works {
            t += w;
            let pace = p.next_at(t, rate);
            t += pace.wait;
            if pace.show {
                shown.push(t);
            }
        }
        (shown.windows(2).map(|w| w[1] - w[0]).collect(), t)
    }

    fn present_gaps(rate: f64, works: &[Duration]) -> Vec<Duration> {
        simulate(rate, works).0
    }

    #[test]
    fn pacer_never_bursts_after_a_hitch() {
        let period = Duration::from_secs_f64(1.0 / 60.0);
        let mut works = vec![Duration::from_millis(2); 120];
        works[40] = Duration::from_millis(80); // a ~5-frame stall
        works[80] = Duration::from_millis(25); // just over one period
        let gaps = present_gaps(60.0, &works);
        // Catching up used to show the frames run to catch up back-to-back
        // at hundreds of fps; shown frames now stay >= 3/4 period apart.
        assert!(gaps.iter().all(|g| *g >= period * 3 / 4), "{gaps:?}");
    }

    #[test]
    fn pacer_catches_up_after_a_hitch_so_no_audio_is_lost() {
        // The frames behind a hitch are emulated (and their audio queued),
        // not dropped: 120 frames still take 2 s of wall time, exactly as
        // without the stall. Dropping them lost ~80 ms of sound per hitch.
        let mut works = vec![Duration::from_millis(2); 120];
        works[40] = Duration::from_millis(80);
        let (_, end) = simulate(60.0, &works);
        assert!(end.abs_diff(Duration::from_secs(2)) < Duration::from_millis(1), "{end:?}");
    }

    #[test]
    fn pacer_follows_a_changing_refresh_rate() {
        // Interlaced N64 fields alternate between two rates; the schedule
        // advances by each frame's own period instead of restarting.
        let mut p = Pacer::new();
        let mut t = Duration::ZERO;
        for i in 0..120 {
            let rate = if i % 2 == 0 { 59.0 } else { 61.0 };
            t += Duration::from_micros(500);
            let pace = p.next_at(t, rate);
            assert!(pace.show, "never behind");
            t += pace.wait;
        }
        let want = 60.0 * (1.0 / 59.0 + 1.0 / 61.0);
        assert!((t.as_secs_f64() - want).abs() < 1e-6, "{t:?} vs {want}");
    }

    #[test]
    fn audio_rate_trim_steers_the_queue_to_its_target() {
        assert_eq!(rate_trim(4_800, 4_800.0), 1.0);
        // Overfilled: play faster; starved: slower; never past 0.5%.
        assert!(rate_trim(6_000, 4_800.0) > 1.0);
        assert!(rate_trim(2_000, 4_800.0) < 1.0);
        assert_eq!(rate_trim(100_000, 4_800.0), 1.005);
        assert_eq!(rate_trim(0, 4_800.0), 0.995);
    }

    #[test]
    fn pacer_starts_on_the_schedule() {
        let period = Duration::from_secs_f64(1.0 / 60.0);
        let gaps = present_gaps(60.0, &[Duration::from_millis(1); 30]);
        for g in gaps {
            assert!(g.abs_diff(period) < Duration::from_micros(10), "{g:?}");
        }
    }

    #[test]
    fn pacer_caps_a_fast_core_at_the_refresh_rate() {
        // Light frames never present faster than the rate, whatever the
        // work time.
        let period = Duration::from_secs_f64(1.0 / 60.0);
        let works: Vec<_> = (0..200).map(|i| Duration::from_micros(500 + (i * 7919 % 12000))).collect();
        let gaps = present_gaps(60.0, &works);
        let total: Duration = gaps.iter().sum();
        let fps = gaps.len() as f64 / total.as_secs_f64();
        assert!((fps - 60.0).abs() < 0.1, "{fps}");
        assert!(gaps.iter().all(|g| *g + Duration::from_micros(10) >= period), "{gaps:?}");
    }

    #[test]
    fn pacer_keeps_a_slow_core_at_its_own_speed() {
        // Frames that take longer than a period are shown as they come.
        let works = vec![Duration::from_millis(21); 60];
        let gaps = present_gaps(60.0, &works);
        assert!(gaps.iter().all(|g| g.abs_diff(Duration::from_millis(21)) < Duration::from_micros(10)), "{gaps:?}");
    }

    #[test]
    fn audio_lead_is_seeded_with_silence_only_when_low() {
        let mut q = VecDeque::new();
        keep_audio_lead(&mut q, 48_000);
        assert_eq!(q.len(), 4_800);
        assert!(q.iter().all(|s| *s == (0, 0)));
        // A healthy backlog is left alone.
        q.truncate(2_000);
        keep_audio_lead(&mut q, 48_000);
        assert_eq!(q.len(), 2_000);
        // Under a third of the lead (a hitch drained it): topped up.
        q.truncate(1_000);
        q[0] = (7, 7);
        keep_audio_lead(&mut q, 48_000);
        assert_eq!(q.len(), 4_800);
        assert_eq!(q[0], (7, 7), "queued samples keep playing first");
    }

    /// The RGB pack must byte-match the WGC swizzle's output — the
    /// presentation layer consumes both paths identically.
    #[test]
    fn publish_packs_rgb_and_forces_alpha() {
        let frames = Arc::new(Mutex::new(wgc::FrameSlot::default()));
        let render = Arc::new(wgc::RenderShared::default());
        let fb = vec![0x00FF_0000u32, 0x0000_FF00, 0x0000_00FF, 0x00AB_CDEF];
        let mut scratch = Vec::new();
        publish_frame(&frames, &render, &fb, 2, 2, &mut scratch, PSX_DISPLAY_ASPECT);
        let slot = frames.lock().unwrap_or_else(|p| p.into_inner());
        assert_eq!((slot.w, slot.h, slot.seq), (2, 2, 1));
        // The 4:3 display hint rides every frame — PSX modes have
        // non-square pixels, so pixel aspect is never display aspect.
        assert!((slot.aspect - 4.0 / 3.0).abs() < 1e-6);
        // u32 LE bytes are Color32 [r,g,b,a] — R/B swapped vs the
        // core's 0xRRGGBB layout, alpha forced to 0xFF.
        let px: &[u32] = bytemuck::cast_slice(&slot.rgba);
        assert_eq!(
            px,
            &[0xFF00_00FF, 0xFF00_FF00, 0xFFFF_0000, 0xFFEF_CDAB]
        );
    }

    /// Render adjustments fold into the pack like the WGC path — a
    /// half tint on white lands at 0x80 per channel.
    #[test]
    fn publish_applies_tint() {
        let frames = Arc::new(Mutex::new(wgc::FrameSlot::default()));
        let render = Arc::new(wgc::RenderShared::default());
        render.tint.store(0x80_80_80, Ordering::Relaxed);
        let fb = vec![0x00FF_FFFFu32];
        let mut scratch = Vec::new();
        publish_frame(&frames, &render, &fb, 1, 1, &mut scratch, PSX_DISPLAY_ASPECT);
        let slot = frames.lock().unwrap_or_else(|p| p.into_inner());
        let px: &[u32] = bytemuck::cast_slice(&slot.rgba);
        assert_eq!(px[0], 0xFF80_8080);
    }

    /// The display window publishes whole at a fixed 4:3 — borders,
    /// letterbox, and overscan margins are content and stay put; the
    /// context-menu aspect options are the manual override.
    #[test]
    fn publish_full_frame_at_fixed_aspect() {
        let (w, h) = (512usize, 240usize);
        let fb = vec![0x0000_FF00u32; w * h];
        let frames = Arc::new(Mutex::new(wgc::FrameSlot::default()));
        let render = Arc::new(wgc::RenderShared::default());
        let mut scratch = Vec::new();
        publish_frame(&frames, &render, &fb, w, h, &mut scratch, PSX_DISPLAY_ASPECT);
        let slot = frames.lock().unwrap_or_else(|p| p.into_inner());
        assert_eq!((slot.w, slot.h), (w, h));
        assert_eq!(slot.rgba.len(), w * h * 4);
        assert_eq!(slot.aspect, PSX_DISPLAY_ASPECT);
    }

    /// BIOS scan prefers scph*/bios* names among same-size files and
    /// rejects wrong-length dumps.
    #[test]
    fn find_bios_prefers_named_dumps() {
        let dir = std::env::temp_dir().join(format!("aes_psx_bios_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("random.bin"), vec![0u8; BIOS_LEN as usize]).unwrap();
        std::fs::write(dir.join("scph5501.bin"), vec![0u8; BIOS_LEN as usize]).unwrap();
        std::fs::write(dir.join("short.bin"), vec![0u8; 128]).unwrap();
        let found = list_bios(&dir);
        assert_eq!(found.len(), 2, "the short file is not a BIOS");
        assert_eq!(found[0].file_name().unwrap(), "scph5501.bin");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The built-in AES-PSX BIOS is the default (and the fallback when a
    /// chosen dump is gone); a chosen dump file wins; the selector lists
    /// the built-in one first.
    #[test]
    fn builtin_bios_is_the_default_and_dumps_are_selectable() {
        let mut cfg = settings::Emulation::default();
        assert_eq!(resolve_bios(&cfg), Bios::Builtin);
        assert_eq!(Bios::Builtin.bytes().unwrap().len(), BIOS_LEN as usize);
        let dir = std::env::temp_dir().join(format!("aes_psx_pick_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let dump = dir.join("scph1001.bin");
        std::fs::write(&dump, vec![7u8; BIOS_LEN as usize]).unwrap();
        cfg.emulators.insert(super::super::ARUANPSX_HANDLER.into(), dump.to_string_lossy().into_owned());
        assert_eq!(resolve_bios(&cfg), Bios::File(dump.clone()));
        let choices = bios_choices(&cfg);
        assert_eq!(choices[0].1, BUILTIN_BIOS);
        assert!(choices.iter().any(|(_, v)| Path::new(v) == dump), "the chosen dump is listed");
        cfg.emulators.insert(super::super::ARUANPSX_HANDLER.into(), BUILTIN_BIOS.into());
        assert_eq!(resolve_bios(&cfg), Bios::Builtin);
        std::fs::remove_file(&dump).unwrap();
        cfg.emulators.insert(super::super::ARUANPSX_HANDLER.into(), dump.to_string_lossy().into_owned());
        assert_eq!(resolve_bios(&cfg), Bios::Builtin, "a missing dump falls back");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// No pads attached → zero bitmask, no notes, no panic. Covers
    /// the gilrs-less machine (Gilrs::new fails → gilrs: None) as
    /// well as a pad-free desktop.
    /// Slots live next to the disc image, one file per slot, and the
    /// atomic writer leaves no temp file behind.
    #[test]
    fn state_slots_are_per_game_files_written_atomically() {
        let dir = std::env::temp_dir().join(format!("aes_state_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let game = dir.join("Game (USA).cue");
        let p3 = state_path(&game, 3);
        assert_eq!(p3.file_name().unwrap().to_string_lossy(), "Game (USA).cue.state3");
        assert_ne!(state_path(&game, 3), state_path(&game, 4));
        write_atomic(&p3, b"one").unwrap();
        write_atomic(&p3, b"two").unwrap();
        assert_eq!(std::fs::read(&p3).unwrap(), b"two");
        assert!(!dir.join("Game (USA).cue.state3.tmp").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Saves embed a screenshot of the current frame for the state
    /// manager; the core state rides behind it untouched, and states
    /// saved before the container still load.
    #[test]
    fn state_embeds_screenshot_and_keeps_legacy_loadable() {
        let fb = [0x00FF_0000u32, 0x0000_FF00, 0x0000_00FF, 0x00FF_FFFF];
        let png = encode_png(&fb, 2, 2).expect("png");
        let core = b"ARSV-core-state-bytes".to_vec();
        let packed = pack_state(&png, &core);
        let (shot, state) = unpack_state(&packed);
        assert_eq!(shot, Some(&png[..]));
        assert_eq!(state, &core[..]);
        // Legacy raw state: no screenshot, bytes pass through whole.
        assert_eq!(unpack_state(&core), (None, &core[..]));
        // A failed encode still produces a loadable state.
        assert_eq!(unpack_state(&pack_state(&[], &core)), (None, &core[..]));

        let dir = std::env::temp_dir().join(format!("aes_shot_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let game = dir.join("Game.cue");
        write_atomic(&state_path(&game, 1), &packed).unwrap();
        let img = state_screenshot(&game, 1).expect("embedded screenshot");
        assert_eq!(img.dimensions(), (2, 2));
        assert_eq!(img.get_pixel(0, 0).0, [255, 0, 0, 255]);
        assert_eq!(img.get_pixel(1, 1).0, [255, 255, 255, 255]);
        write_atomic(&state_path(&game, 2), &core).unwrap();
        assert!(state_screenshot(&game, 2).is_none());
        assert!(state_screenshot(&game, 3).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Parasite Eve ships as CloneCD — .img (or its .ccd) must reach
    /// the core instead of the "use DuckStation" notice.
    /// After dropped frames (24bpp FMV, state load) the re-seed must
    /// redraw the scaled target too, not just the VRAM texture.
    #[test]
    fn resync_refreshes_render_target() {
        let op = resync_op(Arc::new(vec![0u16; 1024 * 512]));
        assert!(
            matches!(op, HwOp::Resolve { x0: 0, y0: 0, x1: 1024, y1: 512, .. }),
            "resync must be a full-VRAM Resolve"
        );
    }

    #[test]
    fn embedded_core_accepts_clonecd_images() {
        for ext in ["cue", "bin", "img", "ccd", "pbp"] {
            assert!(accepts_disc(ext), "{ext}");
        }
        for ext in ["chd", "iso", "m3u"] {
            assert!(!accepts_disc(ext), "{ext}");
        }
    }

    /// Turning a pad on announced "DISCONNECTED": the backend also
    /// reported a stale entry's Disconnected after the new Connected,
    /// and the last event won. The note follows final state.
    #[test]
    fn pad_note_follows_final_connection_state() {
        let pad = |c: bool| (c, "Xbox Controller".to_string());
        // Connected + stale disconnect in one batch → connected.
        assert_eq!(
            pad_note(&[pad(true), pad(false)], 1, 0).as_deref(),
            Some("GAMEPAD CONNECTED — Xbox Controller")
        );
        assert_eq!(
            pad_note(&[pad(false), pad(true)], 1, 0).as_deref(),
            Some("GAMEPAD CONNECTED — Xbox Controller")
        );
        // A real unplug.
        assert_eq!(pad_note(&[pad(false)], 0, 1).as_deref(), Some("GAMEPAD DISCONNECTED"));
        // Vanished without an event (Bluetooth drop).
        assert_eq!(pad_note(&[], 0, 1).as_deref(), Some("GAMEPAD DISCONNECTED"));
        // Nothing happened.
        assert_eq!(pad_note(&[], 1, 1), None);
    }

    #[test]
    fn gamepad_without_pads_is_inert() {
        let mut g = Gamepad::new();
        assert_eq!(g.bits(), 0);
        // Pump may legitimately surface a note if a pad state changed
        // between init and now; only require no panic and sane bits.
        let _ = g.pump();
        assert_eq!(g.bits(), 0);
        // A session's default gamepad must be inert the same way.
        assert_eq!(Session::dummy(PathBuf::from("game.cue")).gamepad.bits(), 0);
    }
}
