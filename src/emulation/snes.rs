//! Embedded AruanNEX SNES core — Super Nintendo games run in-process,
//! the SNES section's built-in handler. Same session surface as the
//! embedded NES core: frames land in a CPU-side `wgc::FrameSlot`, audio
//! in the shared cpal queue, input arrives as the PSX pad bitmask
//! (keyboard + gilrs merge) and is remapped to the SNES pad here.
//!
//! The core reads the cartridge layout from its header; a cart it can't
//! run (a coprocessor it doesn't have yet) is "not ours": with no
//! pinned SNES default the launch falls back to RetroArch.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use aruannex::snes::{self, button, Inputs, Snes};
use aruanpsx::buttons as b;

use crate::emulation::psx::{self, AudioQueue, StateReq};
use crate::emulation::{wgc, xenia};


/// Load and validate a game without starting anything — the launch
/// worker's first step (an unsupported board fails here).
pub fn load(game: &Path) -> Result<Snes, String> {
    Snes::load_with_firmware(game, &firmware()).map_err(|e| format!("AruanNEX can't run this game: {e}"))
}

/// `<data>/Emulators/SNES/AruanNEX/firmware/` — where coprocessor
/// firmware dumps go (e.g. `dsp1b.rom`, `cx4.rom`, `st010.rom`).
pub fn firmware_dir() -> Option<PathBuf> {
    Some(crate::settings::data_root()?.join("Emulators").join("SNES").join("AruanNEX").join("firmware"))
}

/// Every file in the firmware folder, keyed by lower-case file name.
fn firmware() -> aruannex::snes::coproc::Firmware {
    let mut fw = aruannex::snes::coproc::Firmware::new();
    let Some(dir) = firmware_dir() else {
        return fw;
    };
    let _ = std::fs::create_dir_all(&dir);
    for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
        let p = entry.path();
        if let (Some(name), Ok(bytes)) = (p.file_name().map(|n| n.to_string_lossy().to_lowercase()), std::fs::read(&p)) {
            fw.insert(name, bytes);
        }
    }
    fw
}

/// PSX-pad bits (keyboard + gamepad, `aruanpsx::buttons`) → the SNES
/// pad, by position: Cross / Circle / Square / Triangle are B / A / Y /
/// X (Z / X / A / S on the keyboard), L1 / R1 are L / R (Q / W).
pub fn pad_inputs(bits: u16) -> Inputs {
    let mut p1 = 0u16;
    for (m, v) in [
        (b::RIGHT, button::RIGHT),
        (b::LEFT, button::LEFT),
        (b::DOWN, button::DOWN),
        (b::UP, button::UP),
        (b::CROSS, button::B),
        (b::CIRCLE, button::A),
        (b::SQUARE, button::Y),
        (b::TRIANGLE, button::X),
        (b::L1, button::L),
        (b::R1, button::R),
        (b::START, button::START),
        (b::SELECT, button::SELECT),
    ] {
        if bits & m != 0 {
            p1 |= v;
        }
    }
    Inputs { p1, p2: 0 }
}

/// `<data>/Emulators/SNES/AruanNEX/saves/<stem>-<crc32 of the image>.srm`
/// — battery RAM; the checksum keeps two dumps of one game apart.
fn save_path(game: &Path) -> Option<PathBuf> {
    let data = std::fs::read(game).ok()?;
    let stem = game.file_stem().map_or("game".into(), |s| s.to_string_lossy().into_owned());
    let dir = crate::settings::data_root()?.join("Emulators").join("SNES").join("AruanNEX").join("saves");
    Some(dir.join(format!("{stem}-{:08x}.srm", crc32fast::hash(&data))))
}

/// F9 debug dump into `%TEMP%/aes_snes_dumps/<game>_<unix time>/`:
/// - `core.state` — the raw machine state (AruanNEX's `Snes::load_state`
///   replays it; AES `.stateN` files carry the same blob),
/// - `frame.png` — the picture at its native size,
/// - the PPU's debug views (each layer alone, VRAM tiles, palette),
/// - `report.txt` — CPU, timing, DMA, PPU and APU registers.
fn write_dump(emu: &mut Snes, game: &Path) -> std::io::Result<PathBuf> {
    let stem = game.file_stem().map_or("game".into(), |s| s.to_string_lossy().into_owned());
    let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let dir = std::env::temp_dir().join("aes_snes_dumps").join(format!("{stem}_{secs}"));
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
}

/// A running embedded SNES.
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
    /// Console reset button.
    reset_req: Arc<AtomicBool>,
    /// Slot used by the quick save/load keys (1..=9).
    quick_slot: AtomicU8,
    pub gamepad: psx::Gamepad,
    worker: Option<JoinHandle<()>>,
}

impl Session {
    /// Load the game and start the emulation worker.
    pub fn start(game: &Path) -> Result<Self, String> {
        let emu = load(game)?;
        let status = Arc::new(Mutex::new(Shared { status: xenia::Status::Resolving }));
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
                reset_req: reset_req.clone(),
            };
            std::thread::Builder::new()
                .name("aes-snes".into())
                .spawn(move || run(emu, w))
                .map_err(|e| format!("SNES worker spawn failed: {e}"))?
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
            quick_slot: AtomicU8::new(1),
            gamepad: psx::Gamepad::new(),
            worker: Some(worker),
        })
    }

    pub fn status(&self) -> xenia::Status {
        self.status.lock().unwrap_or_else(|p| p.into_inner()).status.clone()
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

    /// PSX-pad bitmask (active-high) — remapped by `pad_inputs`.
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
            status: Arc::new(Mutex::new(Shared { status: xenia::Status::Capturing })),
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
            quick_slot: AtomicU8::new(1),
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
}

impl Worker {
    /// Present the current frame at 4:3 whatever its native size
    /// (256/512 wide, 224/239 lines, doubled when interlaced).
    fn publish(&self, emu: &Snes, scratch: &mut Vec<u8>) {
        let (px, w, h) = emu.framebuffer();
        psx::publish_frame(&self.frames, &self.render, px, w, h, scratch, 4.0 / 3.0);
    }
}

/// Run a save/load request against the machine. States use the PSX
/// container (`AESSTATE` + PNG screenshot + core blob) and live next
/// to the game as `<game>.state<N>`.
fn handle_state(emu: &mut Snes, game: &Path, req: StateReq) -> String {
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
        // `Snes::load_state` rolls itself back when the blob is bad.
        StateReq::Load(n) => match std::fs::read(psx::state_path(game, n)) {
            Err(_) => format!("Slot {n} is empty"),
            Ok(bytes) => match emu.load_state(psx::unpack_state(&bytes).1) {
                Ok(()) => format!("State loaded from slot {n}"),
                Err(e) => format!("Load state failed: {e}"),
            },
        },
    }
}

/// Write battery RAM when it differs from what is on disk.
fn flush_battery(emu: &Snes, path: Option<&PathBuf>, last: &mut Option<Vec<u8>>) {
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

/// The emulation worker — one `run_frame` per paced tick (60.1 Hz NTSC,
/// 50 Hz PAL), audio ~100ms ahead of wallclock like the other cores.
fn run(mut emu: Snes, w: Worker) {
    let save_file = emu.nvram().and_then(|_| save_path(&w.game));
    let mut saved: Option<Vec<u8>> = None;
    if let Some(bytes) = save_file.as_ref().and_then(|p| std::fs::read(p).ok()) {
        emu.set_nvram(&bytes);
        saved = Some(bytes);
    }
    let audio: AudioQueue = Arc::new(Mutex::new(VecDeque::with_capacity(16384)));
    let _stream = psx::start_audio(audio.clone(), snes::AUDIO_HZ as f64);
    w.status.lock().unwrap_or_else(|p| p.into_inner()).status = xenia::Status::Capturing;
    let rate = emu.refresh_rate();
    // ~150ms of stereo pairs at the core's output rate.
    let max_q = snes::AUDIO_HZ as usize * 15 / 100;
    let mut scratch = Vec::new();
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
        if w.paused.load(Ordering::Relaxed) {
            emulated = (t0.elapsed().as_secs_f64() * rate) as u64;
            std::thread::sleep(Duration::from_millis(10));
            continue;
        }
        emu.set_inputs(pad_inputs(w.pad.load(Ordering::Relaxed) as u16));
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
        // Battery RAM goes to disk every ~5 s when it changed, so a
        // crash or a killed process can't lose a save.
        if emu.frame_count() % 300 == 0 {
            flush_battery(&emu, save_file.as_ref(), &mut saved);
        }
        w.publish(&emu, &mut scratch);
        w.gpu.arrived.fetch_add(1, Ordering::Relaxed);
    }
    flush_battery(&emu, save_file.as_ref(), &mut saved);
    w.status.lock().unwrap_or_else(|p| p.into_inner()).status = xenia::Status::Exited;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pad_maps_to_snes_buttons_by_position() {
        let i = pad_inputs(b::UP | b::CROSS | b::START);
        assert_eq!(i.p1, button::UP | button::B | button::START);
        let i = pad_inputs(b::CIRCLE | b::SQUARE | b::TRIANGLE | b::L1 | b::R1 | b::SELECT);
        assert_eq!(i.p1, button::A | button::Y | button::X | button::L | button::R | button::SELECT);
    }

    /// Non-SNES files are refused by the loader — that refusal is what
    /// routes an unpinned SNES launch to RetroArch.
    #[test]
    fn load_refuses_non_snes_files() {
        let dir = std::env::temp_dir().join("aes_snes_load_test");
        let _ = std::fs::create_dir_all(&dir);
        let p = dir.join("notagame.sfc");
        std::fs::write(&p, b"not an image").unwrap();
        assert!(load(&p).is_err());
        let _ = std::fs::remove_file(&p);
    }

    /// End to end on a real game (skipped when the local dump is
    /// absent): the worker publishes frames at 4:3 and a slot save holds
    /// a real picture.
    #[test]
    fn session_runs_a_real_game_and_its_states() {
        let game = PathBuf::from("F:/Games/Consoles/Nintendo/SNES/Super Mario World (U) [!].zip");
        if !game.exists() {
            eprintln!("skipped: {} not found", game.display());
            return;
        }
        let dir = std::env::temp_dir().join(format!("aes_snes_run_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let copy = dir.join("smw.zip");
        std::fs::copy(&game, &copy).unwrap();
        let s = Session::start(&copy).unwrap();
        let t = Instant::now();
        while s.frames().lock().unwrap().seq < 120 && t.elapsed() < Duration::from_secs(20) {
            std::thread::sleep(Duration::from_millis(10));
        }
        {
            let f = s.frames().lock().unwrap();
            assert!(f.seq >= 120, "frames are published");
            assert!(f.w >= 256 && f.h >= 224, "{}x{}", f.w, f.h);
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
            assert!(t.elapsed() < Duration::from_secs(5));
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
