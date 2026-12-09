//! Embedded AruanCPSX core — CPS-1, CPS-2 and CPS-3 arcade sets run
//! in-process, the FBN section's built-in handler. Same session surface as the
//! embedded PSX core (`psx::Session`): frames land in a CPU-side
//! `wgc::FrameSlot`, audio in the shared cpal queue, input arrives
//! as the PSX pad bitmask (keyboard + gilrs merge) and is remapped
//! to the arcade panel here.
//!
//! The core needs no BIOS and no per-game table — the ROM loader
//! derives the board layout from the romset's contents — so a set
//! that does not assemble as a CPS-1 board is simply "not ours":
//! with no pinned FBN default the launch falls back to RetroArch.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use aruancpsx::cps1::{self, Cps1};
use aruancpsx::cps2::{Cps2, Inputs};
use aruancpsx::cps2rom::{self, Cps2Roms};
use aruancpsx::cps3::Cps3;
use aruancpsx::cps3rom::{self, Cps3Roms};
use aruancpsx::machine::{self, Machine};
use aruancpsx::{kabuki, lowcipher};
use aruancpsx::rom::{self, Cps1Roms};
use aruanpsx::buttons as b;

use crate::emulation::emu_meta::{self, ROTATION_AUTO, ROTATION_H, ROTATION_V};
use crate::emulation::psx::{self, AudioQueue, StateReq};
use crate::emulation::{wgc, xenia};

/// Load and validate a romset without starting anything — the
/// launch worker's first step. QSound boards also need their sound
/// CPU's Kabuki key: taken from the cache here; a first launch has
/// none and the session worker recovers it (`prepare_kabuki`) while
/// the viewport shows its progress.
pub fn load(game: &Path) -> Result<Roms, String> {
    // A CPS-3 set: the board BIOS plus the cartridge's flash SIMMs.
    if machine::is_cps3(game) {
        return cps3rom::load_cps3(game).map(|r| Roms::Cps3(Box::new(r))).map_err(|e| format!("AruanCPSX can't run this set: {e}"));
    }
    // A CPS-2 set carries its board's key file.
    if machine::is_cps2(game) {
        return cps2rom::load_cps2(game).map(Roms::Cps2).map_err(|e| format!("AruanCPSX can't run this set: {e}"));
    }
    let mut roms = rom::load_cps1(game).map_err(|e| format!("AruanCPSX can't run this set: {e}"))?;
    if roms.is_qsound() {
        roms.kabuki = core_file("kabuki", &roms.z80, "key")
            .and_then(|p| std::fs::read_to_string(p).ok())
            .and_then(|s| kabuki::Key::parse(&s));
    }
    Ok(Roms::Cps1(Box::new(roms)))
}

/// A loaded romset of either board.
pub enum Roms {
    Cps1(Box<Cps1Roms>),
    Cps2(Cps2Roms),
    Cps3(Box<Cps3Roms>),
}

/// Text of the first-launch preparation card (QSound key recovery).
pub const PREPARING_SOUND: &str = "Decrypting the QSound sound program — first launch only";
/// Text of the first-launch preparation card (program cipher, Pang! 3).
pub const PREPARING_PROGRAM: &str = "Decrypting the game program — first launch only";
/// Text of the start-up card while a CPS-3 BIOS runs its board checks.
pub const PREPARING_BOARD: &str = "Starting the CPS-3 board";

/// Encrypted program blocks (Pang! 3): decrypt with the cached keys,
/// or — first launch — recover them here in the worker (seconds, with
/// progress for the viewport card, cancellable) and cache them under
/// `<data>/…/AruanCPSX/cipher/<crc32 of the loaded program>.key`.
fn prepare_cipher(roms: &mut Cps1Roms, w: &Worker) -> bool {
    if !roms.cipher_pending() {
        return true;
    }
    let path = core_file("cipher", &roms.program, "key");
    let cached: Option<Vec<[u8; 256]>> = path
        .as_ref()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|s| s.lines().filter(|l| !l.trim().is_empty()).map(lowcipher::parse_key).collect());
    if let Some(keys) = cached {
        if roms.set_cipher_keys(&keys) {
            return true;
        }
    }
    w.set_preparing(Some(0.0), PREPARING_PROGRAM);
    let ok = roms.recover_cipher(&|p| {
        w.set_preparing(Some(p), PREPARING_PROGRAM);
        !w.stop.load(Ordering::Relaxed)
    });
    w.set_preparing(None, PREPARING_PROGRAM);
    if !ok {
        if !w.stop.load(Ordering::Relaxed) {
            w.status.lock().unwrap_or_else(|e| e.into_inner()).status =
                xenia::Status::Failed("AruanCPSX: the game program's key was not found".into());
        }
        return false;
    }
    if let Some(p) = path {
        if let Some(dir) = p.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let text: Vec<String> = roms.cipher_keys().iter().map(lowcipher::encode_key).collect();
        let _ = std::fs::write(p, text.join("
"));
    }
    true
}

/// First launch of a QSound set: recover its Kabuki key (seconds),
/// publishing progress for the viewport card, and cache it. `false`
/// if stopped or no key was found.
fn prepare_kabuki(roms: &mut Cps1Roms, w: &Worker) -> bool {
    if !roms.is_qsound() || roms.kabuki.is_some() {
        return true;
    }
    let set = |p: Option<f32>| w.set_preparing(p, PREPARING_SOUND);
    set(Some(0.0));
    let key = kabuki::recover_with_progress(&roms.z80, &|p| {
        set(Some(p));
        !w.stop.load(Ordering::Relaxed)
    });
    set(None);
    let Some(key) = key else {
        if !w.stop.load(Ordering::Relaxed) {
            w.status.lock().unwrap_or_else(|e| e.into_inner()).status =
                xenia::Status::Failed("AruanCPSX: the QSound sound program's key was not found".into());
        }
        return false;
    };
    if let Some(p) = core_file("kabuki", &roms.z80, "key") {
        if let Some(dir) = p.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let _ = std::fs::write(p, key.encode());
    }
    roms.kabuki = Some(key);
    true
}

/// F9 debug dump (the CPS counterpart of AruanPSX's frame dumps) into
/// `%TEMP%/aes_cps_dumps/<game>_<unix time>/`:
/// - `core.state` — the raw machine state; AruanCPSX's `loadstate`
///   example replays it headlessly (exact frame, any layer mix),
/// - `frame.png` and `sprites.png` / `scroll1.png` … `scroll3.png` —
///   the picture and each layer alone,
/// - `report.txt` — game path, CPU PCs, CPS-A/CPS-B registers, the
///   learned board map, layer order/enables, priority masks, tile-bank
///   routing, and the sprite list.
fn write_dump(emu: &Machine, game: &Path) -> std::io::Result<PathBuf> {
    let stem = game.file_stem().map_or("game".into(), |s| s.to_string_lossy().into_owned());
    let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let dir = std::env::temp_dir().join("aes_cps_dumps").join(format!("{stem}_{secs}"));
    std::fs::create_dir_all(&dir)?;
    std::fs::write(dir.join("core.state"), emu.save_state())?;
    let (w, h) = (cps1::video::WIDTH, cps1::video::HEIGHT);
    let png = |name: &str, px: &[u32]| -> std::io::Result<()> {
        let bytes = psx::encode_png(px, w, h).ok_or_else(|| std::io::Error::other("png encode"))?;
        std::fs::write(dir.join(name), bytes)
    };
    png("frame.png", emu.framebuffer())?;
    for (name, show) in [("sprites.png", 1u8), ("scroll1.png", 2), ("scroll2.png", 4), ("scroll3.png", 8)] {
        png(name, &emu.render_layers(show))?;
    }
    let report = format!("game: {}
{}", game.display(), emu.debug_report());
    std::fs::write(dir.join("report.txt"), report)?;
    Ok(dir)
}

/// `<data>/Emulators/FBN/AruanCPSX/<kind>/<crc32 of data>.<ext>` —
/// per-ROM files (Kabuki key cache, EEPROM contents).
fn core_file(kind: &str, data: &[u8], ext: &str) -> Option<PathBuf> {
    let dir = crate::settings::data_root()?.join("Emulators").join("FBN").join("AruanCPSX").join(kind);
    Some(dir.join(format!("{:08x}.{ext}", crc32fast::hash(data))))
}

/// PSX-pad bits (keyboard + gamepad, `aruanpsx::buttons`) → the
/// arcade panel: Cross/Circle/Square are buttons 1-3 (all a CPS-1
/// board has), Triangle/L1/R1 buttons 4-6 (CPS-2 six-button games),
/// Start is 1P start, Select drops a coin.
pub fn panel_inputs(bits: u16) -> Inputs {
    let mut p1 = 0u16;
    for (m, v) in [
        (b::RIGHT, 0x01),
        (b::LEFT, 0x02),
        (b::DOWN, 0x04),
        (b::UP, 0x08),
        (b::CROSS, 0x10),
        (b::CIRCLE, 0x20),
        (b::SQUARE, 0x40),
        (b::TRIANGLE, 0x80),
        (b::L1, 0x100),
        (b::R1, 0x200),
    ] {
        if bits & m != 0 {
            p1 |= v;
        }
    }
    let mut system = 0u8;
    if bits & b::SELECT != 0 {
        system |= 0x01;
    }
    if bits & b::START != 0 {
        system |= 0x10;
    }
    Inputs { p1, p2: 0, system }
}

struct Shared {
    status: xenia::Status,
    /// First-launch preparation progress (0..=1) while the worker
    /// recovers a QSound set's key; `None` otherwise.
    preparing: Option<f32>,
    /// What the preparation is doing (card subtitle).
    prepare_label: &'static str,
}

/// A running embedded CPS-1 board.
pub struct Session {
    pub game: PathBuf,
    status: Arc<Mutex<Shared>>,
    frames: Arc<Mutex<wgc::FrameSlot>>,
    gpu: Arc<wgc::GpuState>,
    render: Arc<wgc::RenderShared>,
    stop: Arc<AtomicBool>,
    paused: Arc<AtomicBool>,
    pad: Arc<AtomicU32>,
    turbo: Arc<AtomicBool>,
    /// Pending save/load request for the worker (between frames).
    state_req: Arc<Mutex<Option<StateReq>>>,
    /// Result message of the last state operation, for the UI note.
    state_msg: Arc<Mutex<Option<String>>>,
    /// F9: write a debug dump between frames (see `write_dump`).
    dump_req: Arc<AtomicBool>,
    /// Slot used by the quick save/load keys (1..=9).
    quick_slot: AtomicU8,
    /// Per-game screen rotation choice (`emu_meta::ROTATION_*`) and
    /// the core's detected orientation.
    rotation: Arc<AtomicU8>,
    detected: Arc<AtomicU8>,
    pub gamepad: psx::Gamepad,
    worker: Option<JoinHandle<()>>,
}

impl Session {
    /// Load the set and start the emulation worker.
    pub fn start(game: &Path) -> Result<Self, String> {
        let roms = load(game)?;
        let status = Arc::new(Mutex::new(Shared {
            status: xenia::Status::Resolving,
            preparing: None,
            prepare_label: PREPARING_SOUND,
        }));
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
        let (choice, detected) = emu_meta::rotation(game);
        let rotation = Arc::new(AtomicU8::new(choice));
        let detected = Arc::new(AtomicU8::new(detected));
        let worker = {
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
                state_req: state_req.clone(),
                state_msg: state_msg.clone(),
                dump_req: dump_req.clone(),
                rotation: rotation.clone(),
                detected: detected.clone(),
            };
            std::thread::Builder::new()
                .name("aes-cps".into())
                .spawn(move || run(roms, w))
                .map_err(|e| format!("CPS worker spawn failed: {e}"))?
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
            quick_slot: AtomicU8::new(1),
            rotation,
            detected,
            gamepad: psx::Gamepad::new(),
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

    /// First-launch preparation progress (see `prepare_kabuki`).
    pub fn preparing(&self) -> Option<f32> {
        self.status.lock().unwrap_or_else(|p| p.into_inner()).preparing
    }

    /// What the preparation is doing (card subtitle).
    pub fn preparing_label(&self) -> &'static str {
        self.status.lock().unwrap_or_else(|p| p.into_inner()).prepare_label
    }

    #[cfg(test)]
    pub(crate) fn set_preparing(&self, p: Option<f32>) {
        self.status.lock().unwrap_or_else(|e| e.into_inner()).preparing = p;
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
    }

    pub fn set_paused(&self, on: bool) -> bool {
        self.paused.store(on, Ordering::Relaxed);
        true
    }

    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::Relaxed)
    }

    /// PSX-pad bitmask (active-high) — remapped by `panel_inputs`.
    pub fn set_pad_bits(&self, bits: u16) {
        self.pad.store(bits as u32, Ordering::Relaxed);
    }

    pub fn set_turbo(&self, on: bool) {
        self.turbo.store(on, Ordering::Relaxed);
    }

    pub fn request_state(&self, req: StateReq) {
        *self.state_req.lock().unwrap_or_else(|p| p.into_inner()) = Some(req);
    }

    /// F9: ask the worker for a debug dump of the current frame (its
    /// path comes back through `take_state_msg`).
    pub fn request_dump(&self) {
        self.dump_req.store(true, Ordering::Relaxed);
    }

    pub fn take_state_msg(&self) -> Option<String> {
        self.state_msg
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()
    }

    /// Age of a slot's file, `None` when empty.
    pub fn state_age(&self, slot: u8) -> Option<Duration> {
        std::fs::metadata(psx::state_path(&self.game, slot))
            .and_then(|m| m.modified())
            .ok()
            .map(|t| t.elapsed().unwrap_or_default())
    }

    pub fn quick_slot(&self) -> u8 {
        self.quick_slot
            .load(Ordering::Relaxed)
            .clamp(1, psx::STATE_SLOTS)
    }

    pub fn set_quick_slot(&self, n: u8) {
        self.quick_slot
            .store(n.clamp(1, psx::STATE_SLOTS), Ordering::Relaxed);
    }

    /// The per-game rotation choice (`emu_meta::ROTATION_*`).
    pub fn rotation(&self) -> u8 {
        self.rotation.load(Ordering::Relaxed)
    }

    /// What Auto resolves to: the core's verdict, `ROTATION_AUTO` while
    /// it is still undecided.
    pub fn detected_rotation(&self) -> u8 {
        self.detected.load(Ordering::Relaxed)
    }

    /// Change the rotation choice — live, and persisted per game.
    pub fn set_rotation(&self, choice: u8) {
        self.rotation.store(choice, Ordering::Relaxed);
        emu_meta::save_rotation(&self.game, choice);
    }

    pub fn finished(&mut self) -> bool {
        matches!(
            self.status(),
            xenia::Status::Exited | xenia::Status::Failed(_)
        ) || self.worker.as_ref().is_some_and(|w| w.is_finished())
    }

    /// A session shell with no worker, for view-state tests.
    #[cfg(test)]
    pub(crate) fn dummy(game: PathBuf) -> Self {
        Self {
            game,
            status: Arc::new(Mutex::new(Shared {
                status: xenia::Status::Capturing,
                preparing: None,
            prepare_label: PREPARING_SOUND,
            })),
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
            quick_slot: AtomicU8::new(1),
            rotation: Arc::new(AtomicU8::new(ROTATION_AUTO)),
            detected: Arc::new(AtomicU8::new(ROTATION_AUTO)),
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
    rotation: Arc<AtomicU8>,
    detected: Arc<AtomicU8>,
}

/// Scratch for the rotated picture.
#[derive(Default)]
struct Rotated {
    px: Vec<u32>,
    width: usize,
}

/// Whether to present the picture turned for a vertical monitor: the
/// user's per-game choice wins; on Auto, the core's detected verdict
/// (horizontal until it has one).
pub fn effective_vertical(choice: u8, detected: u8) -> bool {
    match choice {
        ROTATION_V => true,
        ROTATION_H => false,
        _ => detected == ROTATION_V,
    }
}

/// Turn a `w`×`h` picture 90° counter-clockwise into an `h`×`w` one —
/// how a CPS-1 vertical cabinet's monitor is mounted.
pub fn rotate_ccw(src: &[u32], w: usize, h: usize, dst: &mut Vec<u32>) {
    dst.clear();
    dst.resize(w * h, 0);
    for y in 0..h {
        for x in 0..w {
            dst[(w - 1 - x) * h + y] = src[y * w + x];
        }
    }
}

impl Worker {
    fn set_preparing(&self, p: Option<f32>, label: &'static str) {
        let mut st = self.status.lock().unwrap_or_else(|e| e.into_inner());
        st.preparing = p;
        st.prepare_label = label;
    }

    fn vertical(&self) -> bool {
        effective_vertical(
            self.rotation.load(Ordering::Relaxed),
            self.detected.load(Ordering::Relaxed),
        )
    }

    /// Present the current frame — rotated (3:4) for vertical games.
    fn publish(&self, emu: &Machine, scratch: &mut Vec<u8>, rot: &mut Rotated) {
        let (w, h) = (cps1::video::WIDTH, cps1::video::HEIGHT);
        if self.vertical() {
            rotate_ccw(emu.framebuffer(), w, h, &mut rot.px);
            rot.width = h;
            psx::publish_frame(
                &self.frames,
                &self.render,
                &rot.px,
                h,
                w,
                scratch,
                3.0 / 4.0,
            );
        } else {
            rot.width = w;
            psx::publish_frame(
                &self.frames,
                &self.render,
                emu.framebuffer(),
                w,
                h,
                scratch,
                4.0 / 3.0,
            );
        }
    }
}

/// Run a save/load request against the machine. States use the PSX
/// container (`AESSTATE` + PNG screenshot + core blob) and live next
/// to the romset as `<set>.zip.state<N>`.
fn handle_state(emu: &mut Machine, game: &Path, req: StateReq) -> String {
    match req {
        StateReq::Save(n) => {
            let png = psx::encode_png(emu.framebuffer(), cps1::video::WIDTH, cps1::video::HEIGHT)
                .unwrap_or_default();
            let bytes = psx::pack_state(&png, &emu.save_state());
            match psx::write_atomic(&psx::state_path(game, n), &bytes) {
                Ok(()) => format!("State saved to slot {n}"),
                Err(e) => format!("Save state failed: {e}"),
            }
        }
        StateReq::Load(n) => match std::fs::read(psx::state_path(game, n)) {
            Err(_) => format!("Slot {n} is empty"),
            Ok(bytes) => {
                // A failed load can leave the machine half-written —
                // keep the running state to roll back to.
                let backup = emu.save_state();
                match emu.load_state(psx::unpack_state(&bytes).1) {
                    Ok(()) => format!("State loaded from slot {n}"),
                    Err(e) => {
                        let _ = emu.load_state(&backup);
                        format!("Load state failed: {e}")
                    }
                }
            }
        },
    }
}

/// Run a board's start-up (`Machine::booting`) unthrottled, publishing
/// its progress for the viewport card. `false` if stopped meanwhile.
fn fast_forward_boot(emu: &mut Machine, w: &Worker) -> bool {
    let mut shown = false;
    while let Some(p) = emu.booting() {
        if w.stop.load(Ordering::Relaxed) {
            w.set_preparing(None, PREPARING_BOARD);
            return false;
        }
        w.set_preparing(Some(p), PREPARING_BOARD);
        shown = true;
        emu.run_frame();
        emu.take_audio();
    }
    if shown {
        w.set_preparing(None, PREPARING_BOARD);
    }
    true
}

/// The emulation worker — one `run_frame` per paced tick (59.64 Hz),
/// audio ~100ms ahead of wallclock like the PSX worker.
fn run(roms: Roms, w: Worker) {
    // Boards with an EEPROM (QSound sets, Pang! 3, every CPS-2 set)
    // keep their settings and high scores in it.
    let (nvram_path, mut emu) = match roms {
        Roms::Cps1(mut roms) => {
            if !prepare_cipher(&mut roms, &w) || !prepare_kabuki(&mut roms, &w) {
                // Stopped mid-preparation: plain exit (a missing key
                // already set Failed).
                let mut st = w.status.lock().unwrap_or_else(|p| p.into_inner());
                if !matches!(st.status, xenia::Status::Failed(_)) {
                    st.status = xenia::Status::Exited;
                }
                return;
            }
            (core_file("nvram", &roms.program, "bin"), Machine::Cps1(Box::new(Cps1::new(*roms))))
        }
        Roms::Cps2(roms) => (core_file("nvram", &roms.program, "bin"), Machine::Cps2(Box::new(Cps2::new(roms)))),
        Roms::Cps3(roms) => (core_file("nvram", &roms.program, "bin"), Machine::Cps3(Box::new(Cps3::new(*roms)))),
    };
    let nvram_file = nvram_path.filter(|_| emu.nvram().is_some());
    if let Some(bytes) = nvram_file.as_ref().and_then(|p| std::fs::read(p).ok()) {
        emu.set_nvram(&bytes);
    }
    emu.enable_sound();
    // A CPS-3 BIOS checks the board for ~14 s before the game starts:
    // run it flat out behind the progress card instead of in real time.
    if !fast_forward_boot(&mut emu, &w) {
        w.status.lock().unwrap_or_else(|p| p.into_inner()).status = xenia::Status::Exited;
        return;
    }
    let audio: AudioQueue = Arc::new(Mutex::new(VecDeque::with_capacity(16384)));
    let _stream = psx::start_audio(audio.clone(), cps1::AUDIO_HZ as f64);
    w.status.lock().unwrap_or_else(|p| p.into_inner()).status = xenia::Status::Capturing;
    let rate = emu.refresh_rate();
    // ~150ms of stereo pairs at the core's output rate.
    let max_q = cps1::AUDIO_HZ as usize * 15 / 100;
    let mut scratch = Vec::new();
    let mut rot = Rotated::default();
    let t0 = Instant::now();
    let mut emulated = 0u64;
    while !w.stop.load(Ordering::Relaxed) {
        let req = w.state_req.lock().unwrap_or_else(|p| p.into_inner()).take();
        if let Some(req) = req {
            let msg = handle_state(&mut emu, &w.game, req);
            if matches!(req, StateReq::Load(_)) {
                audio.lock().unwrap_or_else(|p| p.into_inner()).clear();
                emulated = (t0.elapsed().as_secs_f64() * rate) as u64;
                // Show the restored picture even while paused.
                w.publish(&emu, &mut scratch, &mut rot);
            }
            *w.state_msg.lock().unwrap_or_else(|p| p.into_inner()) = Some(msg);
        }
        if w.dump_req.swap(false, Ordering::Relaxed) {
            let msg = match write_dump(&emu, &w.game) {
                Ok(dir) => format!("Debug dump saved to {}", dir.display()),
                Err(e) => format!("Debug dump failed: {e}"),
            };
            *w.state_msg.lock().unwrap_or_else(|p| p.into_inner()) = Some(msg);
        }
        if w.paused.load(Ordering::Relaxed) {
            // A rotation change while paused still re-presents.
            if w.vertical() != (rot.width == cps1::video::HEIGHT) && emu.frame_count() > 0 {
                w.publish(&emu, &mut scratch, &mut rot);
            }
            emulated = (t0.elapsed().as_secs_f64() * rate) as u64;
            std::thread::sleep(Duration::from_millis(10));
            continue;
        }
        emu.set_inputs(panel_inputs(w.pad.load(Ordering::Relaxed) as u16));
        emu.run_frame();
        emulated += 1;
        let samples = emu.take_audio();
        if w.turbo.load(Ordering::Relaxed) {
            audio.lock().unwrap_or_else(|p| p.into_inner()).clear();
            emulated = (t0.elapsed().as_secs_f64() * rate) as u64;
        } else {
            {
                let mut q = audio.lock().unwrap_or_else(|p| p.into_inner());
                for s in samples.chunks_exact(2) {
                    q.push_back((s[0], s[1]));
                }
                while q.len() > max_q {
                    q.pop_front();
                }
            }
            let target = Duration::from_secs_f64(emulated.saturating_sub(6) as f64 / rate);
            let el = t0.elapsed();
            if target > el {
                std::thread::sleep(target - el);
            } else if el - target > Duration::from_millis(250) {
                emulated = (el.as_secs_f64() * rate) as u64;
            }
        }
        // Orientation verdict from the core — cached in the ROM's
        // .meta so the next launch starts the right way round.
        if w.detected.load(Ordering::Relaxed) == ROTATION_AUTO {
            if let Some(v) = emu.vertical() {
                let d = if v { ROTATION_V } else { ROTATION_H };
                w.detected.store(d, Ordering::Relaxed);
                emu_meta::save_detected_rotation(&w.game, d);
            }
        }
        w.publish(&emu, &mut scratch, &mut rot);
        w.gpu.arrived.fetch_add(1, Ordering::Relaxed);
    }
    if let (Some(p), Some(bytes)) = (&nvram_file, emu.nvram()) {
        if let Some(dir) = p.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let _ = psx::write_atomic(p, &bytes);
    }
    w.status.lock().unwrap_or_else(|p| p.into_inner()).status = xenia::Status::Exited;
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A vertical cabinet's monitor is turned 90° counter-clockwise:
    /// the frame's top-right corner lands top-left.
    /// Frames are published (and dumped) at the CPS-1 picture size for
    /// every board: CPS-3's screen must match it.
    #[test]
    fn cps3_picture_matches_the_published_size() {
        assert_eq!((aruancpsx::cps3::WIDTH, aruancpsx::cps3::HEIGHT), (cps1::video::WIDTH, cps1::video::HEIGHT));
    }

    #[test]
    fn rotate_ccw_turns_the_picture() {
        // 3×2: a b c / d e f  →  2×3: c f / b e / a d
        let src = [1, 2, 3, 4, 5, 6];
        let mut dst = Vec::new();
        rotate_ccw(&src, 3, 2, &mut dst);
        assert_eq!(dst, vec![3, 6, 2, 5, 1, 4]);
    }

    #[test]
    fn rotation_choice_overrides_detection() {
        assert!(!effective_vertical(ROTATION_AUTO, ROTATION_AUTO));
        assert!(effective_vertical(ROTATION_AUTO, ROTATION_V));
        assert!(!effective_vertical(ROTATION_AUTO, ROTATION_H));
        assert!(!effective_vertical(ROTATION_H, ROTATION_V));
        assert!(effective_vertical(ROTATION_V, ROTATION_H));
    }

    #[test]
    fn panel_maps_pad_to_cps_inputs() {
        let i = panel_inputs(b::UP | b::CROSS | b::SQUARE | b::START | b::SELECT);
        assert_eq!(i.p1, 0x08 | 0x10 | 0x40);
        assert_eq!(i.system, 0x11);
        assert_eq!(panel_inputs(0).p1, 0);
        assert_eq!(panel_inputs(b::RIGHT | b::CIRCLE).p1, 0x21);
        // CPS-2 six-button games: Triangle / L1 / R1 are buttons 4-6.
        assert_eq!(panel_inputs(b::TRIANGLE | b::L1 | b::R1).p1, 0x380);
    }

    /// Non-CPS files are refused by the loader — that refusal is what
    /// routes an unpinned FBN launch to RetroArch.
    #[test]
    fn load_refuses_non_cps_files() {
        let dir = std::env::temp_dir().join("aes_cps_load_test");
        let _ = std::fs::create_dir_all(&dir);
        let p = dir.join("notaset.zip");
        std::fs::write(&p, b"not a zip").unwrap();
        assert!(load(&p).is_err());
        let _ = std::fs::remove_file(&p);
    }
}
