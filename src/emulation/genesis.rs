//! Embedded AruanGEN Mega Drive / Genesis core — Genesis games run
//! in-process, the GENESIS section's built-in handler. Same session
//! surface as the embedded AruanNEX cores: frames land in a CPU-side
//! `wgc::FrameSlot`, audio in the shared cpal queue, input arrives as the
//! PSX pad bitmask (keyboard + gilrs merge) and is remapped to the Mega
//! Drive pad here.
//!
//! A file the core can't run (no Mega Drive image, a 32X or SG-1000
//! game, a .7z archive) is "not ours": with no pinned GENESIS default
//! the launch falls back to RetroArch.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use aruangen::md::{self, Inputs, MegaDrive, Region, button};
use aruanpsx::buttons as b;

use crate::emulation::psx::{self, AudioQueue, StateReq};
use crate::emulation::{emu_meta, wgc, xenia};

/// Console region choices (the capture menu, `.meta` `md_region`).
pub const REGION_AUTO: u8 = 0;
pub const REGION_USA: u8 = 1;
pub const REGION_JAPAN: u8 = 2;
pub const REGION_EUROPE: u8 = 3;

/// Extensions the core never runs: 32X and SG-1000 games need other
/// hardware, and .7z archives are not read. RetroArch takes them.
const NOT_OURS: &[&str] = &["32x", "sg", "7z"];

/// Load and validate a game without starting anything — the launch
/// worker's first step (a file that is no Mega Drive image fails here).
pub fn load(game: &Path) -> Result<MegaDrive, String> {
    let ext = game
        .extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    if NOT_OURS.contains(&ext.as_str()) {
        return Err(format!("AruanGEN can't run .{ext} files"));
    }
    let emu = MegaDrive::load(game).map_err(|e| format!("AruanGEN can't run this game: {e}"))?;
    if emu
        .bus
        .cart
        .header
        .system
        .to_ascii_uppercase()
        .contains("32X")
    {
        return Err("AruanGEN can't run 32X games".into());
    }
    Ok(emu)
}

/// The console region a choice stands for; Auto keeps the header's.
pub fn region_for(choice: u8, auto: Region) -> Region {
    match choice {
        REGION_USA => Region::Usa,
        REGION_JAPAN => Region::Japan,
        REGION_EUROPE => Region::Europe,
        _ => auto,
    }
}

pub fn region_name(r: Region) -> &'static str {
    match r {
        Region::Usa => "NTSC-U",
        Region::Japan => "NTSC-J",
        Region::Europe => "PAL",
    }
}

/// PSX-pad bits (keyboard + gamepad, `aruanpsx::buttons`) → the Mega
/// Drive pad, by position: Square / Cross / Circle are A / B / C (A / Z /
/// X on the keyboard), L1 / Triangle / R1 are X / Y / Z (Q / S / W),
/// Start is Start and Select is Mode (Enter / Backspace).
pub fn pad_inputs(bits: u16) -> Inputs {
    let mut keys = 0u16;
    for (m, v) in [
        (b::UP, button::UP),
        (b::DOWN, button::DOWN),
        (b::LEFT, button::LEFT),
        (b::RIGHT, button::RIGHT),
        (b::SQUARE, button::A),
        (b::CROSS, button::B),
        (b::CIRCLE, button::C),
        (b::L1, button::X),
        (b::TRIANGLE, button::Y),
        (b::R1, button::Z),
        (b::START, button::START),
        (b::SELECT, button::MODE),
    ] {
        if bits & m != 0 {
            keys |= v;
        }
    }
    Inputs { pads: [keys, 0] }
}

/// Where battery saves live: `<data>/Emulators/GENESIS/AruanGEN/saves`,
/// a temp folder under tests (they must never touch the user's saves).
fn save_root() -> Option<PathBuf> {
    if cfg!(test) {
        return Some(
            std::env::temp_dir().join(format!("aes-md-test-saves-{}", std::process::id())),
        );
    }
    Some(
        crate::settings::data_root()?
            .join("Emulators")
            .join("GENESIS")
            .join("AruanGEN")
            .join("saves"),
    )
}

/// `<saves>/<stem>-<crc32 of the image file>.srm` — the cartridge's
/// battery SRAM or serial EEPROM, raw.
fn save_path(game: &Path) -> Option<PathBuf> {
    let data = std::fs::read(game).ok()?;
    let stem = game
        .file_stem()
        .map_or("game".into(), |s| s.to_string_lossy().into_owned());
    Some(save_root()?.join(format!("{stem}-{:08x}.srm", crc32fast::hash(&data))))
}

/// Save files another emulator left next to the ROM (`<stem>.srm`, else
/// `<stem>.sav`) — imported once, when AES has no save of its own.
fn sibling_save(game: &Path) -> Option<PathBuf> {
    ["srm", "sav"]
        .iter()
        .map(|e| game.with_extension(e))
        .find(|p| p.is_file())
}

/// F9 debug dump into `%TEMP%/aes_md_dumps/<game>_<unix time>/`:
/// - `core.state` — the raw machine state (AruanGEN's
///   `MegaDrive::load_state` replays it; AES `.stateN` files carry the
///   same blob),
/// - `frame.png` — the picture at its native size,
/// - the VDP's debug views (planes A / B, window, sprites, tiles,
///   palette),
/// - `report.txt` — 68000, Z80, VDP, sound chip and pad registers.
fn write_dump(emu: &MegaDrive, game: &Path) -> std::io::Result<PathBuf> {
    let stem = game
        .file_stem()
        .map_or("game".into(), |s| s.to_string_lossy().into_owned());
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let dir = std::env::temp_dir()
        .join("aes_md_dumps")
        .join(format!("{stem}_{secs}"));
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

/// A running embedded Mega Drive.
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
    /// Port 1 holds a 6-button pad (else a 3-button one).
    six: Arc<AtomicBool>,
    /// The region choice (`REGION_*`); the worker power-cycles into it.
    region_choice: Arc<AtomicU8>,
    /// The region the console runs as (`Region as u8`).
    region_now: Arc<AtomicU8>,
    /// The header's region — what Auto means for this game.
    auto_region: Region,
    /// Audio samples produced that were not silent (tests).
    #[cfg(test)]
    audio_heard: Arc<AtomicU64>,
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
    /// Load the game and start the emulation worker. The pad type and
    /// the region come from the game's `.meta`.
    pub fn start(game: &Path) -> Result<Self, String> {
        let mut emu = load(game)?;
        let auto_region = emu.region();
        let choice = emu_meta::md_region(game);
        emu.set_region(region_for(choice, auto_region));
        let six = emu_meta::md_six_button(game);
        emu.set_six_button(0, six);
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
        let six = Arc::new(AtomicBool::new(six));
        let region_choice = Arc::new(AtomicU8::new(choice));
        let region_now = Arc::new(AtomicU8::new(emu.region() as u8));
        let audio_heard = Arc::new(AtomicU64::new(0));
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
                six: six.clone(),
                region_choice: region_choice.clone(),
                region_now: region_now.clone(),
                auto_region,
                audio_heard: audio_heard.clone(),
                state_req: state_req.clone(),
                state_msg: state_msg.clone(),
                dump_req: dump_req.clone(),
                reset_req: reset_req.clone(),
            };
            std::thread::Builder::new()
                .name("aes-md".into())
                .spawn(move || run(emu, w))
                .map_err(|e| format!("Mega Drive worker spawn failed: {e}"))?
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
            six,
            region_choice,
            region_now,
            auto_region,
            #[cfg(test)]
            audio_heard,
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
        self.status
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .status
            .clone()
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

    pub fn six_button(&self) -> bool {
        self.six.load(Ordering::Relaxed)
    }

    /// Plug a 6-button (true) or 3-button pad into port 1; persisted in
    /// the game's `.meta`, applied by the worker before the next frame.
    pub fn set_six_button(&self, on: bool) {
        self.six.store(on, Ordering::Relaxed);
        emu_meta::save_md_six_button(&self.game, on);
    }

    pub fn region_choice(&self) -> u8 {
        self.region_choice.load(Ordering::Relaxed)
    }

    /// The region the header asks for (what Auto runs).
    pub fn auto_region(&self) -> Region {
        self.auto_region
    }

    /// The region the console runs as right now.
    pub fn region(&self) -> Region {
        match self.region_now.load(Ordering::Relaxed) {
            r if r == Region::Japan as u8 => Region::Japan,
            r if r == Region::Europe as u8 => Region::Europe,
            _ => Region::Usa,
        }
    }

    /// Choose the console region (`REGION_*`); persisted in the game's
    /// `.meta`. A change power-cycles the console (battery data kept).
    pub fn set_region_choice(&self, choice: u8) {
        self.region_choice.store(choice, Ordering::Relaxed);
        emu_meta::save_md_region(&self.game, choice);
    }

    /// Non-silent audio samples produced so far.
    #[cfg(test)]
    pub fn audio_heard(&self) -> u64 {
        self.audio_heard.load(Ordering::Relaxed)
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
            })),
            frames: Arc::new(Mutex::new(wgc::FrameSlot::default())),
            gpu: Arc::new(wgc::GpuState::default()),
            render: Arc::new(wgc::RenderShared::default()),
            stop: Arc::new(AtomicBool::new(false)),
            paused: Arc::new(AtomicBool::new(false)),
            pad: Arc::new(AtomicU32::new(0)),
            turbo: Arc::new(AtomicBool::new(false)),
            six: Arc::new(AtomicBool::new(true)),
            region_choice: Arc::new(AtomicU8::new(REGION_AUTO)),
            region_now: Arc::new(AtomicU8::new(Region::Usa as u8)),
            auto_region: Region::Usa,
            #[cfg(test)]
            audio_heard: Arc::new(AtomicU64::new(0)),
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
    six: Arc<AtomicBool>,
    region_choice: Arc<AtomicU8>,
    region_now: Arc<AtomicU8>,
    auto_region: Region,
    audio_heard: Arc<AtomicU64>,
    state_req: Arc<Mutex<Option<StateReq>>>,
    state_msg: Arc<Mutex<Option<String>>>,
    dump_req: Arc<AtomicBool>,
    reset_req: Arc<AtomicBool>,
}

impl Worker {
    /// Present the picture (256 / 320 wide, 224 / 240 lines, doubled in
    /// interlace mode 2) at the TV's 4:3.
    fn publish(&self, emu: &MegaDrive, scratch: &mut Vec<u8>) {
        let (px, w, h) = emu.framebuffer();
        psx::publish_frame(&self.frames, &self.render, px, w, h, scratch, 4.0 / 3.0);
    }
}

/// Run a save/load request against the machine. States use the PSX
/// container (`AESSTATE` + PNG screenshot + core blob) and live next
/// to the game as `<game>.state<N>`. The core's state carries the
/// picture on screen, so a load shows it at once.
fn handle_state(emu: &mut MegaDrive, game: &Path, req: StateReq) -> String {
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
        // `MegaDrive::load_state` rolls itself back when the blob is bad.
        StateReq::Load(n) => match std::fs::read(psx::state_path(game, n)) {
            Err(_) => format!("Slot {n} is empty"),
            Ok(bytes) => match emu.load_state(psx::unpack_state(&bytes).1) {
                Ok(()) => format!("State loaded from slot {n}"),
                Err(e) => format!("Load state failed: {e}"),
            },
        },
    }
}

/// Write the battery memory when it differs from what is on disk.
fn flush_battery(emu: &MegaDrive, path: Option<&PathBuf>, last: &mut Option<Vec<u8>>) {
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

/// The emulation worker — one `run_frame` per paced tick at the
/// region's refresh rate (59.92 / 49.70 Hz), audio ~100ms ahead of
/// wallclock like the other cores.
fn run(mut emu: MegaDrive, w: Worker) {
    let save_file = save_path(&w.game);
    let mut saved: Option<Vec<u8>> = None;
    match save_file.as_ref().and_then(|p| std::fs::read(p).ok()) {
        Some(bytes) => {
            emu.set_nvram(&bytes);
            saved = Some(bytes);
        }
        None => {
            if let Some(bytes) = sibling_save(&w.game).and_then(|p| std::fs::read(p).ok()) {
                emu.set_nvram(&bytes);
            }
        }
    }
    let audio: AudioQueue = Arc::new(Mutex::new(VecDeque::with_capacity(16384)));
    let _stream = psx::start_audio(audio.clone(), md::AUDIO_HZ as f64);
    w.status.lock().unwrap_or_else(|p| p.into_inner()).status = xenia::Status::Capturing;
    // ~150ms of stereo pairs at the core's output rate.
    let max_q = md::AUDIO_HZ as usize * 15 / 100;
    let mut scratch = Vec::new();
    let mut pacer = psx::Pacer::new();
    let mut region = emu.region();
    while !w.stop.load(Ordering::Relaxed) {
        let req = w.state_req.lock().unwrap_or_else(|p| p.into_inner()).take();
        if let Some(req) = req {
            let msg = handle_state(&mut emu, &w.game, req);
            if matches!(req, StateReq::Load(_)) {
                audio.lock().unwrap_or_else(|p| p.into_inner()).clear();
                pacer.restart();
                // Show the restored picture even while paused.
                w.publish(&emu, &mut scratch);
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
        if w.reset_req.swap(false, Ordering::Relaxed) {
            emu.reset();
        }
        // A region change is a power cycle into the other console.
        let want = region_for(w.region_choice.load(Ordering::Relaxed), w.auto_region);
        if want != region {
            flush_battery(&emu, save_file.as_ref(), &mut saved);
            emu.set_region(want);
            region = want;
            w.region_now.store(want as u8, Ordering::Relaxed);
            audio.lock().unwrap_or_else(|p| p.into_inner()).clear();
            pacer.restart();
        }
        if w.paused.load(Ordering::Relaxed) {
            pacer.restart();
            std::thread::sleep(Duration::from_millis(10));
            continue;
        }
        emu.set_six_button(0, w.six.load(Ordering::Relaxed));
        emu.set_inputs(pad_inputs(w.pad.load(Ordering::Relaxed) as u16));
        emu.run_frame();
        let samples = emu.take_audio();
        let heard = samples.iter().filter(|&&s| s != 0).count() as u64;
        if heard > 0 {
            w.audio_heard.fetch_add(heard, Ordering::Relaxed);
        }
        let mut show = true;
        if w.turbo.load(Ordering::Relaxed) {
            audio.lock().unwrap_or_else(|p| p.into_inner()).clear();
            pacer.restart();
        } else {
            {
                let mut q = audio.lock().unwrap_or_else(|p| p.into_inner());
                psx::keep_audio_lead(&mut q, md::AUDIO_HZ);
                for s in samples.chunks_exact(2) {
                    q.push_back((s[0], s[1]));
                }
                while q.len() > max_q {
                    q.pop_front();
                }
            }
            let pace = pacer.next(emu.refresh_rate());
            if !pace.wait.is_zero() {
                std::thread::sleep(pace.wait);
            }
            // Catching up: emulated (its audio counts) but not shown.
            show = pace.show;
        }
        // Battery memory goes to disk every ~5 s when it changed, so a
        // crash or a killed process can't lose a save.
        if emu.frame_count() % 300 == 0 && emu.take_nvram_dirty() {
            flush_battery(&emu, save_file.as_ref(), &mut saved);
        }
        if show {
            w.publish(&emu, &mut scratch);
            w.gpu.arrived.fetch_add(1, Ordering::Relaxed);
        }
    }
    flush_battery(&emu, save_file.as_ref(), &mut saved);
    w.status.lock().unwrap_or_else(|p| p.into_inner()).status = xenia::Status::Exited;
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    /// Three-button games read A / B / C from the face buttons; the
    /// 6-button extras sit on the shoulders and the top face button.
    #[test]
    fn pad_maps_to_mega_drive_buttons_by_position() {
        let i = pad_inputs(b::UP | b::SQUARE | b::CROSS | b::CIRCLE | b::START);
        assert_eq!(
            i.pads[0],
            button::UP | button::A | button::B | button::C | button::START
        );
        let i = pad_inputs(b::L1 | b::TRIANGLE | b::R1 | b::SELECT | b::LEFT);
        assert_eq!(
            i.pads[0],
            button::X | button::Y | button::Z | button::MODE | button::LEFT
        );
        // Unused PSX buttons do nothing, port 2 stays empty.
        let i = pad_inputs(b::L2 | b::R2);
        assert_eq!(i.pads, [0, 0]);
    }

    #[test]
    fn region_choices_map_to_consoles() {
        assert_eq!(region_for(REGION_AUTO, Region::Japan), Region::Japan);
        assert_eq!(region_for(REGION_USA, Region::Japan), Region::Usa);
        assert_eq!(region_for(REGION_JAPAN, Region::Usa), Region::Japan);
        assert_eq!(region_for(REGION_EUROPE, Region::Usa), Region::Europe);
    }

    /// Files the core can't run are refused by the loader — that
    /// refusal is what routes an unpinned GENESIS launch to RetroArch.
    /// 32X / SG-1000 games and .7z archives are refused by name.
    #[test]
    fn load_refuses_what_it_cant_run() {
        let dir = std::env::temp_dir().join(format!("aes_md_load_test_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let p = dir.join("notagame.md");
        std::fs::write(&p, b"not an image").unwrap();
        assert!(load(&p).is_err());
        // A plausible image (header-less, accepted as raw) under a 32X /
        // SG / 7z name still goes elsewhere.
        let img = vec![0u8; 0x4000];
        for name in ["game.32x", "game.sg", "game.7z"] {
            let q = dir.join(name);
            std::fs::write(&q, &img).unwrap();
            assert!(load(&q).is_err(), "{name}");
        }
        let q = dir.join("game.bin");
        std::fs::write(&q, &img).unwrap();
        assert!(load(&q).is_ok());
        // A 32X header in a .bin.
        let mut x = img.clone();
        x[0x100..0x110].copy_from_slice(b"SEGA 32X        ");
        std::fs::write(&q, &x).unwrap();
        assert!(load(&q).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Battery saves land under the test temp root, never in the user's
    /// data folder.
    #[test]
    fn saves_go_to_a_temp_folder_under_tests() {
        let dir = std::env::temp_dir().join(format!("aes_md_save_path_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let g = dir.join("Game.md");
        std::fs::write(&g, b"abc").unwrap();
        let p = save_path(&g).unwrap();
        assert!(p.starts_with(std::env::temp_dir()), "{}", p.display());
        assert_eq!(
            p.file_name().unwrap().to_string_lossy(),
            format!("Game-{:08x}.srm", crc32fast::hash(b"abc"))
        );
        if let Some(root) = crate::settings::data_root() {
            assert!(!p.starts_with(root));
        }
        assert_eq!(sibling_save(&g), None);
        std::fs::write(dir.join("Game.sav"), b"x").unwrap();
        assert_eq!(sibling_save(&g), Some(dir.join("Game.sav")));
        std::fs::write(dir.join("Game.srm"), b"x").unwrap();
        assert_eq!(sibling_save(&g), Some(dir.join("Game.srm")), ".srm wins");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// End to end on a real game (`AES_MD_GAME`, default Sonic 1 from
    /// the local library; skipped when absent): the worker publishes
    /// 320x224 frames at 4:3, the sound chips play, and a slot save holds
    /// a real picture that loads back.
    #[test]
    #[ignore]
    fn session_runs_a_real_game_and_its_states() {
        let game = std::env::var("AES_MD_GAME")
            .map(PathBuf::from)
            .unwrap_or_else(|_| PathBuf::from("F:/Gaming/Games/Consoles/Sega/Genesis/SONIC1.ZIP"));
        if !game.exists() {
            eprintln!("skipped: {} not found", game.display());
            return;
        }
        // The ROM folder is read-only: states and .meta go next to a copy.
        let dir = std::env::temp_dir().join(format!("aes_md_run_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let copy = dir.join(game.file_name().unwrap());
        std::fs::copy(&game, &copy).unwrap();
        let s = Session::start(&copy).unwrap();
        assert!(s.six_button(), "6-button pad by default");
        // Real time first: the title music plays.
        let t = Instant::now();
        while s.audio_heard() == 0 && t.elapsed() < Duration::from_secs(20) {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(s.audio_heard() > 0, "the sound chips play");
        s.set_turbo(true);
        let t = Instant::now();
        while s.frames().lock().unwrap().seq < 600 && t.elapsed() < Duration::from_secs(60) {
            std::thread::sleep(Duration::from_millis(10));
        }
        {
            let f = s.frames().lock().unwrap();
            assert!(f.seq >= 600, "frames are published");
            assert!(
                matches!(f.w, 256 | 320) && matches!(f.h, 224 | 240),
                "{}x{}",
                f.w,
                f.h
            );
            assert!((f.aspect - 4.0 / 3.0).abs() < 1e-6);
        }
        s.set_paused(true);
        std::thread::sleep(Duration::from_millis(100));
        s.request_state(StateReq::Save(9));
        let wait_msg = |s: &Session| {
            let t = Instant::now();
            loop {
                if let Some(m) = s.take_state_msg() {
                    break m;
                }
                assert!(t.elapsed() < Duration::from_secs(5));
                std::thread::sleep(Duration::from_millis(10));
            }
        };
        let msg = wait_msg(&s);
        assert!(msg.contains("saved"), "{msg}");
        let bytes = std::fs::read(psx::state_path(&copy, 9)).unwrap();
        let mut probe = load(&copy).unwrap();
        probe.load_state(psx::unpack_state(&bytes).1).unwrap();
        let (px, _, _) = probe.framebuffer();
        assert!(
            px.iter().any(|&p| p != px[0]),
            "the state holds a real picture"
        );
        s.request_state(StateReq::Load(9));
        let msg = wait_msg(&s);
        assert!(msg.contains("loaded"), "{msg}");
        // The 3-button choice persists in the game's .meta.
        s.set_six_button(false);
        assert!(!emu_meta::md_six_button(&copy));
        drop(s);
        emu_meta::save_md_six_button(&copy, true);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
