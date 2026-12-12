//! Emulator subsystem: the Emulation/Decomp views plus the per-emulator
//! handlers, config/profile/patch helpers, overlays, and the capture
//! plumbing (WGC on Windows, the nested Wayland compositor elsewhere).

pub mod cap_shader;
pub mod catalog;
pub mod cemu_gpack;
pub mod cemu_overlay;
pub mod decomp;
pub mod emu_dl;
pub mod emu_meta;
pub mod libretro;
pub mod pillarbox;
pub mod cps;
pub mod n64;
pub mod nes;
pub mod gba;
pub mod genesis;
pub mod n3ds;
pub mod snes;
pub mod psx;
pub mod psx_gpu;
pub mod retro_layout;
pub mod rom_editor;
pub mod rpcs3_overlay;
pub mod rpcs3_patch;
pub mod shadps4;
pub mod shadps4_overlay;
pub mod wgc;
#[cfg(not(windows))]
pub mod wlcomp;
pub mod xenia;
pub mod xenia_cfg;
pub mod xenia_overlay;
pub mod xenia_profile;

// The Emulation view prototype — Lacrima's EmulationView chrome:
// `Grid RowDefinitions="*,Auto,Auto"` = the item view on top, the
// 140px control band (section-list toggle left, cover-layout toggle
// right), and the collapsible console-section strip at the bottom.
// The item area is a placeholder until ROM scanning lands; the
// settings tab renders the Emulation sections with the console cards
// expandable but no handler controls wired yet.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::sync::{Arc, Mutex};

use eframe::egui::{
    self, Align, Align2, Color32, CornerRadius, CursorIcon, FontId, Layout, Pos2, Rect, RichText,
    Sense, Shape, Stroke, StrokeKind, UiBuilder, Vec2,
};

use crate::{album_row, carousel, library, paint, search_pill, settings, transport};

// The input tunnel only exists on Windows (PostMessage into the
// hidden emulator window) — off-Windows the emulator runs in its own
// window and handles input natively.
#[cfg(windows)]
use windows::Win32::Foundation::{LPARAM, WPARAM};
#[cfg(windows)]
use windows::Win32::UI::WindowsAndMessaging::{
    WM_CHAR, WM_KEYDOWN, WM_KEYUP, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MBUTTONDOWN, WM_MBUTTONUP,
    WM_MOUSEACTIVATE, WM_MOUSEMOVE, WM_MOUSEWHEEL,
};

/// Section keys that have a playable handler — Xenia/X360,
/// Flycast/DC and xemu/XBOX are wired; the other cards stay
/// browse/collect placeholders.
const XENIA_SECTION: &str = "X360";
const XENIA_HANDLER: &str = "xenia";
const DC_SECTION: &str = "DC";
const FLYCAST_HANDLER: &str = "flycast";
const XBOX_SECTION: &str = "XBOX";
const XEMU_HANDLER: &str = "xemu";
const PS3_SECTION: &str = "PS3";
const RPCS3_HANDLER: &str = "rpcs3";
const PS4_SECTION: &str = "PS4";
const SHADPS4_HANDLER: &str = "shadps4";
const PSX_SECTION: &str = "PSX";
const DUCKSTATION_HANDLER: &str = "duckstation";
/// The embedded in-process PSX core — no exe/download, the section
/// card's path box holds a BIOS path instead.
const ARUANPSX_HANDLER: &str = "aruanpsx";
const PS2_SECTION: &str = "PS2";
const PCSX2_HANDLER: &str = "pcsx2";
const GCN_SECTION: &str = "GCN";
const WII_SECTION: &str = "WII";
const DOLPHIN_HANDLER: &str = "dolphin";
const WIIU_SECTION: &str = "WIIU";
const CEMU_HANDLER: &str = "cemu";
const SWITCH_SECTION: &str = "SWITCH";
const EDEN_HANDLER: &str = "eden";
const THREE_DS_SECTION: &str = "3DS";
const N64_SECTION: &str = "N64";
const NES_SECTION: &str = "NES";
const GENESIS_SECTION: &str = "GENESIS";
/// Sega 32X — RetroArch only for now (`Emulators/32X/Libretro`). A
/// built-in core joins the card through `embedded_handler`.
const SEGA32X_SECTION: &str = "32X";
const SNES_SECTION: &str = "SNES";
const GBA_SECTION: &str = "GBA";
const PSP_SECTION: &str = "PSP";
const SATURN_SECTION: &str = "SATURN";
const FBN_SECTION: &str = "FBN";
/// The embedded in-process CPS-1 core — no exe, no firmware. Sets it
/// can't assemble fall back to RetroArch unless it was pinned.
const ARUANCPSX_HANDLER: &str = "aruancpsx";
/// The embedded in-process NES core — no exe, no firmware. Images it
/// can't run (unsupported boards, FDS) fall back to RetroArch unless
/// it was pinned.
const ARUANNEX_HANDLER: &str = "aruannex";
/// The embedded in-process Mega Drive / Genesis core — no exe, no
/// firmware. Files it can't run (32X, SG-1000, .7z) fall back to
/// RetroArch unless it was pinned.
const ARUANGEN_HANDLER: &str = "aruangen";
const ARCADE_SECTION: &str = "ARCADE";
const RETROARCH_HANDLER: &str = "retroarch";

/// The persisted selected-core field for a RetroArch-backed section —
/// each section keeps its own choice; empty means the first
/// installed core by display name.
fn selected_core<'a>(
    cfg: &'a mut settings::Emulation,
    section: libretro::Section,
) -> &'a mut String {
    match section {
        libretro::Section::ThreeDs => &mut cfg.selected_3ds_core,
        libretro::Section::N64 => &mut cfg.selected_n64_core,
        libretro::Section::Nes => &mut cfg.selected_nes_core,
        libretro::Section::Genesis => &mut cfg.selected_genesis_core,
        libretro::Section::Sega32x => &mut cfg.selected_32x_core,
        libretro::Section::Snes => &mut cfg.selected_snes_core,
        libretro::Section::Gba => &mut cfg.selected_gba_core,
        libretro::Section::Psp => &mut cfg.selected_psp_core,
        libretro::Section::Saturn => &mut cfg.selected_saturn_core,
        libretro::Section::FbNeo => &mut cfg.selected_fbn_core,
        libretro::Section::Arcade => &mut cfg.selected_arcade_core,
    }
}

/// Read-only form for launch — `launch()` only borrows `cfg`.
fn selected_core_id<'a>(cfg: &'a settings::Emulation, section: libretro::Section) -> &'a str {
    match section {
        libretro::Section::ThreeDs => cfg.selected_3ds_core.as_str(),
        libretro::Section::N64 => cfg.selected_n64_core.as_str(),
        libretro::Section::Nes => cfg.selected_nes_core.as_str(),
        libretro::Section::Genesis => cfg.selected_genesis_core.as_str(),
        libretro::Section::Sega32x => cfg.selected_32x_core.as_str(),
        libretro::Section::Snes => cfg.selected_snes_core.as_str(),
        libretro::Section::Gba => cfg.selected_gba_core.as_str(),
        libretro::Section::Psp => cfg.selected_psp_core.as_str(),
        libretro::Section::Saturn => cfg.selected_saturn_core.as_str(),
        libretro::Section::FbNeo => cfg.selected_fbn_core.as_str(),
        libretro::Section::Arcade => cfg.selected_arcade_core.as_str(),
    }
}

/// The settings-card handler row for a section — the emulator's
/// display name, managed-install lookup, and download starter
/// (Lacrima's per-section `EmulationHandlerAppItem`).
struct HandlerSpec {
    /// Section key the row defaults to ("X360", "DC").
    section: &'static str,
    /// `cfg.emulators` / `default_handlers` id ("xenia", "flycast").
    handler: &'static str,
    /// Display name ("Xenia", "Flycast").
    name: &'static str,
    /// Textbox hint for the launcher path.
    exe_hint: &'static str,
    /// File-dialog title for Browse.
    dialog_title: &'static str,
    /// Managed-install exe lookup (`emu_dl::*_exe`).
    installed_exe: fn() -> Option<PathBuf>,
    /// Kick the GitHub-release install (`emu_dl::download_*`).
    download: fn() -> emu_dl::Shared,
}

fn handler_spec(section_key: &str) -> Option<HandlerSpec> {
    Some(match section_key {
        XENIA_SECTION => HandlerSpec {
            section: XENIA_SECTION,
            handler: XENIA_HANDLER,
            name: "Xenia",
            exe_hint: "Path to xenia.exe",
            dialog_title: "Locate xenia.exe",
            installed_exe: emu_dl::xenia_exe,
            download: emu_dl::download_xenia,
        },
        DC_SECTION => HandlerSpec {
            section: DC_SECTION,
            handler: FLYCAST_HANDLER,
            name: "Flycast",
            exe_hint: "Path to flycast.exe",
            dialog_title: "Locate flycast.exe",
            installed_exe: emu_dl::flycast_exe,
            download: emu_dl::download_flycast,
        },
        XBOX_SECTION => HandlerSpec {
            section: XBOX_SECTION,
            handler: XEMU_HANDLER,
            name: "xemu",
            exe_hint: "Path to xemu.exe",
            dialog_title: "Locate xemu.exe",
            installed_exe: emu_dl::xemu_exe,
            download: emu_dl::download_xemu,
        },
        PS3_SECTION => HandlerSpec {
            section: PS3_SECTION,
            handler: RPCS3_HANDLER,
            name: "RPCS3",
            exe_hint: "Path to rpcs3.exe",
            dialog_title: "Locate rpcs3.exe",
            installed_exe: emu_dl::rpcs3_exe,
            download: emu_dl::download_rpcs3,
        },
        PS4_SECTION => HandlerSpec {
            section: PS4_SECTION,
            handler: SHADPS4_HANDLER,
            name: "shadPS4",
            exe_hint: "Path to shadPS4.exe",
            dialog_title: "Locate shadPS4.exe",
            installed_exe: emu_dl::shadps4_exe,
            download: emu_dl::download_shadps4,
        },
        PSX_SECTION => HandlerSpec {
            section: PSX_SECTION,
            handler: DUCKSTATION_HANDLER,
            name: "DuckStation",
            exe_hint: "Path to duckstation-qt-x64-ReleaseLTCG.exe",
            dialog_title: "Locate DuckStation",
            installed_exe: emu_dl::duckstation_exe,
            download: emu_dl::download_duckstation,
        },
        PS2_SECTION => HandlerSpec {
            section: PS2_SECTION,
            handler: PCSX2_HANDLER,
            name: "PCSX2",
            exe_hint: "Path to pcsx2-qt.exe",
            dialog_title: "Locate pcsx2-qt.exe",
            installed_exe: emu_dl::pcsx2_exe,
            download: emu_dl::download_pcsx2,
        },
        // GameCube + Wii share one Dolphin install — Lacrima's
        // DolphinHandler covers both album titles.
        GCN_SECTION | WII_SECTION => HandlerSpec {
            section: GCN_SECTION,
            handler: DOLPHIN_HANDLER,
            name: "Dolphin",
            exe_hint: "Path to Dolphin.exe",
            dialog_title: "Locate Dolphin.exe",
            installed_exe: emu_dl::dolphin_exe,
            download: emu_dl::download_dolphin,
        },
        WIIU_SECTION => HandlerSpec {
            section: WIIU_SECTION,
            handler: CEMU_HANDLER,
            name: "Cemu",
            exe_hint: "Path to Cemu.exe",
            dialog_title: "Locate Cemu.exe",
            installed_exe: emu_dl::cemu_exe,
            download: emu_dl::download_cemu,
        },
        SWITCH_SECTION => HandlerSpec {
            section: SWITCH_SECTION,
            handler: EDEN_HANDLER,
            name: "Eden",
            exe_hint: "Path to eden.exe",
            dialog_title: "Locate eden.exe",
            installed_exe: emu_dl::eden_exe,
            download: emu_dl::download_eden,
        },
        THREE_DS_SECTION => retroarch_spec(THREE_DS_SECTION),
        // N64, NES, Genesis, SNES + GBA share the RetroArch handler +
        // frontend install — only the Libretro core set is
        // section-specific.
        N64_SECTION => retroarch_spec(N64_SECTION),
        NES_SECTION => retroarch_spec(NES_SECTION),
        GENESIS_SECTION => retroarch_spec(GENESIS_SECTION),
        SEGA32X_SECTION => retroarch_spec(SEGA32X_SECTION),
        SNES_SECTION => retroarch_spec(SNES_SECTION),
        GBA_SECTION => retroarch_spec(GBA_SECTION),
        PSP_SECTION => retroarch_spec(PSP_SECTION),
        SATURN_SECTION => retroarch_spec(SATURN_SECTION),
        FBN_SECTION => retroarch_spec(FBN_SECTION),
        ARCADE_SECTION => retroarch_spec(ARCADE_SECTION),
        _ => return None,
    })
}

/// Every RetroArch-backed section shows the same handler row — one
/// shared frontend install; only the Libretro core set differs.
fn retroarch_spec(section: &'static str) -> HandlerSpec {
    HandlerSpec {
        section,
        handler: RETROARCH_HANDLER,
        name: "RetroArch",
        exe_hint: "Path to retroarch.exe",
        dialog_title: "Locate retroarch.exe",
        installed_exe: emu_dl::retroarch_exe,
        download: emu_dl::download_retroarch,
    }
}

/// Handler id → launch kind. Shared by `launch` and the setup-gear
/// so both resolve the same executable flavor.
fn handler_kind(handler: Option<&str>) -> Option<xenia::Kind> {
    Some(match handler {
        Some(XENIA_HANDLER) => xenia::Kind::Xenia,
        Some(FLYCAST_HANDLER) => xenia::Kind::Flycast,
        Some(XEMU_HANDLER) => xenia::Kind::Xemu,
        Some(RPCS3_HANDLER) => xenia::Kind::Rpcs3,
        Some(SHADPS4_HANDLER) => xenia::Kind::Shadps4,
        Some(DUCKSTATION_HANDLER) => xenia::Kind::DuckStation,
        Some(PCSX2_HANDLER) => xenia::Kind::Pcsx2,
        Some(DOLPHIN_HANDLER) => xenia::Kind::Dolphin,
        Some(CEMU_HANDLER) => xenia::Kind::Cemu,
        Some(EDEN_HANDLER) => xenia::Kind::Eden,
        Some(RETROARCH_HANDLER) => xenia::Kind::RetroArch,
        _ => return None,
    })
}

/// The section's fallback handler — what `active_handler` returns
/// when `default_handlers` has no pinned choice. PSX falls back to
/// the embedded AruanPSX core; the card's "Set default" button is
/// how a different handler takes over.
fn fallback_handler(key: &str) -> Option<&'static str> {
    // A built-in core is always the default until the user picks an
    // external emulator (`default_handlers`).
    if let Some((h, _)) = embedded_handler(key) {
        return Some(h);
    }
    Some(match key {
        XENIA_SECTION => XENIA_HANDLER,
        DC_SECTION => FLYCAST_HANDLER,
        XBOX_SECTION => XEMU_HANDLER,
        PS3_SECTION => RPCS3_HANDLER,
        PS4_SECTION => SHADPS4_HANDLER,
        PS2_SECTION => PCSX2_HANDLER,
        GCN_SECTION | WII_SECTION => DOLPHIN_HANDLER,
        WIIU_SECTION => CEMU_HANDLER,
        SWITCH_SECTION => EDEN_HANDLER,
        PSP_SECTION | SATURN_SECTION | ARCADE_SECTION => RETROARCH_HANDLER,
        _ => return None,
    })
}

const BUILTIN_ICON_KEY: &str = "<aes-builtin>";

/// The AES app icon (the same PNG as the window/taskbar icon),
/// decoded once.
fn aes_icon() -> &'static (usize, usize, Vec<u8>) {
    static ICON: std::sync::OnceLock<(usize, usize, Vec<u8>)> = std::sync::OnceLock::new();
    ICON.get_or_init(|| {
        image::load_from_memory(include_bytes!("../../assets/AES.png"))
            .map(|i| {
                let i = i.to_rgba8();
                (i.width() as usize, i.height() as usize, i.into_raw())
            })
            .unwrap_or((0, 0, Vec::new()))
    })
}

fn aes_icon_size() -> [usize; 2] {
    let (w, h, _) = aes_icon();
    [*w, *h]
}

fn aes_icon_rgba() -> Vec<u8> {
    aes_icon().2.clone()
}

/// A handler that runs inside AES itself (crate/core shipped with the
/// app, no executable) — its section shows the AES icon on the setup
/// tile, which is display-only: there is nothing to launch.
fn is_builtin_handler(handler: &str) -> bool {
    handler == ARUANPSX_HANDLER
        || handler == ARUANCPSX_HANDLER
        || handler == ARUANNEX_HANDLER
        || handler == ARUANGEN_HANDLER
}

/// The embedded (in-process) handler a section card offers above
/// its managed one — `(handler id, display name)`. The row's path
/// box carries the core's firmware file (PSX BIOS), not an exe.
fn embedded_handler(key: &str) -> Option<(&'static str, &'static str)> {
    match key {
        PSX_SECTION => Some((ARUANPSX_HANDLER, "AruanPSX")),
        FBN_SECTION => Some((ARUANCPSX_HANDLER, "AruanCPSX")),
        NES_SECTION | SNES_SECTION | N64_SECTION | GBA_SECTION | THREE_DS_SECTION => Some((ARUANNEX_HANDLER, "AruanNEX")),
        GENESIS_SECTION | SEGA32X_SECTION => Some((ARUANGEN_HANDLER, "AruanGEN")),
        _ => None,
    }
}

/// The cache-clear status line — it describes the refetch, so it goes
/// away when the refetch is done (it used to stay up until a launch or
/// another notice replaced it).
const REFETCH_NOTICE: &str = "Section cache cleared — refetching…";

fn clear_finished_refetch(notice: &mut Option<String>, idle: bool) {
    if idle && notice.as_deref() == Some(REFETCH_NOTICE) {
        *notice = None;
    }
}

/// Unscaled body height of an expanded section card. RetroArch cards
/// carry the core selector (one row more than the plain handler
/// row); an embedded core adds its own row (104px) above the managed
/// one — the bottom-pinned status/hint slots need the room or they
/// land on the buttons.
fn card_body_h(key: &str) -> f32 {
    let Some(spec) = handler_spec(key) else {
        return 74.0;
    };
    let base = if spec.handler == RETROARCH_HANDLER && libretro::Section::from_key(key).is_some() {
        228.0
    } else {
        196.0
    };
    base + if embedded_handler(key).is_some() { 104.0 } else { 0.0 }
}

/// Nine per-game savestate slots served by an embedded core's worker
/// (requests run between emulated frames).
pub trait StateSlots {
    fn quick_slot(&self) -> u8;
    fn set_quick_slot(&self, n: u8);
    /// Age of a slot's file, `None` when empty.
    fn state_age(&self, slot: u8) -> Option<std::time::Duration>;
    fn request_state(&self, req: psx::StateReq);
    fn take_state_msg(&self) -> Option<String>;
}

macro_rules! state_slots {
    ($t:ty) => {
        impl StateSlots for $t {
            fn quick_slot(&self) -> u8 {
                <$t>::quick_slot(self)
            }
            fn set_quick_slot(&self, n: u8) {
                <$t>::set_quick_slot(self, n)
            }
            fn state_age(&self, slot: u8) -> Option<std::time::Duration> {
                <$t>::state_age(self, slot)
            }
            fn request_state(&self, req: psx::StateReq) {
                <$t>::request_state(self, req)
            }
            fn take_state_msg(&self) -> Option<String> {
                <$t>::take_state_msg(self)
            }
        }
    };
}
state_slots!(psx::Session);
state_slots!(cps::Session);
state_slots!(nes::Session);
state_slots!(snes::Session);
state_slots!(gba::Session);
state_slots!(genesis::Session);
state_slots!(n64::Session);
state_slots!(n3ds::Session);

/// A running session — an external emulator process captured via
/// WGC (Windows) or the nested compositor, or the embedded AruanPSX
/// core running in-process. Both fill the same `wgc::FrameSlot`
/// contract, so the presentation layer treats them identically.
pub enum Session {
    External(xenia::Session),
    Psx(psx::Session),
    Cps(cps::Session),
    Nes(nes::Session),
    Snes(snes::Session),
    Gba(gba::Session),
    Md(genesis::Session),
    N3ds(n3ds::Session),
    N64(n64::Session),
}

impl Session {
    pub fn game(&self) -> &Path {
        match self {
            Self::External(s) => &s.game,
            Self::Psx(s) => &s.game,
            Self::Cps(s) => &s.game,
            Self::Nes(s) => &s.game,
            Self::N64(s) => &s.game,
            Self::Snes(s) => &s.game,
            Self::Gba(s) => &s.game,
            Self::Md(s) => &s.game,
            Self::N3ds(s) => &s.game,
        }
    }

    pub fn status(&self) -> xenia::Status {
        match self {
            Self::External(s) => s.status(),
            Self::Psx(s) => s.status(),
            Self::Cps(s) => s.status(),
            Self::Nes(s) => s.status(),
            Self::N64(s) => s.status(),
            Self::Snes(s) => s.status(),
            Self::Gba(s) => s.status(),
            Self::Md(s) => s.status(),
            Self::N3ds(s) => s.status(),
        }
    }

    pub fn frames(&self) -> &Arc<Mutex<wgc::FrameSlot>> {
        match self {
            Self::External(s) => s.frames(),
            Self::Psx(s) => s.frames(),
            Self::Cps(s) => s.frames(),
            Self::Nes(s) => s.frames(),
            Self::N64(s) => s.frames(),
            Self::Snes(s) => s.frames(),
            Self::Gba(s) => s.frames(),
            Self::Md(s) => s.frames(),
            Self::N3ds(s) => s.frames(),
        }
    }

    pub fn gpu_state(&self) -> &Arc<wgc::GpuState> {
        match self {
            Self::External(s) => s.gpu_state(),
            Self::Psx(s) => s.gpu_state(),
            Self::Cps(s) => s.gpu_state(),
            Self::Nes(s) => s.gpu_state(),
            Self::N64(s) => s.gpu_state(),
            Self::Snes(s) => s.gpu_state(),
            Self::Gba(s) => s.gpu_state(),
            Self::Md(s) => s.gpu_state(),
            Self::N3ds(s) => s.gpu_state(),
        }
    }

    pub fn render(&self) -> &Arc<wgc::RenderShared> {
        match self {
            Self::External(s) => s.render(),
            Self::Psx(s) => s.render(),
            Self::Cps(s) => s.render(),
            Self::Nes(s) => s.render(),
            Self::N64(s) => s.render(),
            Self::Snes(s) => s.render(),
            Self::Gba(s) => s.render(),
            Self::Md(s) => s.render(),
            Self::N3ds(s) => s.render(),
        }
    }

    pub fn stop(&self) {
        match self {
            Self::External(s) => s.stop(),
            Self::Psx(s) => s.stop(),
            Self::Cps(s) => s.stop(),
            Self::Nes(s) => s.stop(),
            Self::N64(s) => s.stop(),
            Self::Snes(s) => s.stop(),
            Self::Gba(s) => s.stop(),
            Self::Md(s) => s.stop(),
            Self::N3ds(s) => s.stop(),
        }
    }

    pub fn set_paused(&self, on: bool) -> bool {
        match self {
            Self::External(s) => s.set_paused(on),
            Self::Psx(s) => s.set_paused(on),
            Self::Cps(s) => s.set_paused(on),
            Self::Nes(s) => s.set_paused(on),
            Self::N64(s) => s.set_paused(on),
            Self::Snes(s) => s.set_paused(on),
            Self::Gba(s) => s.set_paused(on),
            Self::Md(s) => s.set_paused(on),
            Self::N3ds(s) => s.set_paused(on),
        }
    }

    pub fn is_paused(&self) -> bool {
        match self {
            Self::External(s) => s.is_paused(),
            Self::Psx(s) => s.is_paused(),
            Self::Cps(s) => s.is_paused(),
            Self::Nes(s) => s.is_paused(),
            Self::N64(s) => s.is_paused(),
            Self::Snes(s) => s.is_paused(),
            Self::Gba(s) => s.is_paused(),
            Self::Md(s) => s.is_paused(),
            Self::N3ds(s) => s.is_paused(),
        }
    }

    /// True while the session's pixels are produced in-process —
    /// WGC-hidden windows on Windows, the nested compositor off it,
    /// always for the embedded core.
    /// The built-in core running the session and whether it draws on the
    /// GPU (AruanPSX's hardware renderer) — None for an external emulator
    /// captured through WGC. Feeds the stats overlay's source line.
    pub fn builtin_core(&self) -> Option<(&'static str, bool)> {
        match self {
            Self::External(_) => None,
            Self::Psx(s) => Some(("AruanPSX", s.hw_active())),
            Self::Cps(_) => Some(("AruanCPSX", false)),
            Self::N3ds(s) => Some(("AruanNEX", s.gpu_active())),
            Self::N64(s) => Some(("AruanNEX", s.gpu_active())),
            Self::Nes(_) | Self::Snes(_) | Self::Gba(_) => Some(("AruanNEX", false)),
            Self::Md(_) => Some(("AruanGEN", false)),
        }
    }

    pub fn embedded(&self) -> bool {
        match self {
            Self::External(s) => s.embedded(),
            Self::Psx(_) | Self::Cps(_) | Self::Nes(_) | Self::Snes(_) | Self::Gba(_) | Self::Md(_) | Self::N3ds(_) | Self::N64(_) => true,
        }
    }

    /// The embedded core refused the game on its worker (N64 loads
    /// there so the viewport opens at once) — see `EmuView::load_failed`.
    pub fn load_error(&self) -> Option<String> {
        match self {
            Self::N64(s) => s.load_error(),
            Self::N3ds(s) => s.load_error(),
            _ => None,
        }
    }

    /// Past the point where the launch could still fall back to
    /// RetroArch: the core has the game (always, for cores that load on
    /// the launch thread).
    fn game_loaded(&self) -> bool {
        match self {
            Self::N64(s) => s.loaded(),
            Self::N3ds(s) => s.loaded(),
            _ => true,
        }
    }

    pub fn finished(&mut self) -> bool {
        match self {
            Self::External(s) => s.finished(),
            Self::Psx(s) => s.finished(),
            Self::Cps(s) => s.finished(),
            Self::Nes(s) => s.finished(),
            Self::N64(s) => s.finished(),
            Self::Snes(s) => s.finished(),
            Self::Gba(s) => s.finished(),
            Self::Md(s) => s.finished(),
            Self::N3ds(s) => s.finished(),
        }
    }

    /// The concrete external session — the window-input tunnel and
    /// client-chrome math only exist for spawned processes.
    pub fn external(&self) -> Option<&xenia::Session> {
        match self {
            Self::External(s) => Some(s),
            Self::Psx(_) | Self::Cps(_) | Self::Nes(_) | Self::Snes(_) | Self::Gba(_) | Self::Md(_) | Self::N3ds(_) | Self::N64(_) => None,
        }
    }

    /// The embedded cores' savestate slots — the context menu's
    /// Save/Load State entries and the F5-F7 keys.
    pub fn states(&self) -> Option<&dyn StateSlots> {
        match self {
            Self::Psx(s) => Some(s),
            Self::Cps(s) => Some(s),
            Self::Nes(s) => Some(s),
            Self::N64(s) => Some(s),
            Self::Snes(s) => Some(s),
            Self::Gba(s) => Some(s),
            Self::Md(s) => Some(s),
            Self::N3ds(s) => Some(s),
            Self::External(_) => None,
        }
    }

    /// The embedded CPS-1 session — the screen-rotation menu.
    pub fn cps(&self) -> Option<&cps::Session> {
        match self {
            Self::Cps(s) => Some(s),
            _ => None,
        }
    }

    /// The embedded Mega Drive session — the controller-type and region
    /// menus.
    pub fn md(&self) -> Option<&genesis::Session> {
        match self {
            Self::Md(s) => Some(s),
            _ => None,
        }
    }

    /// The embedded-N64 session — its internal-resolution and VI-filter
    /// menus.
    pub fn n64(&self) -> Option<&n64::Session> {
        match self {
            Self::N64(s) => Some(s),
            _ => None,
        }
    }

    /// The embedded-PSX session — the host-GPU renderer and the
    /// internal-resolution/texture-filter menu only exist for it.
    pub fn psx(&self) -> Option<&psx::Session> {
        match self {
            Self::Psx(s) => Some(s),
            _ => None,
        }
    }

    /// Posted activation/focus messages — no window exists to
    /// activate on the embedded core.
    pub fn send_activation(&self) -> usize {
        match self {
            Self::External(s) => s.send_activation(),
            Self::Psx(_) | Self::Cps(_) | Self::Nes(_) | Self::Snes(_) | Self::Gba(_) | Self::Md(_) | Self::N3ds(_) | Self::N64(_) => 0,
        }
    }
}

/// Lacrima's EmulationConsoleCatalog FilePatterns — what a section's
/// handler accepts (the handler *is* the file-type filter). Archives
/// are appended to every section like `GetScanPatterns` does.
fn section_patterns(key: &str) -> &'static [&'static str] {
    match key {
        "SNES" => &["sfc", "smc", "fig", "swc"],
        "NES" => &["nes", "fds", "unf", "unif"],
        "N64" => &["n64", "z64", "v64"],
        "DC" => &["cdi", "gdi", "chd", "cue", "iso"],
        "GCN" => &[
            "iso", "gcm", "ciso", "gcz", "rvz", "wia", "dol", "elf", "tgc",
        ],
        "GBA" => &["gba"],
        "GENESIS" => &["gen", "md", "smd", "32x", "sg", "bin", "zip", "7z"],
        // Plain .bin belongs to Genesis; the folder scan still claims a
        // .bin whose header is a 32X one (`scan_claims_by_header`).
        "32X" => &["32x", "zip", "7z"],
        "3DS" => &["3ds", "3dsx", "cci", "cxi", "cia"],
        "WII" => &["iso", "wbfs", "wad"],
        "WIIU" => &["wud", "wux", "wua", "rpx"],
        "SWITCH" => &["xci", "nsp", "nsz", "nca"],
        "PSX" => &["cue", "bin", "img", "iso", "chd", "pbp", "m3u"],
        "PS2" => &["iso", "bin", "img", "mdf", "nrg", "chd"],
        "PS3" => &["iso", "pkg", "ps3"],
        "PS4" => &["pkg"],
        "ARCADE" => &["chd", "zip", "7z"],
        "XBOX" => &["iso", "xbe", "xiso"],
        "X360" => &["iso", "xex"],
        "FBN" => &["zip", "7z", "dat"],
        "SATURN" => &["cue", "chd", "iso", "bin", "img", "zip", "7z"],
        "PSP" => &["iso", "cso", "pbp", "chd"],
        _ => &[],
    }
}

const ARCHIVE_EXTS: &[&str] = &["zip", "7z", "rar"];

/// A ROM's cover: the fetched box-art sidecar when one exists —
/// otherwise `None` so the card falls back to the console art.
fn rom_cover(p: &Path) -> Option<library::CoverSrc> {
    let c = emu_meta::cover_path(p);
    c.exists().then_some(library::CoverSrc::File(c))
}

/// A section tile's cover stack, bottom layer first / top cover last
/// (album_row's fan order): the top is the first game's box art when
/// `use_first` (console art otherwise, or when that game has none),
/// and up to 3 more games peek out beneath it — the strip's hover fan
/// spreads them like an album's covers. A single-cover stack left the
/// fan nothing to spread. Discs of one game count once (Galerians'
/// three identical covers fanning out would read as a glitch). Only
/// the first few tracks are probed — each probe is a file stat.
fn section_cover_stack(
    tracks: &[PathBuf],
    use_first: bool,
    art: Vec<library::CoverSrc>,
    cover: &dyn Fn(&Path) -> Option<library::CoverSrc>,
) -> Vec<library::CoverSrc> {
    let group = |p: &Path| {
        let stem = p.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
        crate::disc_group::parse(&stem)
            .map(|(base, _)| crate::disc_group::group_key(&base))
            .unwrap_or_else(|| stem.to_lowercase())
    };
    let first_cover = tracks.first().filter(|_| use_first).and_then(|p| cover(p));
    let top = first_cover.clone().map(|c| vec![c]).unwrap_or(art);
    let mut seen = std::collections::HashSet::new();
    if first_cover.is_some() {
        seen.insert(group(&tracks[0]));
    }
    let mut under = Vec::new();
    for p in tracks.iter().take(16) {
        if under.len() + top.len() >= library::MAX_COVERS {
            break;
        }
        if !seen.insert(group(p)) {
            continue;
        }
        if let Some(c) = cover(p) {
            under.push(c);
        }
    }
    under.reverse();
    under.extend(top);
    under
}

/// The console art a section tile falls back to.
fn console_art(art_dir: Option<&Path>, key: &str) -> Vec<library::CoverSrc> {
    let Some(stem) = CONSOLES.iter().find(|(k, _, _)| *k == key).map(|c| c.2) else {
        return Vec::new();
    };
    if stem.is_empty() {
        return Vec::new();
    }
    art_dir
        .map(|d| vec![library::CoverSrc::File(d.join(format!("{stem}.png")))])
        .unwrap_or_default()
}

/// The section tile's catalog key — stored in the synthetic
/// `emu:<key>` dir so strip reordering can't break key↔tile mapping.
/// The running 3DS game's layout options: (the core's option spelling, the
/// game's RetroArch options file, the core-wide one). None outside the
/// 3DS section, for embedded sessions and for cores without a layout
/// option (Panda3DS).
fn three_ds_layout_target(
    emu: &EmuView,
    cfg: &settings::Emulation,
) -> Option<(retro_layout::CoreLayout, PathBuf, PathBuf)> {
    if emu.loaded_key.as_deref() != Some(THREE_DS_SECTION) {
        return None;
    }
    let session = emu.session.as_ref()?;
    session.external()?;
    let section = libretro::Section::ThreeDs;
    let core = libretro::resolve_core(section, selected_core_id(cfg, section))?;
    let layout = retro_layout::for_core(&core.id)?;
    let frontend = emu_dl::retroarch_dir()?;
    Some((
        layout,
        retro_layout::game_opt_path(&frontend, layout.config_dir, session.game()),
        retro_layout::core_opt_path(&frontend, layout.config_dir),
    ))
}

/// Write the section-wide 3DS layout into a game's RetroArch core
/// options (selected core). None when written or when the core has no
/// layout option; Some(error) otherwise.
fn apply_3ds_layout(cfg: &settings::Emulation, game: &Path) -> Option<String> {
    let section = libretro::Section::ThreeDs;
    let core = libretro::resolve_core(section, selected_core_id(cfg, section))?;
    let layout = retro_layout::for_core(&core.id)?;
    let frontend = emu_dl::retroarch_dir()?;
    let (l, sw) = n3ds::unpack_layout(cfg.three_ds_layout);
    retro_layout::write(
        &layout,
        &retro_layout::game_opt_path(&frontend, layout.config_dir, game),
        &retro_layout::core_opt_path(&frontend, layout.config_dir),
        l,
        sw,
    )
    .err()
    .map(|e| e.to_string())
}

/// A section's render options as the panel shows them: its own picture
/// settings, with the app-wide stats overlay options (a section switch
/// must not turn the overlay off).
fn section_render(cfg: &settings::Emulation, key: &str) -> settings::RenderOpts {
    let mut r = cfg.render.get(key).cloned().unwrap_or_default();
    if let Some(st) = &cfg.stats {
        r.apply_stats(st);
    }
    r
}

fn section_key(sec: &library::Album) -> String {
    sec.dir
        .to_str()
        .and_then(|d| d.strip_prefix("emu:"))
        .unwrap_or_default()
        .to_string()
}

/// Console sections — (key, display title, art asset stem). Lacrima
/// *discovers* sections by enumerating Assets/Consoles (a console with
/// no art file gets no card — Nintendo DS has none), orders them by
/// filename (that's why GameCube's `GC.png` precedes `Genesis.png`),
/// and derives titles via the catalog's display-name lookup.
const CONSOLES: &[(&str, &str, &str)] = &[
    ("3DS", "Nintendo 3DS", "3DS"),
    ("ARCADE", "Arcade", "Arcade"),
    ("DC", "Dreamcast", "Dreamcast"),
    ("FBN", "CPS1-3", "CPS"),
    ("GBA", "Game Boy Advance", "GBA"),
    ("GCN", "Nintendo GameCube", "GC"),
    ("GENESIS", "Sega Genesis", "Genesis"),
    ("32X", "Sega 32X", "32X"),
    ("N64", "Nintendo 64", "N64"),
    ("NES", "Nintendo Entertainment System", "NES"),
    ("PS2", "PlayStation 2", "PS2"),
    ("PS3", "PlayStation 3", "PS3"),
    ("PS4", "PlayStation 4", "PS4"),
    ("PSP", "PlayStation Portable", "PSP"),
    ("PSX", "PlayStation", "PSX"),
    ("SNES", "Super Nintendo", "SNES"),
    ("SATURN", "Sega Saturn", "Saturn"),
    ("SWITCH", "Nintendo Switch", "Switch"),
    ("WII", "Nintendo Wii", "Wii"),
    ("WIIU", "Nintendo Wii U", "WiiU"),
    ("X360", "Xbox 360", "X360"),
    ("XBOX", "Xbox", "Xbox"),
];

/// 384px thumbnails of Lacrima's Assets/Consoles art, embedded so the
/// exe stays self-contained. Extracted to the data dir at startup and
/// referenced as `CoverSrc::File` — the row's decode/cache path then
/// handles them like any folder cover.
const ART: &[(&str, &[u8])] = &[
    ("3DS", include_bytes!("../../assets/consoles/3DS.png")),
    ("Arcade", include_bytes!("../../assets/consoles/Arcade.png")),
    (
        "Dreamcast",
        include_bytes!("../../assets/consoles/Dreamcast.png"),
    ),
    ("CPS", include_bytes!("../../assets/consoles/CPS.png")),
    ("GBA", include_bytes!("../../assets/consoles/GBA.png")),
    ("GC", include_bytes!("../../assets/consoles/GC.png")),
    ("Genesis", include_bytes!("../../assets/consoles/Genesis.png")),
    ("32X", include_bytes!("../../assets/consoles/32X.png")),
    ("N64", include_bytes!("../../assets/consoles/N64.png")),
    ("NES", include_bytes!("../../assets/consoles/NES.png")),
    ("PS2", include_bytes!("../../assets/consoles/PS2.png")),
    ("PS3", include_bytes!("../../assets/consoles/PS3.png")),
    ("PS4", include_bytes!("../../assets/consoles/PS4.png")),
    ("PSP", include_bytes!("../../assets/consoles/PSP.png")),
    ("PSX", include_bytes!("../../assets/consoles/PSX.png")),
    ("SNES", include_bytes!("../../assets/consoles/SNES.png")),
    ("Saturn", include_bytes!("../../assets/consoles/Saturn.png")),
    ("Switch", include_bytes!("../../assets/consoles/Switch.png")),
    ("Wii", include_bytes!("../../assets/consoles/Wii.png")),
    ("WiiU", include_bytes!("../../assets/consoles/WiiU.png")),
    ("X360", include_bytes!("../../assets/consoles/X360.png")),
    ("Xbox", include_bytes!("../../assets/consoles/Xbox.png")),
];

/// Extract the embedded console art into `<data>/Assets/Consoles/`
/// (only missing/stale files are rewritten) — returns the dir.
/// Right-cluster slot packing for the emulation control band: `rx`
/// walks left from the band's right edge in 110s steps. A slot whose
/// 60s button would reach into the centered pause button's zone — or
/// land on an already-placed icon (`taken` centers) — parks at
/// `left_next` instead: the gap between the left toggles and the
/// pause, while room remains. `force_park` unconditionally parks the
/// slot (the balance split picks the innermost icons this way).
/// Returns NaN for absent slots (`cond == false`); keeps the packed
/// position when no spot is free (degenerate ultra-narrow fallback).
fn band_slot(
    cond: bool,
    force_park: bool,
    rx: &mut f32,
    left_next: &mut f32,
    taken: &mut Vec<f32>,
    pause: Rect,
    s: f32,
) -> f32 {
    if !cond {
        return f32::NAN;
    }
    let mut x = *rx;
    *rx -= 110.0 * s;
    let gap = 10.0 * s;
    let blocked = |p: f32| taken.iter().any(|&t| (p - t).abs() < 70.0 * s);
    let intrudes = x - 30.0 * s < pause.max.x + gap && x + 30.0 * s > pause.min.x - gap;
    if force_park || intrudes || blocked(x) {
        let cand = *left_next;
        if cand + 30.0 * s <= pause.min.x - gap && !blocked(cand) {
            x = cand;
            *left_next = cand + 110.0 * s;
        }
    }
    taken.push(x);
    x
}

/// Where a carousel Play action goes (Lacrima's PlayCommand →
/// RequestEmulatorLaunch shape): the running game only un-dismisses
/// the capture viewport; a different game while a session runs
/// queues a pending launch and closes the emulator first; no
/// session launches straight away.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PlayRoute {
    UnDismiss,
    QueuePending,
    Launch,
}

fn play_route(session_on: bool, running_same: bool) -> PlayRoute {
    if running_same {
        PlayRoute::UnDismiss
    } else if session_on {
        PlayRoute::QueuePending
    } else {
        PlayRoute::Launch
    }
}

/// Balance split for the emulation band: returns the present-icon
/// ordinal at which slots should start parking left, so the band
/// reads symmetric around the centered pause (`n_left` icons already
/// occupy the left side). The right side keeps `ceil(total/2)` icons
/// when the room allows it, bounded by `right_cap`; the overflow —
/// at most `left_cap` — parks left.
fn band_spill_from(n_left: usize, n_right: usize, right_cap: usize, left_cap: usize) -> usize {
    let right_target = ((n_left + n_right + 1) / 2).min(right_cap).min(n_right);
    n_right - (n_right - right_target).min(left_cap)
}

/// Where the console art is extracted: the data root, or a per-process
/// temp folder under tests (any test building an `EmuView` extracts the
/// art, and tests must never write into the user's data).
fn art_root() -> Option<PathBuf> {
    #[cfg(test)]
    {
        let d = std::env::temp_dir().join(format!("aes_test_art_{}", std::process::id()));
        Some(d)
    }
    #[cfg(not(test))]
    {
        settings::data_root()
    }
}

fn extract_art() -> Option<PathBuf> {
    let dir = art_root()?.join("Assets").join("Consoles");
    std::fs::create_dir_all(&dir).ok()?;
    for (name, bytes) in ART {
        let path = dir.join(format!("{name}.png"));
        let stale = std::fs::metadata(&path)
            .map(|m| m.len() != bytes.len() as u64)
            .unwrap_or(true);
        if stale {
            let _ = std::fs::write(&path, bytes);
        }
    }
    Some(dir)
}

/// A running settings-card download. `cores` marks a Libretro core
/// pack (the `done` result is a summary and the section's core list
/// refreshes); `None` means a handler-exe install (the result is a
/// path written to `emulators[handler]`).
pub struct DlJob {
    /// `spec.handler` — the `cfg.emulators` key for exe installs and
    /// the `installed_hint` key to invalidate.
    pub handler: &'static str,
    /// `spec.name` — the display name for the "installed" line.
    pub name: &'static str,
    /// Libretro core-pack section, when this is a core download.
    pub cores: Option<libretro::Section>,
    /// The shared progress handle the worker thread updates.
    pub shared: emu_dl::Shared,
}

/// Per-view state for Emulation.
pub struct EmuView {
    /// The console-section strip — Lacrima's EmulationListView shares
    /// the album-row control, so does ours.
    pub row: album_row::AlbumRow,
    /// Section tiles: one synthesized `Album` per console; `dir` is a
    /// synthetic `emu:` key and `covers` the extracted console art.
    pub sections: Vec<library::Album>,
    /// Section-strip visibility — Lacrima's IsAlbumListCollapsed
    /// (session-only, not persisted).
    pub list_open: bool,
    /// The item search pill (RomSearch) — filtering lands with items.
    pub search: search_pill::SearchPill,
    /// The selected section index — drives the item-area header.
    pub active: Option<usize>,
    /// Settings tab: which console cards are expanded (IsExpanded —
    /// session-only like Lacrima's view-model state).
    pub expanded: HashSet<String>,
    /// The item list — the same `Carousel` the audio view drives
    /// (carousel default, cover-layout modes, search filter,
    /// hold-to-lift reorder), in ROM mode (Add Roms / Scan Folder /
    /// Remove / Clear Section menus).
    pub cards: carousel::Carousel,
    /// Games of the active section — the persisted list the cards
    /// view renders; `sections[active].tracks` mirrors it.
    pub items: Vec<PathBuf>,
    /// Which section key `items` belongs to.
    pub loaded_key: Option<String>,
    /// In-flight metadata/cover resolver for the loaded section —
    /// titles + downloaded covers stream back as they resolve.
    /// In-flight cover/title resolvers — each paired with a cancel
    /// flag so Clear Section Cache can stop the workers' sidecar
    /// writes, not just drop their results (Lacrima's
    /// CancelAllAlbumCoverScans).
    pub meta_rxs: Vec<(
        mpsc::Receiver<emu_meta::RomInfo>,
        std::sync::Arc<std::sync::atomic::AtomicBool>,
    )>,
    /// Card-menu/Delete-key removals waiting on the shared delete
    /// confirmation (main.rs routes these through the dialog).
    pub pending_delete: Option<Vec<PathBuf>>,
    /// Running emulator session (Xenia launch + WGC capture).
    pub session: Option<Session>,
    /// IsEmulatorViewportDismissed — the user switched back to the
    /// card list while the game keeps running underneath.
    pub viewport_dismissed: bool,
    /// Lacrima's IsFullscreen — the game fills the whole SCREEN: the
    /// app window goes to real OS fullscreen and every piece of
    /// chrome (band, strip, search, cards) hides. Esc/double-click
    /// exits and restores the previous windowed state.
    pub game_fs: bool,
    /// Whether WE put the window into fullscreen for `game_fs` —
    /// leaving restores the prior windowed state only in that case.
    fs_drove: bool,
    /// The Fullscreen(true) request actually landed (win_fs observed
    /// true) — distinguishes "in flight" from "user exited".
    fs_seen: bool,
    /// Maximized flag captured on entry — restored on exit.
    fs_prev_max: bool,
    /// The OS cursor is hidden while the capture owns the screen.
    cursor_hidden: bool,
    /// Presentation-rect tween state — `pres_anim` tweens from
    /// `pres_from` toward the live target over a fixed duration, but
    /// ONLY when `pres_fs` observes a fullscreen transition; any
    /// other target motion (the strip's eased slide, resizes) is
    /// followed 1:1 so a frame hitch can't be misread as a retarget.
    pres_anim: Rect,
    pres_from: Rect,
    pres_t: f32,
    pres_fs: bool,
    /// Aspect-fit ↔ aspect-fill blend — a fixed 0.55s cubic tween
    /// (same profile/duration as the strip slide) so every moving
    /// part shares one choreography instead of fighting.
    crop_t: f32,
    crop_from: f32,
    crop_target: f32,
    crop_prog: f32,
    /// Debug: records the capture rect trajectory while the strip
    /// slide or fs tween runs → %LOCALAPPDATA%\AES_Oxide\motion.log
    motion_log: Option<std::fs::File>,
    motion_t0: std::time::Instant,
    /// CapturePresentationOpacity — eased 0..1 fade of the opaque
    /// session layer over the carousel (0.3s like Lacrima's
    /// DoubleTransition).
    pub cap_t: f32,
    /// When the section tiles' cover stacks refresh next after covers
    /// landed (`drain_meta`, throttled to `SECTION_COVER_EVERY`).
    section_covers_due: Option<std::time::Instant>,
    /// egui texture captured frames upload into.
    pub frame_tex: Option<egui::TextureHandle>,
    /// The producer's display-aspect hint for the current frame
    /// (`FrameSlot::aspect`) — 0.0 = square pixels. Read by the fit
    /// and the fill/fit threshold so non-square-pixel cores (PSX
    /// native modes → 4:3) present stretched-to-shape, not cropped
    /// or window-boxed at pixel aspect.
    frame_aspect: f32,
    /// Back-cover letterbox fill (EmulationUseBackCoverLetterboxFill):
    /// the game whose "Back Cover" `.meta` payload `letterbox_tex`
    /// holds — kept through the fade-out after the session ends.
    letterbox_key: Option<PathBuf>,
    letterbox_tex: Option<egui::TextureHandle>,
    /// Last frame seq uploaded into `frame_tex`.
    pub frame_seq: u64,
    /// Persistent frame staging buffer — swapped with the capture
    /// slot so neither side allocates per frame.
    frame_buf: Vec<u8>,
    /// One-line notice for the item area (launch errors, hints).
    pub notice: Option<String>,
    /// In-flight emulator downloads (handler install or Libretro
    /// core pack), keyed by the OWNING card's section ("GBA") — the
    /// progress bar renders only there and its button disables only
    /// there; other cards can still start their own downloads. A
    /// finished job is released by whichever card renders first —
    /// the job carries the handler/name/section so the result lands
    /// in the right slot regardless.
    pub dl: HashMap<String, DlJob>,
    /// Last download result line per card (owner key → message).
    pub dl_msg: HashMap<String, String>,
    /// Cached `spec.installed_exe` results per handler — the
    /// resolvers walk the whole managed install (RetroArch alone is
    /// ~10k files) and this ran once per expanded card per frame,
    /// which is what made the settings tab crawl during/after a
    /// download.
    installed_hint: HashMap<String, (std::time::Instant, Option<PathBuf>)>,
    /// Cached Libretro core list per section — catalog read +
    /// per-core file stats, refreshed at most once a second instead
    /// of every frame. A single-slot cache thrashed between expanded
    /// RetroArch cards (each frame: key mismatch → filesystem scan).
    cores_hint: HashMap<String, (std::time::Instant, Vec<libretro::CoreInfo>)>,
    /// The PSX BIOS selector's choices (label, value), rescanned every
    /// ~1.5 s — folder scans per frame would stall the settings card.
    bios_hint: Option<(std::time::Instant, Vec<(String, String)>)>,
    /// Whether the 32X boot ROMs are in their folder (the AruanGEN 32X
    /// row's "Real BIOS" choice), re-checked every ~1.5 s.
    mars_bios_hint: Option<(std::time::Instant, bool)>,
    /// The ROM metadata editor overlay (EmulationMetadataOverlay).
    pub editor: rom_editor::RomEditor,
    /// Xenia per-game Patches overlay (XeniaPatchesOverlay).
    pub patches: xenia_overlay::PatchesOverlay,
    /// Xenia per-game Custom Config overlay (XeniaCustomConfigOverlay).
    pub cfg_ov: xenia_overlay::ConfigOverlay,
    /// RPCS3 per-game Patches overlay (Rpcs3PatchesOverlay).
    pub rpcs3_patches: rpcs3_overlay::Rpcs3PatchesOverlay,
    /// shadPS4 per-game Patches overlay (ShadPs4PatchesOverlay).
    pub shad_patches: shadps4_overlay::ShadPs4PatchesOverlay,
    /// shadPS4 per-game Cheats overlay (ShadPs4CheatsOverlay).
    pub shad_cheats: shadps4_overlay::ShadPs4CheatsOverlay,
    /// Cemu per-game Graphic Packs overlay (CemuGraphicPacksOverlay).
    pub cemu_packs: cemu_overlay::CemuGraphicPacksOverlay,
    /// Xenia profile-creation prompt — opens when the X360 section is
    /// entered and no profile exists under the Xenia content dir.
    pub prof_prompt: xenia_overlay::ProfilePrompt,
    /// Set by open_section when the prompt should fire once `view()`
    /// runs (open needs a Context for the fade seed).
    prof_want: bool,
    /// Section-entry update check — spawned the first time a section
    /// with a managed handler is entered (section key + shared
    /// result), polled in `view()`.
    upd_check: Option<(String, emu_dl::VerShared)>,
    /// Handler ids already checked this run — one check per handler
    /// so the shared RetroArch/Dolphin installs don't prompt from
    /// every backed section or spawn duplicate downloads.
    upd_checked: HashSet<String>,
    /// Sections whose update prompt was skipped — the band shows an
    /// update icon while one is active so it stays reachable. Maps
    /// the section key to the subtitle its prompt showed.
    upd_skipped: HashMap<String, String>,
    /// The "update available" prompt — same confirm dialog the
    /// fullscreen-exit and delete prompts use.
    upd_open: bool,
    /// Painted fade (trails `upd_open`) + focused button — mirrors
    /// main.rs's FsExitPrompt fields.
    upd_vis: f32,
    upd_sel: usize,
    /// Dialog text for the open prompt — the section key it belongs
    /// to, "installed → latest" for the subtitle.
    upd_key: String,
    upd_subtitle: String,
    /// The running update job — `Some` turns the prompt into its
    /// progress/status view until the worker reports done.
    upd_job: Option<emu_dl::Shared>,
    /// Launch pipeline — config prep + Session::start run on a
    /// worker; the result lands here (Lacrima's LaunchEmulatorAsync
    /// Task.Run shape so template downloads never stall the UI).
    pub launch_rx: Option<mpsc::Receiver<Result<Session, String>>>,
    /// ScanFolder — the directory walk runs on a worker (big trees
    /// stall the UI otherwise); found ROMs land here.
    pub scan_rx: Option<mpsc::Receiver<Vec<PathBuf>>>,
    /// Set when `cfg.emulators`/`cfg.games`/`cfg.section_order`/
    /// `cfg.default_handlers` changed — main persists.
    pub settings_dirty: bool,
    /// Capture render-options panel open (Lacrima's
    /// RenderOptionsOverlay) — right-side slide panel.
    pub render_open: bool,
    /// The 3DS stylus press began over the free touch screen
    /// (`input_gate::held_gesture`).
    stylus_armed: bool,
    /// The loaded section's live render options — written through to
    /// `cfg.render` and pushed into the session's RenderShared.
    pub render: settings::RenderOpts,
    /// Set when `render` changed so view() writes it into cfg.
    render_dirty: bool,
    /// Extracted handler-exe icon for the setup button — keyed by
    /// the resolved exe path so a handler switch reloads it.
    handler_icon_key: Option<String>,
    handler_icon: Option<egui::TextureHandle>,
    /// Resolved handler exe for the setup button — cached on the
    /// "handler|configured-path" pair so the band doesn't stat the
    /// filesystem every frame.
    setup_exe_key: String,
    setup_exe: Option<PathBuf>,
    /// Stats-overlay + pillarbox state — the same bundle the
    /// Re/Decomp capture draw uses (`CapFx`).
    fx: CapFx,
    /// Extracted console-art dir — the strip tiles' fallback cover.
    art_dir: Option<PathBuf>,
    /// Last-seen `use_first_item_cover` — a settings flip re-themes
    /// every section tile (first ROM cover ⇄ console art).
    prev_first_cover: bool,
    /// GPU capture-shader pipelines (Lacrima's Shader file ComboBox)
    /// — `None` when the egui backend isn't wgpu.
    pub cap_shader: Option<crate::emulation::cap_shader::CaptureShader>,
    /// The imported zero-copy ring — frames are sampled straight from
    /// the D3D11 shared textures (Lacrima's GPU interop); `None` puts
    /// us on the CPU-mirror path (same as Lacrima's fallback).
    gpu_cap: Option<crate::emulation::cap_shader::ImportedRing>,
    /// Embedded-PSX host-GPU backend: replays the core's recorded op
    /// stream into a scaled render target (`psx_gpu`). Recreated when
    /// the requested internal scale changes; `psx_frame` is the last
    /// published op batch (kept for repaints + pause).
    psx_hw: Option<Arc<Mutex<psx_gpu::HwRenderer>>>,
    psx_frame: Option<Arc<psx_gpu::HwFrame>>,
    /// Generation whose import already failed — don't retry every
    /// frame; a new generation (size change) gets a fresh attempt.
    gpu_failed_gen: u64,
    /// Why the last import failed — surfaced in the stats overlay
    /// ("CPU capture (…)") instead of silently falling back.
    gpu_err: Option<String>,
    /// Last CPU frame-slot seq consumed — separate from `frame_seq`,
    /// which tracks the GPU ring on the zero-copy path.
    slot_seq: u64,
    /// "Reboot" context-menu request — relaunches the running game at
    /// the view level where `cfg` is in scope.
    reboot: bool,
    /// A UI close request (power button, "Close Emulator" menu item)
    /// parked for the caller — it owns the confirm prompt that guards
    /// every session stop.
    close_req: bool,
    /// Lacrima's `_pendingEmulatorLaunchRequest` — a double-click on
    /// another game while a session runs stores the request here and
    /// closes the running emulator; it fires once the old session is
    /// fully gone (TryLaunchPendingEmulatorRequest).
    pending_launch: Option<PathBuf>,
    /// An in-flight embedded-core launch (AruanCPSX / AruanNEX) that came
    /// from the section's
    /// implicit default — if the core refuses the set, the same game
    /// relaunches through RetroArch instead of showing the error.
    embedded_fallback: Option<PathBuf>,
    /// Input tunnel — pointer/keys over the capture forward to the
    /// hidden emulator window via PostMessage so its own UI (Xenia's
    /// sign-in prompts etc.) is reachable. Session-only; Esc or the
    /// band button releases it.
    pub input_tun: bool,
    /// The live frame mapping the tunnel needs — `(dest, uv)` —
    /// refreshed every frame the session draw path computes them.
    tun_map: Option<(Rect, Rect)>,
    /// The client rect's sub-rect inside the captured frame (window
    /// chrome correction) — cached so the end-of-session fade keeps
    /// the same crop after the session drops.
    client_uv: Option<Rect>,
    /// Held mouse-button mask (MK_* bits on Windows, BTN_* bits off
    /// it) + tracked modifier state so tunneled events carry correct
    /// key flags.
    tun_buttons: u8,
    tun_mods: u8,
    /// Diagnostics — forwarded-event count + last post result, shown
    /// in the stats overlay so tunnel issues are visible instead of
    /// silently dead.
    pub tun_sent: u32,
    pub tun_dbg: Option<String>,
    /// Transient gamepad hot-plug note — (text, timestamp); drawn
    /// bottom-left with a hold + brief fade like the tunnel badge.
    pad_note: Option<(String, std::time::Instant)>,
}

impl EmuView {
    /// Fresh capture for a newly started session: the old ring, seqs,
    /// last frame and the embedded-PSX renderer all belong to the dead
    /// session. The renderer especially — it persisted across games
    /// (only a scale change rebuilt it), so a new game scanned out the
    /// previous game's last frame until its own boot drew over it, and
    /// its VRAM texture kept the old game's textures/palettes (never
    /// re-seeded: `vram_uploaded` stayed set).
    fn reset_session_frames(&mut self) {
        self.gpu_cap = None;
        self.gpu_failed_gen = 0;
        self.gpu_err = None;
        self.slot_seq = 0;
        self.frame_seq = 0;
        self.frame_aspect = 0.0;
        self.psx_frame = None;
        self.psx_hw = None;
        self.frame_tex = None;
        self.frame_buf = Vec::new();
    }

    pub fn new() -> Self {
        let art_dir = extract_art();
        let sections = CONSOLES
            .iter()
            .map(|(key, title, art)| library::Album {
                title: (*title).to_string(),
                dir: PathBuf::from(format!("emu:{key}")),
                tracks: Vec::new(),
                covers: if art.is_empty() {
                    Vec::new()
                } else {
                    art_dir
                        .as_ref()
                        .map(|d| vec![library::CoverSrc::File(d.join(format!("{art}.png")))])
                        .unwrap_or_default()
                },
                url_count: 0,
                added: Vec::new(),
            })
            .collect();
        Self {
            row: album_row::AlbumRow::new(),
            sections,
            list_open: true,
            search: search_pill::SearchPill::default(),
            active: None,
            expanded: HashSet::new(),
            cards: {
                let mut c = carousel::Carousel::new();
                c.rom_mode = true;
                c
            },
            items: Vec::new(),
            loaded_key: None,
            meta_rxs: Vec::new(),
            pending_delete: None,
            session: None,
            viewport_dismissed: false,
            game_fs: false,
            fs_drove: false,
            fs_seen: false,
            fs_prev_max: false,
            cursor_hidden: false,
            pres_anim: Rect::NOTHING,
            pres_from: Rect::NOTHING,
            pres_t: 1.0,
            pres_fs: false,
            crop_t: 0.0,
            crop_from: 0.0,
            crop_target: 0.0,
            crop_prog: 1.0,
            motion_log: None,
            motion_t0: std::time::Instant::now(),
            cap_t: 0.0,
            section_covers_due: None,
            frame_tex: None,
            frame_aspect: 0.0,
            letterbox_key: None,
            letterbox_tex: None,
            frame_seq: 0,
            frame_buf: Vec::new(),
            notice: None,
            dl: HashMap::new(),
            dl_msg: HashMap::new(),
            installed_hint: HashMap::new(),
            cores_hint: HashMap::new(),
            bios_hint: None,
            mars_bios_hint: None,
            editor: rom_editor::RomEditor::new(),
            patches: xenia_overlay::PatchesOverlay::new(),
            cfg_ov: xenia_overlay::ConfigOverlay::new(),
            rpcs3_patches: rpcs3_overlay::Rpcs3PatchesOverlay::new(),
            shad_patches: shadps4_overlay::ShadPs4PatchesOverlay::new(),
            shad_cheats: shadps4_overlay::ShadPs4CheatsOverlay::new(),
            cemu_packs: cemu_overlay::CemuGraphicPacksOverlay::new(),
            prof_prompt: xenia_overlay::ProfilePrompt::new(),
            prof_want: false,
            upd_check: None,
            upd_checked: HashSet::new(),
            upd_skipped: HashMap::new(),
            upd_open: false,
            upd_vis: 0.0,
            upd_sel: 0,
            upd_key: String::new(),
            upd_subtitle: String::new(),
            upd_job: None,
            launch_rx: None,
            scan_rx: None,
            settings_dirty: false,
            render_open: false,
            stylus_armed: false,
            render: settings::RenderOpts::default(),
            render_dirty: false,
            handler_icon_key: None,
            handler_icon: None,
            setup_exe_key: String::new(),
            setup_exe: None,
            fx: CapFx::default(),
            art_dir,
            prev_first_cover: false,
            cap_shader: None,
            gpu_cap: None,
            psx_hw: None,
            psx_frame: None,
            gpu_failed_gen: 0,
            gpu_err: None,
            slot_seq: 0,
            reboot: false,
            close_req: false,
            pending_launch: None,
            embedded_fallback: None,
            input_tun: false,
            tun_map: None,
            client_uv: None,
            tun_buttons: 0,
            tun_mods: 0,
            tun_sent: 0,
            tun_dbg: None,
            pad_note: None,
        }
    }

    /// Lacrima's EmulationUseFirstItemCover — when on, a section tile
    /// wears its first ROM's box art (console art when that ROM has no
    /// cover yet); when off, tiles always show console art.
    pub fn refresh_section_covers(&mut self, cfg: &settings::Emulation) {
        let art_dir = self.art_dir.clone();
        for sec in &mut self.sections {
            let key = section_key(sec);
            let want = section_cover_stack(
                &sec.tracks,
                cfg.use_first_item_cover,
                console_art(art_dir.as_deref(), &key),
                &|p| rom_cover(p),
            );
            if sec.covers != want {
                sec.covers = want;
            }
        }
    }

    /// Load persisted game lists into the section tiles and apply
    /// the saved strip order (called once at startup — the strip
    /// counts read `tracks.len()`).
    pub fn seed_games(&mut self, cfg: &settings::Emulation) {
        for sec in &mut self.sections {
            sec.tracks = cfg
                .games
                .get(&section_key(sec))
                .map(|g| g.iter().map(PathBuf::from).collect())
                .unwrap_or_default();
        }
        // Lacrima's "AlbumOrder": saved drag order first; sections the
        // save doesn't know slot in after their catalog predecessor.
        self.sections
            .sort_by_key(|s| section_sort_key(&section_key(s), &cfg.section_order));
        self.refresh_section_covers(cfg);
    }

    /// Persist the active section's game list back into settings and
    /// the section tile; marks `settings_dirty`.
    fn sync_games(&mut self, cfg: &mut settings::Emulation) {
        if let Some(key) = self.loaded_key.clone() {
            let list: Vec<String> = self
                .items
                .iter()
                .map(|p| p.to_string_lossy().into_owned())
                .collect();
            cfg.games.insert(key.clone(), list);
            if let Some(sec) = self.sections.iter_mut().find(|s| section_key(s) == key) {
                sec.tracks = self.items.clone();
            }
            self.settings_dirty = true;
        }
        self.refresh_section_covers(cfg);
    }

    /// The active section's console art — the cards' fallback cover
    /// (always console art even when tiles wear the first-ROM cover).
    fn fallback_cover(&self) -> Option<library::CoverSrc> {
        let key = self
            .active
            .and_then(|i| self.sections.get(i))
            .map(|s| section_key(s))?;
        console_art(self.art_dir.as_deref(), &key)
            .into_iter()
            .next()
    }

    /// Select + load a section — the shared body of the strip's
    /// double-click and keyboard Enter paths. Switching sections while
    /// a game is being captured means the user wants the list: the
    /// presentation is dismissed so the newly opened section shows
    /// (the game keeps running underneath — same side effects as the
    /// band's viewport toggle).
    pub fn activate_section(&mut self, i: usize, cfg: &settings::Emulation) {
        let switching = self.active != Some(i);
        self.active = Some(i);
        self.open_section(i, cfg);
        if switching && self.session.is_some() && !self.viewport_dismissed {
            self.dismiss_viewport();
        }
    }

    /// Dismiss the capture viewport — the ⇄ band button's hide
    /// half: the card list comes back, so fullscreen capture and
    /// the input tunnel no longer have anything to drive.
    pub fn dismiss_viewport(&mut self) {
        self.viewport_dismissed = true;
        self.game_fs = false;
        self.input_tun = false;
    }

    /// The band's ⇄ switch — capture ↔ card list, shared by the
    /// band button and Ctrl+S.
    pub fn toggle_viewport(&mut self) {
        if self.viewport_dismissed {
            self.viewport_dismissed = false;
        } else {
            self.dismiss_viewport();
        }
    }

    /// Capture fullscreen — the capture's double-click, the session
    /// context-menu "Fullscreen" entry and Ctrl+E all share this.
    /// Entering also un-dismisses the viewport: `game_fs` alone is a
    /// no-op while the capture isn't on screen, and asking for
    /// fullscreen is itself the request to be there.
    pub fn toggle_fullscreen(&mut self) {
        self.game_fs = !self.game_fs;
        if self.game_fs {
            self.viewport_dismissed = false;
        }
    }

    /// The input-tunnel toggle — the band's pointer icon and Ctrl+M:
    /// while lit, clicks/keys over the capture PostMessage into the
    /// emulator's hidden window. A no-op for the embedded core — it
    /// has no window to tunnel into (its pad reads egui key state
    /// directly), so the flag only ever clears there.
    pub fn toggle_input_tunnel(&mut self) {
        if matches!(self.session, Some(Session::Psx(_) | Session::Cps(_) | Session::Nes(_) | Session::Snes(_) | Session::Gba(_) | Session::Md(_) | Session::N3ds(_) | Session::N64(_))) {
            self.input_tun = false;
            return;
        }
        self.input_tun = !self.input_tun;
        if self.input_tun {
            if let Some(s) = &self.session {
                s.send_activation();
            }
        }
    }

    /// Play a card by path — the carousel's `Action::Play` routing
    /// as a method so keyboard Enter shares it: the running game
    /// just un-dismisses the viewport, a different game queues
    /// behind the running session's close, no session launches
    /// straight away.
    pub fn play_card(&mut self, game: &Path, cfg: &settings::Emulation) {
        let running_same = self.session.as_ref().is_some_and(|s| s.game() == game);
        match play_route(self.session.is_some(), running_same) {
            PlayRoute::UnDismiss => self.viewport_dismissed = false,
            PlayRoute::QueuePending => {
                self.pending_launch = Some(game.to_path_buf());
                self.stop_session();
            }
            PlayRoute::Launch => self.launch(cfg, game),
        }
    }

    /// Load a section's persisted games into the card view and spawn
    /// the metadata/cover resolver (idempotent on re-select).
    pub fn open_section(&mut self, i: usize, cfg: &settings::Emulation) {
        let key = section_key(&self.sections[i]);
        if self.loaded_key.as_deref() == Some(key.as_str()) {
            return;
        }
        self.loaded_key = Some(key.clone());
        // Xenia can't show its own "create a profile" dialog through
        // the hidden capture window — if no profile exists on disk,
        // surface our own prompt once per section entry. (Computed
        // before `key` moves into the resolver below.)
        self.prof_want = key == XENIA_SECTION
            && self.active_handler(cfg).as_deref() == Some(XENIA_HANDLER)
            && !self.prof_prompt.is_open()
            && xenia_storage(cfg).is_some_and(|r| xenia_profile::find_xuids(&r).is_empty());
        // First entry this run: with the section's handler installed,
        // check for an upstream update in the background — `view()`
        // opens the prompt if the versions differ. Keyed by handler
        // (RetroArch covers nine sections, Dolphin two) so a shared
        // install only prompts once and can't queue parallel
        // downloads of itself; skipped while a check is in flight so
        // its result can't be silently overwritten.
        if self.upd_check.is_none() {
            if let Some(spec) = handler_spec(&key) {
                let installed = cfg
                    .emulators
                    .get(spec.handler)
                    .is_some_and(|p| !p.trim().is_empty())
                    || (spec.installed_exe)().is_some();
                if installed && self.upd_checked.insert(spec.handler.to_string()) {
                    self.upd_check =
                        Some((key.clone(), emu_dl::update_check(spec.handler)));
                }
            }
        }
        // Per-section render options (Lacrima's SectionSettings) —
        // the panel edits this live copy.
        self.render = section_render(cfg, &key);
        self.items = cfg
            .games
            .get(&key)
            .map(|g| g.iter().map(PathBuf::from).collect())
            .unwrap_or_default();
        self.sections[i].tracks = self.items.clone();
        self.cards.open_roms(
            &self.sections[i],
            &rom_cover,
            console_art(self.art_dir.as_deref(), &key)
                .into_iter()
                .next(),
        );
        let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        self.meta_rxs.push((
            emu_meta::spawn_resolver(
                key,
                self.sections[i].title.clone(),
                self.items.clone(),
                cancel.clone(),
            ),
            cancel,
        ));
        self.refresh_section_covers(cfg);
        self.notice = None;
    }

    /// Resolved titles + fetched covers from the worker — applied to
    /// the card items as they stream in.
    fn drain_meta(&mut self, cfg: &settings::Emulation, ctx: &egui::Context) {
        let mut i = 0;
        let mut covers_landed = false;
        while i < self.meta_rxs.len() {
            let mut closed = false;
            loop {
                match self.meta_rxs[i].0.try_recv() {
                    Ok(info) => {
                        if let Some(title) = info.title {
                            self.cards.apply_info(
                                &info.path,
                                &library::TrackInfo {
                                    title,
                                    artist: String::new(),
                                    album: String::new(),
                                    number: None,
                                    cover_url: None,
                                    duration: None,
                                },
                            );
                        }
                        if let Some(cov) = info.cover {
                            let src = library::CoverSrc::File(cov);
                            // A re-fetched old auto cover: same sidecar
                            // path, new bytes — drop the decoded texture.
                            if info.cover_replaced {
                                self.row.invalidate_cover(&src);
                            }
                            // The card's previous cover stays up until
                            // the new one has decoded (no flicker).
                            if let Some(old) = self.cards.cover_of(&info.path) {
                                self.row.stand_in(&src, old);
                            }
                            self.cards.set_cover(&info.path, src);
                            covers_landed = true;
                        }
                    }
                    Err(mpsc::TryRecvError::Empty) => break,
                    Err(mpsc::TryRecvError::Disconnected) => {
                        closed = true;
                        break;
                    }
                }
            }
            if closed {
                self.meta_rxs.remove(i);
            } else {
                i += 1;
            }
        }
        // A landed cover may be a section tile's new face. The refresh
        // stats files, so a stream of landing covers runs it at most
        // every `SECTION_COVER_EVERY` instead of every frame.
        if covers_landed && self.section_covers_due.is_none() {
            self.section_covers_due = Some(std::time::Instant::now() + SECTION_COVER_EVERY);
        }
        if let Some(due) = self.section_covers_due {
            let now = std::time::Instant::now();
            if now >= due {
                self.section_covers_due = None;
                self.refresh_section_covers(cfg);
            } else {
                ctx.request_repaint_after(due - now);
            }
        }
        // Resolvers still in flight — keep repainting so results
        // land without waiting on input events.
        if !self.meta_rxs.is_empty() {
            ctx.request_repaint();
        }
        clear_finished_refetch(&mut self.notice, self.meta_rxs.is_empty());
    }

    /// Add rom paths to the active section (deduped through the card
    /// view so order/selection stay consistent), then persist.
    pub fn add_games(&mut self, cfg: &mut settings::Emulation, paths: Vec<PathBuf>) {
        let fallback = self.fallback_cover();
        let mut added = Vec::new();
        for p in paths {
            if self.cards.add_rom(p.clone(), &rom_cover, &fallback) {
                self.items.push(p.clone());
                added.push(p);
            }
        }
        if !added.is_empty() {
            let key = self.loaded_key.clone().unwrap_or_default();
            let platform = self
                .sections
                .iter()
                .find(|c| section_key(c) == key)
                .map(|c| c.title.clone())
                .unwrap_or_else(|| key.clone());
            let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            self.meta_rxs.push((
                emu_meta::spawn_resolver(key, platform, added, cancel.clone()),
                cancel,
            ));
            self.sync_games(cfg);
        }
    }

    /// Item-order mirror after a card drag-reorder landed.
    pub fn sync_order(&mut self, cfg: &mut settings::Emulation) {
        self.items = self.cards.file_items();
        self.sync_games(cfg);
    }

    pub fn remove_games(&mut self, cfg: &mut settings::Emulation, paths: &[PathBuf]) {
        self.cards.remove_many(paths);
        self.items = self.cards.file_items();
        self.sync_games(cfg);
    }

    pub fn clear_games(&mut self, cfg: &mut settings::Emulation) {
        self.cards.clear_items();
        self.items.clear();
        self.sync_games(cfg);
    }

    /// ClearAlbumCache — delete the fetch sidecars (`.img` cover +
    /// `.title` name) for every loaded rom, reset the cards to their
    /// fallback art, and re-run the resolver so titles/covers rebuild
    /// from scratch (Lacrima's ClearAlbumCacheCommand). User data —
    /// the `.meta` doc + editor images — is preserved.
    pub fn clear_section_cache(&mut self) {
        let Some(key) = self.loaded_key.clone() else {
            return;
        };
        if self.items.is_empty() {
            return;
        }
        // Stale in-flight results would re-apply covers we just
        // deleted — drop the receivers AND cancel the workers so their
        // sidecar writes can't race the fresh refetch (Lacrima's
        // CancelAllAlbumCoverScans).
        for (_, c) in &self.meta_rxs {
            c.store(true, Ordering::Relaxed);
        }
        self.meta_rxs.clear();
        for p in &self.items {
            emu_meta::clear_cache(p);
        }
        if let Some(i) = self.sections.iter().position(|c| section_key(c) == key) {
            // Reload with no cached covers — cards show the fallback
            // art until the resolver streams fresh results in.
            self.cards.open_roms(
                &self.sections[i],
                &rom_cover,
                console_art(self.art_dir.as_deref(), &key)
                    .into_iter()
                    .next(),
            );
        }
        let platform = self
            .sections
            .iter()
            .find(|c| section_key(c) == key)
            .map(|c| c.title.clone())
            .unwrap_or_else(|| key.clone());
        let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        self.meta_rxs.push((
            emu_meta::spawn_resolver(key, platform, self.items.clone(), cancel.clone()),
            cancel,
        ));
        self.notice = Some(REFETCH_NOTICE.into());
    }

    /// The handler id that launches the loaded section — Lacrima's
    /// `SelectedHandlerId` (the section's default handler), falling
    /// back to the one wired handler for X360.
    pub fn active_handler(&self, cfg: &settings::Emulation) -> Option<String> {
        let key = self.loaded_key.as_deref()?;
        if let Some(h) = cfg.default_handlers.get(key) {
            return Some(h.clone());
        }
        fallback_handler(key).map(str::to_string)
    }

    /// Resolve the section handler's executable — the configured
    /// path when it exists, else the managed install. Shared by
    /// game launches and the handler-setup button. The result is
    /// cached on the handler-id + configured-path pair (Lacrima's
    /// `CanLaunchCurrentSectionHandlerSetup` re-query shape).
    fn setup_exe(&mut self, cfg: &settings::Emulation) -> Option<PathBuf> {
        let handler = self.active_handler(cfg)?;
        self.handler_exe(cfg, handler)
    }

    /// `setup_exe` for an explicit handler id (the launch path may
    /// run a handler other than the section default — the AruanCPSX
    /// → RetroArch fallback).
    fn handler_exe(&mut self, cfg: &settings::Emulation, handler: String) -> Option<PathBuf> {
        // A built-in core's "path" is its firmware (the PSX BIOS) — it
        // existed, so it used to resolve as the setup "exe": no icon,
        // and a click tried to launch the BIOS file.
        if is_builtin_handler(&handler) {
            return None;
        }
        let configured = cfg.emulators.get(&handler).cloned().unwrap_or_default();
        let key = format!("{handler}|{configured}");
        if key != self.setup_exe_key {
            self.setup_exe_key = key;
            let valid = |p: &str| !p.trim().is_empty() && Path::new(p.trim()).exists();
            self.setup_exe = if valid(&configured) {
                Some(PathBuf::from(configured.trim()))
            } else {
                match handler.as_str() {
                    XENIA_HANDLER => emu_dl::xenia_exe(),
                    FLYCAST_HANDLER => emu_dl::flycast_exe(),
                    XEMU_HANDLER => emu_dl::xemu_exe(),
                    RPCS3_HANDLER => emu_dl::rpcs3_exe(),
                    SHADPS4_HANDLER => emu_dl::shadps4_exe(),
                    DUCKSTATION_HANDLER => emu_dl::duckstation_exe(),
                    PCSX2_HANDLER => emu_dl::pcsx2_exe(),
                    DOLPHIN_HANDLER => emu_dl::dolphin_exe(),
                    CEMU_HANDLER => emu_dl::cemu_exe(),
                    EDEN_HANDLER => emu_dl::eden_exe(),
                    RETROARCH_HANDLER => emu_dl::retroarch_exe(),
                    // Built-in cores — there's no executable at all.
                    ARUANPSX_HANDLER | ARUANCPSX_HANDLER | ARUANNEX_HANDLER | ARUANGEN_HANDLER => None,
                    _ => None,
                }
            };
        }
        self.setup_exe.clone()
    }

    /// Launch `game` through the section's default handler — resolves
    /// the render window, hides it, and starts WGC capture on a
    /// worker thread.
    pub fn launch(&mut self, cfg: &settings::Emulation, game: &Path) {
        let handler = self.active_handler(cfg);
        self.launch_with(cfg, game, handler);
    }

    /// An embedded core refused the game on its worker after the session
    /// was already up: unpinned, the launch goes on to RetroArch (what
    /// the core can't run is RetroArch's); pinned, the core's error shows.
    fn load_failed(&mut self, cfg: &settings::Emulation, e: String) {
        xenia::session_log(&format!("launch failed: {e}"));
        match self.embedded_fallback.take() {
            Some(game) => self.launch_with(cfg, &game, Some(RETROARCH_HANDLER.to_string())),
            None => self.notice = Some(e),
        }
    }

    /// `launch` with an explicit handler — the AruanCPSX→RetroArch
    /// fallback relaunches through here.
    fn launch_with(&mut self, cfg: &settings::Emulation, game: &Path, handler: Option<String>) {
        self.notice = None;
        self.embedded_fallback = None;
        xenia::session_log(&format!(
            "launch request game={} handler={handler:?}",
            game.display()
        ));
        // Embedded AruanCPSX / AruanNEX / AruanGEN — no exe, no firmware.
        // Unpinned (the section's fallback default), a game the core
        // can't run goes to RetroArch.
        if matches!(handler.as_deref(), Some(ARUANCPSX_HANDLER | ARUANNEX_HANDLER | ARUANGEN_HANDLER)) {
            let nes = handler.as_deref() == Some(ARUANNEX_HANDLER);
            let md = handler.as_deref() == Some(ARUANGEN_HANDLER);
            // AruanGEN: the 32X section runs the Mega Drive + 32X.
            let mars = md && self.loaded_key.as_deref() == Some(SEGA32X_SECTION);
            let mars_bios = cfg.sega32x_real_bios;
            // One handler, two consoles: the section picks the core.
            let snes = nes && self.loaded_key.as_deref() == Some(SNES_SECTION);
            let n64 = nes && self.loaded_key.as_deref() == Some(N64_SECTION);
            let gba = nes && self.loaded_key.as_deref() == Some(GBA_SECTION);
            let n3ds = nes && self.loaded_key.as_deref() == Some(THREE_DS_SECTION);
            let pinned = self
                .loaded_key
                .as_deref()
                .is_some_and(|k| cfg.default_handlers.contains_key(k));
            if !pinned {
                self.embedded_fallback = Some(game.to_path_buf());
            }
            let layout_3ds = cfg.three_ds_layout;
            let (tx, rx) = mpsc::channel();
            let g = game.to_path_buf();
            std::thread::spawn(move || {
                let s = if mars {
                    genesis::Session::start_32x(&g, mars_bios).map(Session::Md)
                } else if md {
                    genesis::Session::start(&g).map(Session::Md)
                } else if n64 {
                    n64::Session::start(&g).map(Session::N64)
                } else if gba {
                    gba::Session::start(&g).map(Session::Gba)
                } else if n3ds {
                    n3ds::Session::start(&g, layout_3ds).map(Session::N3ds)
                } else if snes {
                    snes::Session::start(&g).map(Session::Snes)
                } else if nes {
                    nes::Session::start(&g).map(Session::Nes)
                } else {
                    cps::Session::start(&g).map(Session::Cps)
                };
                let _ = tx.send(s);
            });
            self.launch_rx = Some(rx);
            // The N64 / 3DS sessions return at once (their workers load
            // the game): no launch text flashing over the carousel.
            self.notice = (!n64 && !n3ds).then(|| {
                if md {
                    "Preparing AruanGEN…"
                } else if nes {
                    "Preparing AruanNEX…"
                } else {
                    "Preparing AruanCPSX…"
                }
                .into()
            });
            return;
        }
        // Embedded AruanPSX — the core runs in-process: no exe to
        // resolve, no window to hide or capture. The BIOS dump is
        // the only external dependency.
        if handler.as_deref() == Some(ARUANPSX_HANDLER) {
            let bios = psx::resolve_bios(cfg);
            if let Some(dir) = psx::bios_dir() {
                let _ = std::fs::create_dir_all(dir);
            }
            let (tx, rx) = mpsc::channel();
            let g = game.to_path_buf();
            std::thread::spawn(move || {
                let _ = tx.send(psx::Session::start(&bios, &g).map(Session::Psx));
            });
            self.launch_rx = Some(rx);
            self.notice = Some("Preparing AruanPSX…".into());
            return;
        }
        let Some(kind) = handler_kind(handler.as_deref()) else {
            self.notice = Some("No emulator handler configured for this section".into());
            xenia::session_log(&format!("launch aborted: no handler (active={handler:?})"));
            return;
        };
        let name = match kind {
            xenia::Kind::Xenia => "Xenia",
            xenia::Kind::Flycast => "Flycast",
            xenia::Kind::Xemu => "xemu",
            xenia::Kind::Rpcs3 => "RPCS3",
            xenia::Kind::Shadps4 => "shadPS4",
            xenia::Kind::DuckStation => "DuckStation",
            xenia::Kind::Pcsx2 => "PCSX2",
            xenia::Kind::Dolphin => "Dolphin",
            xenia::Kind::Cemu => "Cemu",
            xenia::Kind::Eden => "Eden",
            xenia::Kind::RetroArch => "RetroArch",
            xenia::Kind::Decomp => "game",
        };
        let Some(exe) = handler.clone().and_then(|h| self.handler_exe(cfg, h)) else {
            self.notice = Some(format!(
                "No {name} executable — set a path or press Download in Settings → Emulation"
            ));
            xenia::session_log(&format!("launch aborted: no {name} exe"));
            return;
        };
        // A qtlauncher selection upgrades to the sibling core exe —
        // the launcher ignores `-g` (Lacrima's
        // ResolveShadPs4ExecutablePath).
        let exe = if kind == xenia::Kind::Shadps4 {
            shadps4::resolve_exe_path(&exe)
        } else {
            exe
        };
        // RetroArch needs the section's selected core for `-L` — the
        // combobox selection (or the first installed core) is the
        // default. The section decides WHICH Libretro set (3DS cores
        // for 3DS, N64 cores for N64).
        let retroarch_core = if kind == xenia::Kind::RetroArch {
            let Some(section) = self
                .loaded_key
                .as_deref()
                .and_then(libretro::Section::from_key)
            else {
                self.notice = Some("No Libretro core catalog for this section".into());
                xenia::session_log("launch aborted: section has no core catalog");
                return;
            };
            match libretro::resolve_core(section, selected_core_id(cfg, section))
                .map(|c| c.core_path)
            {
                Some(core) => {
                    // Lacrima's TryGetSaturnBiosValidationError — the
                    // saturn handler refuses to launch without BIOS in
                    // the frontend system dir (the core would spawn and
                    // instantly die on "content load failed" otherwise).
                    if section == libretro::Section::Saturn {
                        if let Some(e) = xenia::saturn_bios_error(&exe, &core) {
                            self.notice = Some(e);
                            xenia::session_log("launch aborted: Saturn BIOS missing");
                            return;
                        }
                    }
                    Some(core)
                }
                None => {
                    self.notice = Some(format!(
                        "No {} core installed — press Download all cores in Settings → Emulation",
                        section.label()
                    ));
                    xenia::session_log(&format!("launch aborted: no {} core", section.label()));
                    return;
                }
            }
        } else {
            None
        };
        // 3DS through RetroArch: the section's screen layout goes into
        // this game's core options before the core reads them.
        if kind == xenia::Kind::RetroArch && self.loaded_key.as_deref() == Some(THREE_DS_SECTION) {
            if let Some(err) = apply_3ds_layout(cfg, game) {
                xenia::session_log(&format!("3DS layout not written: {err}"));
            }
        }
        // Per-section capture pool depth (Lacrima's LowLatencyCapture
        // → FramePoolSize 1 vs 2).
        let low_latency = self
            .loaded_key
            .as_deref()
            .and_then(|k| cfg.render.get(k))
            .map(|r| r.low_latency)
            .unwrap_or(true);
        // LaunchEmulatorAsync: PrepareConfigForLaunch merges the
        // game's custom config onto the template before boot —
        // on a worker since the first run may download it.
        let (tx, rx) = mpsc::channel();
        let g = game.to_path_buf();
        std::thread::spawn(move || {
            // Signed-in slot 0 — the profile we provisioned (or any
            // existing one) logs in without Xenia's NoProfileDialog,
            // which can't be clicked through the hidden capture
            // window.
            let mut xuid = None;
            if kind == xenia::Kind::Xenia {
                if let Some(root) = xenia_cfg::storage_root(exe.parent()) {
                    xenia_cfg::prepare_for_launch(&root, xenia_cfg::title_id(&g).as_deref());
                    xuid = xenia_profile::find_xuids(&root).first().copied();
                }
            }
            let _ = tx.send(
                xenia::Session::start(
                    &exe.to_string_lossy(),
                    &g,
                    low_latency,
                    xuid,
                    kind,
                    retroarch_core,
                    None,
                )
                .map(Session::External),
            );
        });
        self.launch_rx = Some(rx);
        self.notice = Some(format!("Preparing {name}…"));
    }

    /// Ask the running session to close the emulator.
    pub fn stop_session(&mut self) {
        if let Some(s) = &self.session {
            s.stop();
        }
    }

    /// The app is closing: stop the pads' vibration and let it apply
    /// before the process ends.
    pub fn stop_rumble(&mut self) {
        if let Some(Session::N64(ns)) = self.session.as_mut() {
            ns.gamepad.stop_rumble_and_wait();
        }
    }

    /// Flag a close request — the caller turns it into the Switch-style
    /// "Close emulator?" confirm instead of stopping directly.
    pub fn request_close(&mut self) {
        self.close_req = true;
    }

    /// Consume a parked close request — once, so a stale flag can't
    /// reopen the prompt after it's been answered.
    pub fn take_close_request(&mut self) -> bool {
        std::mem::replace(&mut self.close_req, false)
    }

    pub fn take_settings_dirty(&mut self) -> bool {
        std::mem::replace(&mut self.settings_dirty, false)
    }
}

/// The Emulation view: item area, control band, section strip.
#[allow(clippy::too_many_arguments)]
pub fn view(
    ui: &mut egui::Ui,
    content: Rect,
    alpha: f32,
    interactive: bool,
    emu: &mut EmuView,
    cfg: &mut settings::Emulation,
    car_cfg: &settings::Carousel,
    radius: u8,
    s: f32,
) {
    let row_rect = crate::album_row_rect(content, s);
    // Section-strip collapse — Lacrima's MaxHeightToggleBehavior
    // (0.55s CubicEaseInOut), the same animation the music strip uses.
    let list_t = crate::ease_in_out_cubic(ui.ctx().animate_bool_with_time(
        ui.scope_id().with("emu-sections-open"),
        emu.list_open,
        0.55,
    ));
    let band_top_at = |t: f32| {
        let mt = content.max.y - (content.max.y - row_rect.min.y) * t;
        (mt - crate::TRANSPORT_BAND_H * s).max(content.min.y)
    };
    let menu_top = content.max.y - (content.max.y - row_rect.min.y) * list_t;
    let band_top = band_top_at(list_t);
    let band = Rect::from_min_max(
        Pos2::new(content.min.x, band_top),
        Pos2::new(content.max.x, menu_top),
    );
    let menu_band = Rect::from_min_max(Pos2::new(content.min.x, menu_top), content.max);
    let upper = Rect::from_min_max(content.min, Pos2::new(content.max.x, band.min.y));
    // The item area at the slide's ENDPOINT — `upper` itself animates
    // with `list_t`, so the stable fit/fill decisions in the capture
    // layer must look at where the slide is heading, not the rect as
    // it eases past intermediate aspects (else the fill flag flips
    // mid-transition and the visible scale bounces).
    let settled_upper = Rect::from_min_max(
        content.min,
        Pos2::new(
            content.max.x,
            band_top_at(if emu.list_open { 1.0 } else { 0.0 }),
        ),
    );

    let painter = ui.painter().clone();
    // Row 0's Border Background=#FF000000 — a pure black item area.
    painter.rect_filled(upper, 0.0, Color32::BLACK.gamma_multiply(alpha));

    // Diagnostics: AES_AUTOLAUNCH=<rom path> opens the game's section
    // and launches it through the real UI path — the same call chain
    // a carousel double-click takes (open_section → launch →
    // Session::start → viewport capture). Lets a harness reproduce
    // app-side launches without UI automation.
    static AUTOLAUNCH: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if !AUTOLAUNCH.swap(true, std::sync::atomic::Ordering::Relaxed) {
        if let Ok(rom) = std::env::var("AES_AUTOLAUNCH") {
            let rom = PathBuf::from(rom);
            match emu.sections.iter().position(|sec| {
                cfg.games
                    .get(&section_key(sec))
                    .is_some_and(|gs| gs.iter().any(|g| PathBuf::from(g) == rom))
            }) {
                Some(i) => {
                    emu.open_section(i, cfg);
                    emu.launch(cfg, &rom);
                }
                None => {
                    emu.notice = Some(format!("AES_AUTOLAUNCH: {rom:?} is not in any section"));
                }
            }
        }
    }

    // The overlays own the pointer while one is up — cards, the
    // section strip and the band stop receiving input.
    let interactive = interactive
        && !emu.editor.is_open()
        && !emu.patches.is_open()
        && !emu.cfg_ov.is_open()
        && !emu.rpcs3_patches.is_open()
        && !emu.shad_patches.is_open()
        && !emu.shad_cheats.is_open()
        && !emu.cemu_packs.is_open()
        && !emu.prof_prompt.is_open()
        && !emu.upd_open;

    // open_section flagged a missing Xenia profile — open the prompt
    // (deferred to here because open() seeds the fade on the ctx).
    if emu.prof_want {
        emu.prof_want = false;
        emu.prof_prompt.open(ui.ctx());
    }

    // The section-entry update check — resolves on a worker; a real
    // version bump opens the same confirm dialog the fullscreen-exit
    // prompt uses. A failed/ambiguous lookup quietly drops the check.
    if let Some((key, check)) = &emu.upd_check {
        let done = check.lock().unwrap_or_else(|e| e.into_inner()).done.clone();
        if let Some((installed, latest)) = done {
            let key = key.clone();
            emu.upd_check = None;
            if let Some(spec) = handler_spec(&key) {
                if let Some(latest) = latest {
                    if installed.as_deref() != Some(latest.as_str()) {
                        emu.upd_key = key;
                        emu.upd_subtitle = format!(
                            "{}: {} installed → {} available",
                            spec.name,
                            installed.unwrap_or_else(|| "unknown".into()),
                            latest
                        );
                        emu.upd_sel = 0;
                        emu.upd_open = true;
                    }
                }
            }
        } else {
            ui.ctx().request_repaint_after(std::time::Duration::from_millis(250));
        }
    }

    // Async launch — the worker merged the custom config and spawned
    // Xenia; the session lands here.
    if let Some(rx) = &emu.launch_rx {
        match rx.try_recv() {
            Ok(Ok(s)) => {
                // A core that loads on its own worker can still refuse
                // the game: the fallback stays armed until it has it.
                if s.game_loaded() {
                    emu.embedded_fallback = None;
                }
                // ReloadArcadeLockedPillarboxCropFromMetadata — the
                // per-ROM locked crop wins over auto-detection.
                emu.fx.pillar_lock = crate::emulation::emu_meta::locked_crop(s.game());
                emu.reset_session_frames();
                // Embedded-PSX render opts — the persisted internal
                // scale/texture filter flow to the worker before its
                // first frame. Without a wgpu backend the scale
                // stays 1x (the hw path can't present otherwise).
                if let Session::Psx(px) = &s {
                    px.set_hw_scale(
                        if emu.cap_shader.is_some() {
                            emu.render.internal_scale
                        } else {
                            1
                        } as u32,
                    );
                    px.set_tex_filter(emu.render.tex_filter);
                    px.set_true_color(emu.render.true_color);
                    px.set_pgxp(emu.render.pgxp);
                }
                // Embedded-N64 picture options — the persisted N64
                // section's internal scale and VI filters (CPU path, no
                // wgpu requirement).
                if let Session::N64(ns) = &s {
                    ns.set_upscale(emu.render.n64_upscale as u32);
                    ns.set_vi_filters(emu.render.vi_filters);
                    // Port 1's accessory: the game's own choice, else
                    // the section default.
                    ns.set_accessory(n64::accessory_choice(
                        emu_meta::n64_accessory(&ns.game),
                        emu.render.n64_accessory,
                    ));
                }
                // Embedded 3DS: the 3DS section's internal resolution.
                if let Session::N3ds(ns) = &s {
                    ns.set_upscale(emu.render.n3ds_upscale as u32);
                }
                emu.session = Some(s);
                emu.launch_rx = None;
                emu.notice = None;
                emu.fx.stats_instant = None;
                emu.fx.stats_seq = 0;
                emu.fx.frametimes.clear();
                // A fresh launch always opens on the game — the
                // presentation fades in over the carousel.
                emu.viewport_dismissed = false;
            }
            Ok(Err(e)) => {
                xenia::session_log(&format!("launch failed: {e}"));
                emu.launch_rx = None;
                if let Some(game) = emu.embedded_fallback.take() {
                    // Unpinned FBN / NES default: what the embedded core
                    // can't run is RetroArch's.
                    emu.launch_with(cfg, &game, Some(RETROARCH_HANDLER.to_string()));
                } else {
                    emu.notice = Some(e);
                }
            }
            Err(mpsc::TryRecvError::Empty) => ui.ctx().request_repaint(),
            Err(mpsc::TryRecvError::Disconnected) => {
                xenia::session_log("launch worker died before producing a session");
                emu.notice = Some("Launch failed (worker died — see session.log)".into());
                emu.launch_rx = None;
            }
        }
    }

    // Folder scan finished on the worker — merge what it found.
    if let Some(rx) = &emu.scan_rx {
        match rx.try_recv() {
            Ok(paths) => {
                emu.scan_rx = None;
                emu.notice = (paths.is_empty()).then(|| "No ROMs found in that folder".to_string());
                emu.add_games(cfg, paths);
            }
            Err(mpsc::TryRecvError::Empty) => ui.ctx().request_repaint(),
            Err(mpsc::TryRecvError::Disconnected) => {
                emu.scan_rx = None;
                emu.notice = Some("Folder scan failed.".into());
            }
        }
    }

    // "Reboot" from the capture context menu — close the session
    // (Drop kills the process) and relaunch the same game.
    if emu.reboot {
        emu.reboot = false;
        if let Some(game) = emu.session.take().map(|s| s.game().to_path_buf()) {
            emu.launch(cfg, &game);
        }
    }

    // SelectedCaptureAspectRatio is display-side only — the saved
    // aspect_key folds into frame_dest_uv's dest/crop each draw. The
    // game window is never resized (a hidden window's renderer can
    // die on SetWindowPos and never recover — the "aspect change →
    // black capture" bug).
    // Session teardown once the emulator reports exit. The last
    // captured frame stays mounted so the presentation layer can fade
    // out over the carousel instead of snapping away (Lacrima's
    // CapturePresentationOpacity DoubleTransition).
    if emu.launch_rx.is_none() && emu.session.as_ref().is_some_and(|s| s.game_loaded()) {
        emu.embedded_fallback = None;
    }
    if emu.session.as_mut().is_some_and(|s| s.finished()) {
        let load_error = emu.session.as_ref().and_then(Session::load_error);
        // A hw-mode PSX session never fed the CPU mirror during
        // scaled play — the stale frame under it (e.g. the BIOS
        // logo) must not flash back in during the fade-out.
        if emu
            .session
            .as_ref()
            .and_then(Session::psx)
            .is_some_and(|p| p.hw_active())
        {
            emu.frame_tex = None;
        }
        emu.session = None;
        emu.viewport_dismissed = false;
        emu.game_fs = false;
        emu.input_tun = false;
        emu.psx_frame = None;
        // TryLaunchPendingEmulatorRequest — the queued double-click
        // fires only once the replaced session is fully reaped.
        if let Some(game) = emu.pending_launch.take() {
            emu.launch(cfg, &game);
        } else if let Some(e) = load_error {
            emu.load_failed(cfg, e);
        }
    }

    // The opaque capture layer fades in/out over the carousel —
    // ~0.3s, same duration as Lacrima's transition.
    let cap_target = emu.session.is_some() && !emu.viewport_dismissed;
    let dt = ui.ctx().input(|i| i.stable_dt).min(0.1);
    let before = emu.cap_t;
    emu.cap_t = (emu.cap_t + if cap_target { dt / 0.3 } else { -dt / 0.3 }).clamp(0.0, 1.0);
    let cap_a = crate::ease_in_out_cubic(emu.cap_t);
    if emu.cap_t > 0.0 || emu.cap_t != before {
        ui.ctx().request_repaint();
    } else if emu.session.is_some() {
        // Hidden session — the layer isn't painting frames, so only
        // poll occasionally for emulator exit instead of repainting
        // every vsync.
        ui.ctx()
            .request_repaint_after(std::time::Duration::from_millis(250));
    }
    // The fade finished — drop the stale frame texture + ring.
    if emu.session.is_none() && emu.cap_t <= 0.0 {
        emu.frame_tex = None;
        // The PSX scaled target is up to 8192x4096 RGBA — don't hold
        // it (or the old game's VRAM) while no session runs.
        emu.psx_hw = None;
        emu.gpu_cap = None;
        emu.frame_seq = 0;
        emu.slot_seq = 0;
        emu.frame_buf = Vec::new();
    }

    // Live render options → the capture thread's swizzle reads these
    // atomics each frame, so panel edits land on the very next
    // captured frame.
    if let Some(session) = &emu.session {
        use std::sync::atomic::Ordering::Relaxed;
        let r = session.render();
        r.brightness.store(emu.render.brightness.to_bits(), Relaxed);
        r.saturation.store(emu.render.saturation.to_bits(), Relaxed);
        let [tr, tg, tb] = emu.render.tint;
        r.tint
            .store((tr as u32) << 16 | (tg as u32) << 8 | tb as u32, Relaxed);
    }
    // Per-section write-through (Lacrima's SectionSettings AutoSave);
    // the stats overlay options go to the app-wide slot, and edits made
    // in the Re/Decomp view arrive from there.
    if emu.render_dirty {
        emu.render_dirty = false;
        if let Some(k) = emu.loaded_key.clone() {
            cfg.render.insert(k, emu.render.clone());
        }
        cfg.stats = Some(emu.render.stats());
        emu.settings_dirty = true;
    } else if let Some(st) = cfg.stats {
        emu.render.apply_stats(&st);
    }
    // DisableVSync — Lacrima unthrottles the capture host's render
    // loop. Our presentation is repaint-driven, so the equivalent is
    // a continuous repaint while a session is visible: frames
    // present at display rate regardless of capture arrival timing.
    if emu.render.disable_vsync && emu.session.is_some() && !emu.viewport_dismissed {
        ui.ctx().request_repaint();
    }

    // The "first ROM cover" toggle re-themes every section tile.
    if cfg.use_first_item_cover != emu.prev_first_cover {
        emu.prev_first_cover = cfg.use_first_item_cover;
        emu.refresh_section_covers(cfg);
    }

    // Resolved titles + fetched covers land on the card items.
    emu.drain_meta(cfg, ui.ctx());

    // The carousel stays mounted under the capture layer — cards keep
    // receiving input only once the layer is mostly faded out. While
    // the layer is fully opaque the cards aren't painted at all.
    if emu.active.is_some() && cap_a < 0.999 {
        let layout = cfg.cover_layout_mode.min(2);
        draw_items(
            ui,
            upper,
            emu,
            cfg,
            car_cfg,
            layout,
            alpha,
            interactive && cap_a < 0.5,
            s,
        );
    } else {
        painter.text(
            upper.center(),
            Align2::CENTER_CENTER,
            "No album loaded",
            FontId::proportional(30.0 * s),
            Color32::from_gray(110).gamma_multiply(alpha),
        );
    }
    // Game-fullscreen rides on the app's real fullscreen window mode
    // (the F12 path): entering sends Fullscreen(true), leaving restores
    // the previous windowed/maximized state — but only when we were
    // the ones who drove it. If the user leaves fullscreen through
    // the app (F12 / the exit prompt), game_fs follows instead of
    // fighting it.
    let (win_fs, win_max) = ui.ctx().input(|i| {
        (
            i.viewport().fullscreen.unwrap_or(false),
            i.viewport().maximized.unwrap_or(false),
        )
    });
    if emu.game_fs && !win_fs && !emu.fs_drove {
        emu.fs_drove = true;
        emu.fs_seen = false;
        emu.fs_prev_max = win_max;
        // set_fullscreen pairs Fullscreen with Decorations(false) —
        // the bare command leaves winit's 1px shadow inset, a
        // desktop strip across the top of the fullscreen capture.
        crate::set_fullscreen(ui.ctx(), true);
    }
    if emu.fs_drove && win_fs {
        emu.fs_seen = true; // the request landed at least once
    }
    if emu.fs_drove && emu.fs_seen && !win_fs {
        // The window left fullscreen without us (F12, exit prompt) —
        // the flag follows the actual state.
        emu.fs_drove = false;
        emu.fs_seen = false;
        emu.game_fs = false;
    }
    if !emu.game_fs && emu.fs_drove && win_fs {
        // Restore exactly what was there before: leave fullscreen and
        // put back the pre-entry maximized flag.
        emu.fs_drove = false;
        emu.fs_seen = false;
        crate::set_fullscreen(ui.ctx(), false);
        ui.ctx()
            .send_viewport_cmd(egui::ViewportCommand::Maximized(emu.fs_prev_max));
    }
    // Lacrima's IsFullscreen: the capture stretches over the whole
    // view (which, in fullscreen, is the whole screen — the title bar
    // collapses too) and the band/strip/search disappear.
    let fs = emu.game_fs && win_fs && emu.session.is_some() && !emu.viewport_dismissed;
    let pres_target = if fs { content } else { upper };
    // Presentation motion: the rect follows its target 1:1 — the
    // album strip's own eased slide drives the capture directly.
    // The ONLY discrete retarget is `fs` flipping (fullscreen enter/
    // exit jumps between `upper` and `content`); that engages a
    // fixed 0.45s cubic tween from wherever the rect currently is.
    // No delta heuristics — a mid-slide frame hitch moves the target
    // and the capture together instead of stalling the capture.
    {
        if !emu.pres_anim.is_finite() {
            emu.pres_anim = pres_target;
            emu.pres_fs = fs;
            emu.pres_t = 1.0;
        }
        if fs != emu.pres_fs {
            emu.pres_fs = fs;
            emu.pres_from = emu.pres_anim;
            emu.pres_t = 0.0;
        }
        if emu.pres_t < 1.0 {
            emu.pres_t = (emu.pres_t + dt / 0.45).min(1.0);
            let e = crate::ease_in_out_cubic(emu.pres_t);
            emu.pres_anim = if emu.pres_t < 1.0 {
                lerp_rect(emu.pres_from, pres_target, e)
            } else {
                pres_target
            };
            ui.ctx().request_repaint();
        } else {
            emu.pres_anim = pres_target;
        }
    }
    let pres_rect = emu.pres_anim;
    // Motion debug — while the strip slide or the fs tween runs,
    // record the presentation rect trajectory + frame dt to
    // motion.log so capture stalls are diagnosable from real data.
    {
        let endpoint = if emu.list_open { 1.0 } else { 0.0 };
        let moving = (list_t - endpoint).abs() > 0.001 || emu.pres_t < 1.0;
        if moving && emu.motion_log.is_none() {
            if let Some(f) = settings::data_root()
                .map(|d| d.join("motion.log"))
                .and_then(|p| std::fs::File::create(p).ok())
            {
                emu.motion_log = Some(f);
                emu.motion_t0 = std::time::Instant::now();
            }
        }
        if !moving {
            emu.motion_log = None;
        }
    }
    // Hide the OS cursor while the game owns the screen — except
    // while the input tunnel owns it, when the cursor is the user's
    // pointer into the emulator's own UI.
    let want_hidden = fs && !emu.input_tun;
    if want_hidden != emu.cursor_hidden {
        emu.cursor_hidden = want_hidden;
        ui.ctx()
            .send_viewport_cmd(egui::ViewportCommand::CursorVisible(!want_hidden));
    }
    if emu.cap_t > 0.0 {
        // `stable` is the destination the slide is heading TO — the
        // fullscreen content rect, or `upper` at list_t's endpoint.
        // Fit/fill decisions key off this so nothing mid-transition
        // can flip the crop state.
        let stable = if fs { content } else { settled_upper };
        draw_session(
            ui,
            &painter,
            pres_rect,
            stable,
            emu,
            alpha * cap_a,
            s,
            cfg.back_cover_letterbox_fill,
        );
    }
    // The input tunnel — while it owns the session, pointer/key
    // events inside the frame rect PostMessage to the hidden
    // emulator window so its own UI is reachable. Esc releases it
    // (handled in the global Esc chain, which runs after this — the
    // forward loop just never sends Escape). The embedded core has
    // no window to post into — the pad reads egui key state directly
    // whenever the play view is up, no tunnel engagement needed.
    if let Some(Session::Psx(ps)) = emu.session.as_mut() {
        psx_pad_input(
            ui,
            ps,
            interactive && cap_a > 0.5,
            &mut emu.tun_sent,
            &mut emu.pad_note,
        );
    } else if let Some(Session::Cps(cs)) = emu.session.as_mut() {
        cps_pad_input(
            ui,
            cs,
            interactive && cap_a > 0.5,
            &mut emu.tun_sent,
            &mut emu.pad_note,
        );
    } else if let Some(Session::Nes(ns)) = emu.session.as_mut() {
        nes_pad_input(
            ui,
            ns,
            interactive && cap_a > 0.5,
            &mut emu.tun_sent,
            &mut emu.pad_note,
        );
    } else if let Some(Session::N64(ns)) = emu.session.as_mut() {
        n64_pad_input(
            ui,
            ns,
            interactive && cap_a > 0.5,
            (emu.render.n64_rumble, emu.render.n64_rumble_strength),
            &mut emu.tun_sent,
            &mut emu.pad_note,
        );
    } else if let Some(Session::Snes(ss)) = emu.session.as_mut() {
        snes_pad_input(
            ui,
            ss,
            interactive && cap_a > 0.5,
            &mut emu.tun_sent,
            &mut emu.pad_note,
        );
    } else if let Some(Session::N3ds(ns)) = emu.session.as_mut() {
        // The Rendering panel's backdrop takes every click in the game
        // area while it is open, so the stylus waits until it closes.
        let stylus = emu.tun_map.filter(|_| !emu.render_open);
        n3ds_pad_input(
            ui,
            ns,
            interactive && cap_a > 0.5,
            (stylus, &mut emu.stylus_armed),
            &mut emu.tun_sent,
            &mut emu.pad_note,
        );
    } else if let Some(Session::Gba(gs)) = emu.session.as_mut() {
        gba_pad_input(
            ui,
            gs,
            interactive && cap_a > 0.5,
            &mut emu.tun_sent,
            &mut emu.pad_note,
        );
    } else if let Some(Session::Md(ms)) = emu.session.as_mut() {
        md_pad_input(
            ui,
            ms,
            interactive && cap_a > 0.5,
            &mut emu.tun_sent,
            &mut emu.pad_note,
        );
    } else {
        tunnel_input(
            ui,
            emu.session.as_ref().and_then(Session::external),
            TunIo {
                on: &mut emu.input_tun,
                map: emu.tun_map,
                frame: emu
                    .frame_tex
                    .as_ref()
                    .map(|t| (t.size()[0] as f64, t.size()[1] as f64)),
                buttons: &mut emu.tun_buttons,
                mods: &mut emu.tun_mods,
                sent: &mut emu.tun_sent,
                dbg: &mut emu.tun_dbg,
            },
            interactive && cap_a > 0.5,
        );
    }
    // Gestures on the capture layer (Lacrima's CaptureContextMenuLayer
    // + double-click): double-click toggles game-fullscreen, right-
    // click opens the session menu. The interact region also stops
    // clicks from reaching the cards underneath.
    if emu.session.is_some() && cap_a > 0.5 {
        let cap = ui.interact(pres_rect, ui.scope_id().with("emu-capture-layer"), Sense::click());
        // On the 3DS touch screen a double tap is game input.
        let on_touch = match (emu.session.as_ref(), cap.interact_pointer_pos(), emu.tun_map) {
            (Some(Session::N3ds(ns)), Some(p), Some(m)) => n3ds_touch_at(ns.layout(), m, p).is_some(),
            _ => false,
        };
        if cap.double_clicked() && !emu.input_tun && !on_touch {
            emu.toggle_fullscreen();
        }
        let mut open_editor = false;
        let mut stop = false;
        cap.context_menu(|ui| {
            // Lacrima's CaptureContextMenuLayer menu.
            if ui.button("Edit Metadata").clicked() {
                open_editor = true;
                ui.close();
            }
            // SetCaptureAspectRatio — resizes the emulator window so
            // the capture's native aspect changes; saved per section.
            ui.menu_button("Aspect Ratio", |ui| {
                for (key, label) in [
                    ("handler", "Handler Default"),
                    ("4:3", "4:3"),
                    ("16:9", "16:9"),
                    ("21:9", "21:9"),
                    ("32:9", "32:9"),
                    ("1:1", "1:1"),
                ] {
                    if ui
                        .selectable_label(emu.render.aspect_key == key, label)
                        .clicked()
                    {
                        if emu.render.aspect_key != key {
                            emu.render.aspect_key = key.to_string();
                            emu.render_dirty = true;
                        }
                        ui.close();
                    }
                }
            });
            // The capture shader, switchable while playing (the same
            // choice as the Rendering panel's Shader list, per section).
            if shader_menu(ui, emu.cap_shader.as_ref(), &mut emu.render.shader) {
                emu.render_dirty = true;
            }
            // Embedded 3DS: the screen layout switches live.
            if let Some(Session::N3ds(ns)) = emu.session.as_ref() {
                use retro_layout::Layout;
                let (cur, swapped) = ns.layout();
                ui.menu_button("Screen Layout", |ui| {
                    for l in Layout::ALL {
                        if ui.selectable_label(cur == l, l.label()).clicked() {
                            ns.set_layout(l, swapped);
                            cfg.three_ds_layout = n3ds::pack_layout(l, swapped);
                            ui.close();
                        }
                    }
                    ui.separator();
                    if ui.selectable_label(swapped, "Swap Screens").clicked() {
                        ns.set_layout(cur, !swapped);
                        cfg.three_ds_layout = n3ds::pack_layout(cur, !swapped);
                        ui.close();
                    }
                });
            }
            // Embedded 3DS — the 3D is drawn at k x k pixels per screen
            // pixel (the game's own memory keeps the native picture).
            if let Some(Session::N3ds(ns)) = emu.session.as_ref() {
                let now = ns.active_upscale();
                let auto_label = format!("Auto (now {now}x)");
                ui.menu_button("Internal Resolution", |ui| {
                    for (v, label) in [
                        (0u8, auto_label.as_str()),
                        (1, "1x — Native"),
                        (2, "2x"),
                        (3, "3x"),
                        (4, "4x"),
                    ] {
                        if ui
                            .selectable_label(emu.render.n3ds_upscale == v, label)
                            .clicked()
                        {
                            if emu.render.n3ds_upscale != v {
                                emu.render.n3ds_upscale = v;
                                emu.render_dirty = true;
                            }
                            if let Some(Session::N3ds(ns)) = emu.session.as_ref() {
                                ns.set_upscale(v as u32);
                            }
                            ui.close();
                        }
                    }
                });
            }
            // 3DS through RetroArch: the core's screen layout, per game
            // (RetroArch's per-game options file; applies on restart).
            if let Some((core, game_opt, core_opt)) = three_ds_layout_target(emu, cfg) {
                use retro_layout::Layout;
                let (cur, swapped) = retro_layout::read(&core, &game_opt, &core_opt);
                ui.menu_button("Screen Layout", |ui| {
                    let mut pick = None;
                    for l in Layout::ALL {
                        if ui.selectable_label(cur == l, l.label()).clicked() {
                            pick = Some((l, swapped));
                            ui.close();
                        }
                    }
                    ui.separator();
                    if ui.selectable_label(swapped, "Swap Screens").clicked() {
                        pick = Some((cur, !swapped));
                        ui.close();
                    }
                    if let Some((l, sw)) = pick {
                        // One layout for the section: every RetroArch
                        // 3DS launch writes it into that game's options.
                        cfg.three_ds_layout = n3ds::pack_layout(l, sw);
                        let note = match retro_layout::write(&core, &game_opt, &core_opt, l, sw) {
                            Ok(()) => "Screen layout saved — it applies when the game restarts (Reboot)".to_string(),
                            Err(e) => format!("Screen layout not saved: {e}"),
                        };
                        emu.pad_note = Some((note, std::time::Instant::now()));
                    }
                });
            }
            // Embedded cores: nine savestate slots per game, stored
            // next to the disc image / romset.
            if let Some(px) = emu.session.as_ref().and_then(Session::states) {
                for (save, title) in [(true, "Save State"), (false, "Load State")] {
                    ui.menu_button(title, |ui| {
                        let quick = px.quick_slot();
                        for slot in 1..=psx::STATE_SLOTS {
                            let age = px.state_age(slot);
                            if !save && age.is_none() {
                                ui.add_enabled(false, egui::Button::new(format!("Slot {slot} - empty")));
                                continue;
                            }
                            let when = age.map_or("empty".to_string(), state_age_label);
                            let mark = if slot == quick { "*" } else { "" };
                            if ui.button(format!("Slot {slot}{mark} - {when}")).clicked() {
                                px.set_quick_slot(slot);
                                px.request_state(if save {
                                    psx::StateReq::Save(slot)
                                } else {
                                    psx::StateReq::Load(slot)
                                });
                                ui.close();
                            }
                        }
                    });
                }
            }
            // Embedded arcade core: vertical-cabinet games are detected
            // from their own text layer (Auto); the choice persists
            // per game in its .meta.
            if let Some(cs) = emu.session.as_ref().and_then(Session::cps) {
                use emu_meta::{ROTATION_AUTO, ROTATION_H, ROTATION_V};
                ui.menu_button("Screen Rotation", |ui| {
                    let auto = match cs.detected_rotation() {
                        ROTATION_V => "Auto (vertical)",
                        ROTATION_H => "Auto (horizontal)",
                        _ => "Auto (detecting…)",
                    };
                    for (v, label) in [
                        (ROTATION_AUTO, auto),
                        (ROTATION_H, "Horizontal (as drawn)"),
                        (ROTATION_V, "Vertical (rotated)"),
                    ] {
                        if ui.selectable_label(cs.rotation() == v, label).clicked() {
                            cs.set_rotation(v);
                            ui.close();
                        }
                    }
                });
            }
            // Embedded Mega Drive: the pad in port 1 (6-button by default;
            // a few early games misread it and want the 3-button pad) and
            // the console region, both persisted per game in its .meta.
            if let Some(ms) = emu.session.as_ref().and_then(Session::md) {
                ui.menu_button("Controller", |ui| {
                    for (v, label) in [(false, "3-button"), (true, "6-button")] {
                        if ui.selectable_label(ms.six_button() == v, label).clicked() {
                            ms.set_six_button(v);
                            ui.close();
                        }
                    }
                });
                let auto_label = format!("Auto ({})", genesis::region_name(ms.auto_region()));
                ui.menu_button(format!("Region: {}", genesis::region_name(ms.region())), |ui| {
                    for (v, label) in [
                        (genesis::REGION_AUTO, auto_label.as_str()),
                        (genesis::REGION_USA, "NTSC-U (Americas, 60 Hz)"),
                        (genesis::REGION_JAPAN, "NTSC-J (Japan, 60 Hz)"),
                        (genesis::REGION_EUROPE, "PAL (Europe, 50 Hz)"),
                    ] {
                        if ui.selectable_label(ms.region_choice() == v, label).clicked() {
                            // A change restarts the console as the other model.
                            ms.set_region_choice(v);
                            ui.close();
                        }
                    }
                });
            }
            // Embedded N64 — the core draws a sharper copy of each frame
            // for the screen (the game's own framebuffer stays native),
            // and the VI's soft filters can be switched off.
            if emu.session.as_ref().and_then(Session::n64).is_some() {
                let now = emu.session.as_ref().and_then(Session::n64).map_or(1, |ns| ns.active_upscale());
                let auto_label = format!("Auto (now {now}x)");
                ui.menu_button("Internal Resolution", |ui| {
                    for (v, label) in [
                        (0u8, auto_label.as_str()),
                        (1, "1x — Native"),
                        (2, "2x"),
                        (3, "3x"),
                        (4, "4x"),
                    ] {
                        if ui
                            .selectable_label(emu.render.n64_upscale == v, label)
                            .clicked()
                        {
                            if emu.render.n64_upscale != v {
                                emu.render.n64_upscale = v;
                                emu.render_dirty = true;
                            }
                            if let Some(ns) = emu.session.as_ref().and_then(Session::n64) {
                                ns.set_upscale(v as u32);
                            }
                            ui.close();
                        }
                    }
                });
                // Port 1's accessory, per game (persisted in its .meta;
                // "Default" follows the section setting). Switched live:
                // the game sees the pak swapped on its next poll.
                if let Some(ns) = emu.session.as_ref().and_then(Session::n64) {
                    let own = emu_meta::n64_accessory(&ns.game);
                    let now = match ns.accessory() {
                        aruannex::n64::Accessory::ControllerPak => "Controller Pak",
                        aruannex::n64::Accessory::RumblePak => "Rumble Pak",
                        aruannex::n64::Accessory::None => "nothing",
                    };
                    let default_label = format!("Default ({}, now {now})", n64_accessory_name(emu.render.n64_accessory));
                    ui.menu_button("Accessory", |ui| {
                        for (v, label) in [
                            (None, default_label.as_str()),
                            (Some(n64::ACC_AUTO), "Auto (Rumble Pak unless the game saves on the Controller Pak)"),
                            (Some(n64::ACC_PAK), "Controller Pak"),
                            (Some(n64::ACC_RUMBLE), "Rumble Pak"),
                            (Some(n64::ACC_NONE), "None"),
                        ] {
                            if ui.selectable_label(own == v, label).clicked() {
                                emu_meta::save_n64_accessory(&ns.game, v);
                                ns.set_accessory(n64::accessory_choice(v, emu.render.n64_accessory));
                                ui.close();
                            }
                        }
                    });
                }
                ui.menu_button("VI Filters", |ui| {
                    for (v, label) in [(true, "On (console picture)"), (false, "Off (sharper)")] {
                        if ui
                            .selectable_label(emu.render.vi_filters == v, label)
                            .clicked()
                        {
                            if emu.render.vi_filters != v {
                                emu.render.vi_filters = v;
                                emu.render_dirty = true;
                            }
                            if let Some(ns) = emu.session.as_ref().and_then(Session::n64) {
                                ns.set_vi_filters(v);
                            }
                            ui.close();
                        }
                    }
                });
            }
            // Embedded core only — the host-GPU backend renders at
            // the chosen internal scale; 1x is the native CPU path.
            // Requires the wgpu backend (cap_shader is its device).
            if emu
                .session
                .as_ref()
                .and_then(Session::psx)
                .is_some()
                && emu.cap_shader.is_some()
            {
                ui.menu_button("Internal Resolution", |ui| {
                    for (v, label) in [
                        (1u8, "1x — Native"),
                        (2, "2x"),
                        (4, "4x"),
                        (6, "6x"),
                        (8, "8x"),
                    ] {
                        if ui
                            .selectable_label(emu.render.internal_scale == v, label)
                            .clicked()
                        {
                            if emu.render.internal_scale != v {
                                emu.render.internal_scale = v;
                                emu.render_dirty = true;
                            }
                            if let Some(px) = emu.session.as_ref().and_then(Session::psx) {
                                px.set_hw_scale(v as u32);
                            }
                            ui.close();
                        }
                    }
                });
                ui.menu_button("Texture Filter", |ui| {
                    for (v, label) in [(0u8, "Nearest"), (1, "Bilinear"), (2, "JINC2"), (3, "Clean (sharp text)")] {
                        if ui
                            .selectable_label(emu.render.tex_filter == v, label)
                            .clicked()
                        {
                            if emu.render.tex_filter != v {
                                emu.render.tex_filter = v;
                                emu.render_dirty = true;
                            }
                            if let Some(px) = emu.session.as_ref().and_then(Session::psx) {
                                px.set_tex_filter(v);
                            }
                            ui.close();
                        }
                    }
                });
                // Unquantized 24-bit output — drops the framebuffer's
                // 5-bit quantization + dither (gradient banding).
                ui.menu_button("Color Depth", |ui| {
                    for (v, label) in [(false, "15-bit (native)"), (true, "24-bit (true color)")] {
                        if ui
                            .selectable_label(emu.render.true_color == v, label)
                            .clicked()
                        {
                            if emu.render.true_color != v {
                                emu.render.true_color = v;
                                emu.render_dirty = true;
                            }
                            if let Some(px) = emu.session.as_ref().and_then(Session::psx) {
                                px.set_true_color(v);
                            }
                            ui.close();
                        }
                    }
                });
                // PGXP-style sub-pixel vertex positions — removes the
                // geometry wobble caused by the GTE's integer snap.
                // Only affects the host-GPU prim stream.
                ui.menu_button("Geometry Precision", |ui| {
                    for (v, label) in [(false, "Native"), (true, "Precise (PGXP)")] {
                        if ui
                            .selectable_label(emu.render.pgxp == v, label)
                            .clicked()
                        {
                            if emu.render.pgxp != v {
                                emu.render.pgxp = v;
                                emu.render_dirty = true;
                            }
                            if let Some(px) = emu.session.as_ref().and_then(Session::psx) {
                                px.set_pgxp(v);
                            }
                            ui.close();
                        }
                    }
                });
            }
            // Use Current Crop Size — persist the live resolved crop
            // into the ROM's .meta (SaveCurrentArcadePillarboxCrop).
            if ui.button("Use Current Crop Size").clicked() {
                // Resolved insets (TryGetPillarboxCrop's _cropLeft/
                // _cropRight): the debounced target once detected —
                // which is also what a live lock resolves to — with
                // the animating value as the mid-tween fallback.
                let (l, r) = if emu.fx.pillar_tgt != (0, 0) {
                    emu.fx.pillar_tgt
                } else {
                    (
                        emu.fx.pillar_cur.0.round() as u32,
                        emu.fx.pillar_cur.1.round() as u32,
                    )
                };
                // Frame width: the GPU ring on the zero-copy path —
                // frame_tex only exists on the CPU mirror.
                let fw = emu
                    .gpu_cap
                    .as_ref()
                    .map(|g| g.size[0] as u32)
                    .or_else(|| emu.frame_tex.as_ref().map(|t| t.size()[0] as u32))
                    .unwrap_or(0);
                if let Some(session) = &emu.session {
                    if (l > 0 || r > 0) && fw > 0 {
                        crate::emulation::emu_meta::save_locked_crop(session.game(), l, r, fw);
                        emu.fx.pillar_lock = Some((l, r, fw));
                    }
                }
                if !emu.render.remove_pillars {
                    emu.render.remove_pillars = true;
                    emu.render_dirty = true;
                }
                ui.close();
            }
            // Clear Saved Crop Size — drop the locked crop; detection
            // resumes next frame (ClearArcadeLockedPillarboxCrop).
            if emu.fx.pillar_lock.is_some() {
                if ui.button("Clear Saved Crop Size").clicked() {
                    if let Some(session) = &emu.session {
                        crate::emulation::emu_meta::clear_locked_crop(session.game());
                    }
                    emu.fx.pillar_lock = None;
                    ui.close();
                }
            }
            if ui.button("Reboot").clicked() {
                emu.reboot = true;
                ui.close();
            }
            ui.separator();
            if ui
                .button(if emu.game_fs {
                    "Exit Fullscreen"
                } else {
                    "Fullscreen"
                })
                .clicked()
            {
                emu.toggle_fullscreen();
                ui.close();
            }
            if ui.button("Close Emulator").clicked() {
                stop = true;
                ui.close();
            }
        });
        if open_editor {
            let g = emu.session.as_ref().unwrap().game().to_path_buf();
            let x360 = emu.loaded_key.as_deref() == Some(XENIA_SECTION);
            emu.editor.open(ui.ctx(), g, String::new(), x360);
        }
        if stop {
            emu.request_close();
        }
    }
    // In game-fullscreen the chrome (band, strip, search, overlays'
    // underlying view) is not painted at all.
    let chrome_hidden = fs && cap_a > 0.5;

    if !chrome_hidden {
        // Row 1 — the 140px control band (Background #E6000000 plus the
        // top Separator that every Lacrima chrome band draws).
        painter.rect_filled(band, 0.0, Color32::from_black_alpha((230.0 * alpha) as u8));
        let line = Stroke::new(s.max(1.0), Color32::from_white_alpha((51.0 * alpha) as u8));
        painter.hline(content.min.x..=content.max.x, band.min.y, line);
        if list_t > 0.001 {
            painter.hline(content.min.x..=content.max.x, menu_top, line);
            painter.rect_filled(
                menu_band,
                CornerRadius {
                    nw: 0,
                    ne: 0,
                    sw: radius,
                    se: radius,
                },
                Color32::BLACK.gamma_multiply(alpha * list_t),
            );
        }

        // The cover-layout cycle only belongs to the cover list: it fades
        // out while the game screen shows (the list toggle always stays).
        let (covers_a, covers_on) = cover_controls(cap_a);
        // Left: the section-list toggle (StackPanel Margin 50,0,0,0,
        // 60px button — the bar-over-square glyph, lit while open).
        let cy = band.center().y;
        let btn = Rect::from_center_size(
            Pos2::new(band.min.x + 50.0 * s + 30.0 * s, cy),
            Vec2::splat(60.0 * s),
        );
        let r = if interactive {
            ui.interact(btn, ui.scope_id().with("emu-list-toggle"), Sense::click())
        } else {
            ui.interact(btn, ui.scope_id().with("emu-list-toggle"), Sense::hover())
        }
        .on_hover_text(if emu.list_open {
            "Hide Albums"
        } else {
            "Show Albums"
        });
        if r.clicked() {
            emu.list_open = !emu.list_open;
        }
        if r.hovered() {
            ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
        }
        transport::icon_album_list(&painter, btn, emu.list_open, alpha);

        // Right cluster packs from the edge — session-only buttons take
        // the outer slots: [layout][setup][sliders][tun][power], shrinking
        // to [layout][setup] while no capture runs (the capture-settings
        // and input-tunnel toggles only exist while a game is captured).
        // Narrow bands: a slot that would reach into the centered pause
        // button parks in the left gap instead — there's room there.
        let pause = Rect::from_center_size(band.center(), Vec2::splat(80.0 * s));
        let gap = 10.0 * s;
        let session_on = emu.session.is_some();
        // The viewport toggle lives at min+190 — clamp it left of the
        // pause zone so a narrow band can't overlap the button either.
        let vp_cx = (band.min.x + 190.0 * s)
            .min(pause.min.x - gap - 30.0 * s)
            .max(band.min.x + 140.0 * s);
        // Occupied lane centers — the left toggles first; parked and
        // packed slots append so a late slot can't land on them.
        let mut taken = vec![band.min.x + 80.0 * s];
        if session_on {
            taken.push(vp_cx);
        }
        let mut left_next = *taken.last().unwrap() + 110.0 * s;
        // The skipped-update icon takes a slot when the active
        // section's handler has a pending update the user parked.
        let upd_key = emu
            .active
            .and_then(|i| emu.sections.get(i))
            .map(|s| section_key(s));
        let upd_sub = upd_key.as_ref().and_then(|k| emu.upd_skipped.get(k).cloned());
        // Balance split: when the free lane left and right of the
        // pause fits the same icon count, the innermost right-cluster
        // slots park left so both sides read equal (3 | pause | 3).
        let upd_on = upd_sub.is_some() && !emu.upd_open;
        let setup_on = !session_on && emu.launch_rx.is_none();
        // The input tunnel only exists for sessions with a foreign
        // window to PostMessage into — the embedded core takes pad
        // input directly, so its band never shows the pointer icon.
        let has_win = emu
            .session
            .as_ref()
            .is_some_and(|s| s.external().is_some());
        let tun_on = session_on && has_win;
        let n_right = [session_on, tun_on, session_on, upd_on, setup_on, covers_a > 0.001]
            .iter()
            .filter(|&&c| c)
            .count();
        let rx0 = band.max.x - 50.0 * s - 30.0 * s;
        let mut rx_probe = rx0;
        let mut right_cap = 0usize;
        while rx_probe - 30.0 * s >= pause.max.x + gap {
            right_cap += 1;
            rx_probe -= 110.0 * s;
        }
        let mut left_cap = 0usize;
        let mut lx = left_next;
        while lx + 30.0 * s <= pause.min.x - gap {
            left_cap += 1;
            lx += 110.0 * s;
        }
        let spill_from = band_spill_from(taken.len(), n_right, right_cap, left_cap);
        let mut rx = rx0;
        let mut present = 0usize;
        let mut slot = |cond: bool| -> f32 {
            let force = if cond {
                let i = present;
                present += 1;
                i >= spill_from
            } else {
                false
            };
            band_slot(cond, force, &mut rx, &mut left_next, &mut taken, pause, s)
        };
        let pw_x = slot(session_on);
        let tun_x = slot(tun_on);
        let sliders_x = slot(session_on);
        let upd_x = slot(upd_on);
        // The setup tile hides while a game captures or launches —
        // the dimmed app icon reads as noise over the band.
        let setup_x = slot(setup_on);
        let layout_x = slot(covers_a > 0.001);

        // Capture-settings toggle (Lacrima's ToggleRenderOptions) — the
        // sliders glyph; only exists while a session captures.
        if !sliders_x.is_nan() {
            let rb = Rect::from_center_size(Pos2::new(sliders_x, cy), Vec2::splat(60.0 * s));
            let r = if interactive {
                ui.interact(rb, ui.scope_id().with("emu-render"), Sense::click())
            } else {
                ui.interact(rb, ui.scope_id().with("emu-render"), Sense::hover())
            }
            .on_hover_text("Capture Settings");
            if r.clicked() {
                emu.render_open = !emu.render_open;
            }
            if r.hovered() {
                ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
            }
            transport::icon_sliders(&painter, rb, emu.render_open, alpha);
        }

        // Input-tunnel toggle — while lit, clicks/keys inside the frame
        // reach the emulator's hidden window so its own dialogs are
        // usable in the captured stream. On Linux the same applies when
        // the session runs embedded in the nested compositor — an
        // external-window fallback owns its input itself.
        let tun_ok = if cfg!(windows) {
            true
        } else {
            emu.session.as_ref().is_some_and(|s| s.embedded())
        };
        if tun_ok && !tun_x.is_nan() {
            let tb = Rect::from_center_size(Pos2::new(tun_x, cy), Vec2::splat(60.0 * s));
            let r = if interactive {
                ui.interact(tb, ui.scope_id().with("emu-tun"), Sense::click())
            } else {
                ui.interact(tb, ui.scope_id().with("emu-tun"), Sense::hover())
            }
            .on_hover_text(if emu.input_tun {
                "Stop Controlling Emulator (Esc)"
            } else {
                "Control Emulator — clicks and keys reach the game"
            });
            if r.clicked() {
                emu.toggle_input_tunnel();
            }
            if r.hovered() {
                ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
            }
            transport::icon_pointer(&painter, tb, emu.input_tun, alpha);
        }

        // Skipped-update icon — reopens the parked update prompt for
        // the active section (its stored subtitle still describes the
        // found version bump).
        if !upd_x.is_nan() {
            let ub = Rect::from_center_size(Pos2::new(upd_x, cy), Vec2::splat(60.0 * s));
            let r = if interactive {
                ui.interact(ub, ui.scope_id().with("emu-update"), Sense::click())
            } else {
                ui.interact(ub, ui.scope_id().with("emu-update"), Sense::hover())
            }
            .on_hover_text(upd_sub.clone().unwrap_or_else(|| "Update available".into()));
            if r.clicked() {
                if let (Some(k), Some(sub)) = (upd_key.clone(), upd_sub.clone()) {
                    emu.upd_key = k;
                    emu.upd_subtitle = sub;
                    emu.upd_sel = 0;
                    emu.upd_open = true;
                }
            }
            if r.hovered() {
                ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
            }
            transport::icon_update(&painter, ub, alpha);
        }

        // Handler-setup launch (LaunchCurrentSectionHandlerSetup) —
        // spawns the configured emulator with no game so the user can
        // reach its own settings. Disabled while a session runs or a
        // launch is in flight (Lacrima's CanLaunch… guard).
        let setup_exe = emu.setup_exe(cfg);
        let builtin = emu.active_handler(cfg).is_some_and(|h| is_builtin_handler(&h));
        // Built-in: full-strength icon, but no click — nothing to launch.
        let setup_ok = setup_exe.is_some() && !setup_x.is_nan();
        // The handler's own exe icon (ExtractIconEx → 48px) inside a
        // rounded-rect button like Lacrima's setup tile — hidden
        // entirely while a game captures/launches (`setup_x` is NaN),
        // dimmed otherwise when unavailable. The texture stays warm
        // so the tile pops back fully rendered.
        if builtin {
            // Built into AES — the app's own icon.
            if emu.handler_icon_key.as_deref() != Some(BUILTIN_ICON_KEY) {
                emu.handler_icon_key = Some(BUILTIN_ICON_KEY.to_string());
                let size = aes_icon_size();
                emu.handler_icon = (size[0] * size[1] > 0).then(|| {
                    crate::shared_tex::load_tex(
                        ui.ctx(),
                        "handler-icon",
                        egui::ColorImage::from_rgba_unmultiplied(size, &aes_icon_rgba()),
                        egui::TextureOptions::LINEAR,
                    )
                });
            }
        } else if let Some(p) = &setup_exe {
            let key = p.to_string_lossy().into_owned();
            if emu.handler_icon_key.as_deref() != Some(key.as_str()) {
                emu.handler_icon_key = Some(key);
                emu.handler_icon = crate::exe_icon::load(p).map(|img| {
                    crate::shared_tex::load_tex(
                        ui.ctx(),
                        "handler-icon",
                        img,
                        egui::TextureOptions::LINEAR,
                    )
                });
            }
        }
        if !setup_x.is_nan() {
            let sb = Rect::from_center_size(Pos2::new(setup_x, cy), Vec2::splat(60.0 * s));
            let r = if interactive && setup_ok {
                ui.interact(sb, ui.scope_id().with("emu-setup"), Sense::click())
            } else {
                ui.interact(sb, ui.scope_id().with("emu-setup"), Sense::hover())
            }
            .on_hover_text(if builtin {
                "Built into AES".to_string()
            } else if setup_ok {
                "Open Emulator Settings".to_string()
            } else {
                "Open Emulator Settings — no emulator configured".to_string()
            });
            if r.clicked() {
                if let Some(exe) = &setup_exe {
                    let kind = handler_kind(emu.active_handler(cfg).as_deref());
                    if let Err(e) = xenia::launch_setup(&exe.to_string_lossy(), kind) {
                        emu.notice = Some(e);
                    }
                }
            }
            if r.hovered() && setup_ok {
                ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
            }
            // The built-in AES icon is informational, not unavailable —
            // full strength even though it doesn't click.
            let icon_a = alpha * if setup_ok || builtin { 1.0 } else { 0.45 };
            let bgr = sb.shrink(4.0 * s);
            painter.rect_filled(
                bgr,
                CornerRadius::same((9.0 * s) as u8),
                Color32::from_rgb(0x2D, 0x2D, 0x2D).gamma_multiply(icon_a),
            );
            painter.rect_stroke(
                bgr,
                CornerRadius::same((9.0 * s) as u8),
                Stroke::new(s.max(1.0), Color32::from_white_alpha((40.0 * icon_a) as u8)),
                StrokeKind::Inside,
            );
            // The icon fills most of the button — Lacrima's setup tile is
            // icon-dominant, not a chip in a big button.
            let ir = bgr.shrink(6.0 * s);
            if let Some(tex) = &emu.handler_icon {
                painter.image(
                    tex.id(),
                    ir,
                    Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                    Color32::WHITE.gamma_multiply(icon_a),
                );
            } else {
                // Fallback — a gear: hub circle + eight spokes, line-art style.
                let c = Color32::from_gray(170).gamma_multiply(icon_a);
                let stroke = Stroke::new(2.4 * s, c);
                let ctr = ir.center();
                let r_out = ir.height() * 0.42;
                let r_in = ir.height() * 0.28;
                painter.circle_stroke(ctr, ir.height() * 0.16, stroke);
                for i in 0..8 {
                    let a = i as f32 * std::f32::consts::FRAC_PI_4;
                    painter.add(Shape::line_segment(
                        [
                            ctr + Vec2::new(a.cos() * r_in, a.sin() * r_in),
                            ctr + Vec2::new(a.cos() * r_out, a.sin() * r_out),
                        ],
                        stroke,
                    ));
                }
            }
        }

        // Session controls — Lacrima's IsEmulatorRunning button set:
        // left adds the viewport toggle (switch list ⇄ game), the center
        // holds pause/play (process suspend/resume), and the right adds
        // the Close-Emulator power button at the far end.
        let mut toggle_viewport = false;
        let mut toggle_pause = false;
        let mut close_emu = false;
        if let Some(session) = &emu.session {
            // Viewport toggle — directly right of the albums toggle
            // (same 110px button spacing the right cluster uses),
            // clamped off the pause zone above.
            let vp = Rect::from_center_size(Pos2::new(vp_cx, cy), Vec2::splat(60.0 * s));
            let r = if interactive {
                ui.interact(vp, ui.scope_id().with("emu-viewport"), Sense::click())
            } else {
                ui.interact(vp, ui.scope_id().with("emu-viewport"), Sense::hover())
            }
            .on_hover_text(if emu.viewport_dismissed {
                "Back to Game"
            } else {
                "Switch to List"
            });
            toggle_viewport = r.clicked();
            if r.hovered() {
                ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
            }
            transport::icon_viewport(&painter, vp, !emu.viewport_dismissed, alpha);

            // Center pause/play — NtSuspendProcess/NtResumeProcess, the
            // glyph is Lacrima's circled bars/triangle.
            let pp = pause;
            let r = if interactive {
                ui.interact(pp, ui.scope_id().with("emu-pause"), Sense::click())
            } else {
                ui.interact(pp, ui.scope_id().with("emu-pause"), Sense::hover())
            }
            .on_hover_text(if session.is_paused() {
                "Resume Emulator"
            } else {
                "Pause Emulator"
            });
            toggle_pause = r.clicked();
            if r.hovered() {
                ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
            }
            transport::icon_play(&painter, pp, !session.is_paused(), alpha);

            // Close Emulator — the power glyph at the right end of the
            // band (CloseEmulatorCommand), next to the layout icon which
            // slides one slot left to make room.
            let pw = Rect::from_center_size(Pos2::new(pw_x, cy), Vec2::splat(60.0 * s));
            let r = if interactive {
                ui.interact(pw, ui.scope_id().with("emu-close"), Sense::click())
            } else {
                ui.interact(pw, ui.scope_id().with("emu-close"), Sense::hover())
            }
            .on_hover_text("Close Emulator");
            close_emu = r.clicked();
            if r.hovered() {
                ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
            }
            transport::icon_power(&painter, pw, alpha);
        }
        if toggle_viewport {
            emu.toggle_viewport();
        }
        if toggle_pause {
            if let Some(session) = &emu.session {
                session.set_paused(!session.is_paused());
            }
        }
        if close_emu {
            emu.request_close();
        }

        // Right: the cover-layout cycle (Margin 0,0,50,0) — persists
        // Emulation.CoverLayoutMode, independent of the music band's
        // Carousel.LayoutMode (Lacrima binds one global CoverLayoutMode
        // to both). While a session runs it makes room for the power
        // button (Lacrima's right StackPanel order: layout … power …
        // volume).
        // Hidden (no slot) while the game screen shows.
        if !layout_x.is_nan() {
            let btn = Rect::from_center_size(Pos2::new(layout_x, cy), Vec2::splat(60.0 * s));
            let r = if interactive && covers_on {
                ui.interact(btn, ui.scope_id().with("emu-layout"), Sense::click())
            } else {
                ui.interact(btn, ui.scope_id().with("emu-layout"), Sense::hover())
            }
            .on_hover_text("Cover Layout");
            if r.clicked() {
                cfg.cover_layout_mode = (cfg.cover_layout_mode + 1) % 3;
                emu.settings_dirty = true;
            }
            if r.hovered() {
                ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
            }
            transport::icon_layout(&painter, btn, cfg.cover_layout_mode.min(2), alpha * covers_a);
        }

        // Row 2 — the section strip slides down out of view while the
        // band holds (same trick as the music album row).
        if list_t > 0.001 {
            let slide = row_rect.translate(Vec2::new(
                0.0,
                (1.0 - list_t) * (content.max.y - row_rect.min.y),
            ));
            match emu.row.ui(
                ui,
                slide,
                &mut emu.sections,
                alpha * list_t,
                interactive && list_t > 0.999,
                s,
                false,
                false,
            ) {
                // Like the music album row: a single click only selects
                // the tile — opening a section requires a double-click.
                // The payload is the tile's `emu:` dir — resolved back
                // to a position here (the row may render a filtered
                // subset, so indices don't survive the round trip).
                album_row::Action::Opened(dir) => {
                    if let Some(i) = emu
                        .sections
                        .iter()
                        .position(|s| s.dir.to_string_lossy() == dir)
                    {
                        // Load the section's persisted games into the card
                        // view on first activation — the key travels on the
                        // tile's `emu:` dir so reordering can't miskey it.
                        emu.activate_section(i, cfg);
                    }
                }
                _ => {}
            }
            // A landed section reorder persists (Lacrima's AlbumOrder) —
            // the strip restores this order next launch. The loaded-
            // section marker follows its key across the permutation so
            // `active` can't end up pointing at the wrong console.
            if emu.row.take_order_dirty() {
                cfg.section_order = emu.sections.iter().map(section_key).collect();
                if let Some(key) = emu.loaded_key.clone() {
                    emu.active = emu.sections.iter().position(|s| section_key(s) == key);
                }
                emu.settings_dirty = true;
            }
        }

        // Item search pill docked top-right (RomSearch — same slot as the
        // music view's item search). Lacrima hides the search box while
        // the capture layer is up — it fades with the rest of the chrome.
        if cap_a < 0.999 {
            emu.search.ui(
                ui,
                content.max.x - 30.0 * s,
                content.min.y + 26.0 * s,
                "Search",
                true,
                false,
                alpha * (1.0 - cap_a),
                interactive && cap_a < 0.05,
                s,
            );
        }

        // The capture render-options panel (Lacrima's
        // RenderOptionsOverlay) — slides in from the right over the
        // item area only; the icon band and section strip stay
        // visible like the global settings overlay keeps its chrome.
        let item_area = Rect::from_min_max(content.min, Pos2::new(content.max.x, band.min.y));
        let n64_rows = matches!(emu.session, Some(Session::N64(_))) && emu.loaded_key.as_deref() == Some(N64_SECTION);
        if render_panel(
            ui,
            &mut emu.render_open,
            &mut emu.render,
            emu.session.is_some(),
            emu.cap_shader.as_ref(),
            n64_rows,
            item_area,
            alpha,
            interactive,
            s,
        ) {
            emu.render_dirty = true;
            // A new section default reaches a game without its own choice.
            if let Some(ns) = emu.session.as_ref().and_then(Session::n64) {
                ns.set_accessory(n64::accessory_choice(emu_meta::n64_accessory(&ns.game), emu.render.n64_accessory));
            }
        }
    } // !chrome_hidden

    // The ROM metadata editor paints last — above the cards, the
    // strip and the search pill.
    if emu.editor.is_open() {
        emu.editor.ui(ui, content, s);
        // A save rewrites the sidecars — refresh the card's title +
        // cover (and the section tile when it wears the first cover).
        if let Some(saved) = emu.editor.take_saved() {
            if let Some(t) = emu_meta::cached_title(&saved) {
                emu.cards.apply_info(
                    &saved,
                    &library::TrackInfo {
                        title: t,
                        artist: String::new(),
                        album: String::new(),
                        number: None,
                        cover_url: None,
                        duration: None,
                    },
                );
            }
            let cov = emu_meta::cover_path(&saved);
            if cov.exists() {
                let src = library::CoverSrc::File(cov);
                emu.row.invalidate_cover(&src);
                emu.cards.set_cover(&saved, src);
            } else {
                // Cover removed — back to the console art fallback.
                emu.row
                    .invalidate_cover(&library::CoverSrc::File(cov.clone()));
                if let Some(fb) = emu.fallback_cover() {
                    emu.cards.set_cover(&saved, fb);
                }
            }
            emu.refresh_section_covers(cfg);
        }
    }
    // The Xenia overlays paint above everything else in the view.
    if emu.patches.is_open() {
        emu.patches.ui(ui, content, s);
    }
    if emu.cfg_ov.is_open() {
        emu.cfg_ov.ui(ui, content, s);
    }
    if emu.rpcs3_patches.is_open() {
        emu.rpcs3_patches.ui(ui, content, s);
    }
    if emu.shad_patches.is_open() {
        emu.shad_patches.ui(ui, content, s);
    }
    if emu.shad_cheats.is_open() {
        emu.shad_cheats.ui(ui, content, s);
    }
    if emu.cemu_packs.is_open() {
        emu.cemu_packs.ui(ui, content, s);
    }
    if emu.prof_prompt.is_open() {
        if let Some(Some(name)) = emu.prof_prompt.ui(ui, content, s) {
            emu.notice = Some(match xenia_storage(cfg) {
                Some(root) => match xenia_profile::create(&root, &name) {
                    Ok(_) => {
                        format!("Xenia profile \"{name}\" created — it will sign in on launch.")
                    }
                    Err(e) => format!("Failed to create the Xenia profile: {e}"),
                },
                None => "Failed to create the Xenia profile — no storage root.".into(),
            });
        }
    }

    // Update-available prompt — the same confirm dialog the
    // fullscreen-exit/delete prompts use. Update swaps it into a
    // progress/status view that stays up until the worker finishes;
    // Skip parks an update icon in the band for the section.
    if emu.upd_open || emu.upd_vis > 0.001 {
        let dt = ui.ctx().input(|i| i.stable_dt);
        emu.upd_vis = (emu.upd_vis + dt / if emu.upd_open { 0.18 } else { -0.14 })
            .clamp(0.0, 1.0);
        let (upd_key, upd_subtitle) = (emu.upd_key.clone(), emu.upd_subtitle.clone());
        if emu.upd_job.is_none() {
            match crate::confirm_overlay(
                ui,
                content,
                "Update available",
                &upd_subtitle,
                "Update",
                "Skip",
                &mut emu.upd_sel,
                s,
                emu.upd_vis,
                emu.upd_open,
                "emu-upd",
            ) {
                crate::DialogAction::Confirm => {
                    emu.upd_skipped.remove(&upd_key);
                    if let Some(spec) = handler_spec(&upd_key) {
                        // A shared handler (RetroArch, Dolphin) may
                        // already be downloading under a sibling
                        // section's key — never run two installs of
                        // the same emulator into the same directory.
                        if !emu.dl.values().any(|j| j.handler == spec.handler) {
                            let shared = (spec.download)();
                            emu.upd_job = Some(shared.clone());
                            emu.dl.insert(
                                upd_key.clone(),
                                DlJob {
                                    handler: spec.handler,
                                    name: spec.name,
                                    cores: None,
                                    shared,
                                },
                            );
                            emu.dl_msg.remove(&upd_key);
                        } else {
                            emu.upd_open = false;
                        }
                    }
                }
                crate::DialogAction::Cancel => {
                    emu.upd_open = false;
                    emu.upd_skipped.insert(upd_key, upd_subtitle);
                }
                crate::DialogAction::None => {}
            }
        } else {
            // Running phase — same veil/dialog dressing, but a
            // progress bar + status line; closes itself on success,
            // shows the error + Close on failure.
            let (stage, frac, done) = emu
                .upd_job
                .as_ref()
                .map(|j| {
                    let p = j.lock().unwrap_or_else(|e| e.into_inner());
                    (p.stage.clone(), p.frac, p.done.clone())
                })
                .unwrap_or_default();
            let name = handler_spec(&upd_key).map(|sp| sp.name).unwrap_or(upd_key.as_str());
            match upd_progress_overlay(
                ui,
                content,
                &format!("Updating {name}"),
                &stage,
                frac,
                done.as_ref().is_some_and(|d| d.is_ok()),
                done.as_ref().and_then(|d| d.as_ref().err().map(|e| e.as_str())),
                s,
                emu.upd_vis,
            ) {
                UpdPhase::Running => {}
                UpdPhase::Closed => {
                    // Success — fade out; a failure's Close lands here
                    // too, keeping the band icon so it can be retried.
                    let failed = done.as_ref().is_some_and(|d| d.is_err());
                    emu.upd_open = false;
                    emu.upd_job = None;
                    if failed {
                        emu.upd_skipped.insert(upd_key, upd_subtitle);
                    }
                }
            }
            ui.ctx().request_repaint();
        }
        ui.ctx().request_repaint();
    }
}

/// The update prompt's running phase.
pub(crate) enum UpdPhase {
    /// Still downloading/installing — keep the dialog up.
    Running,
    /// Finished and acknowledged (auto on success, Close on error).
    Closed,
}

/// Progress view for a running emulator update — same veil + scaled
/// dialog dressing as `confirm_overlay`, but a status line and a
/// progress bar instead of buttons. Success closes on its own; a
/// failure swaps the bar for the error + a Close button.
pub(crate) fn upd_progress_overlay(
    ui: &mut egui::Ui,
    rect: Rect,
    title: &str,
    stage: &str,
    frac: f32,
    succeeded: bool,
    err: Option<&str>,
    s: f32,
    vis: f32,
) -> UpdPhase {
    let painter = ui.painter().clone();
    painter.rect_filled(
        rect,
        CornerRadius::ZERO,
        Color32::from_black_alpha((170.0 * vis) as u8),
    );
    let pop = 0.94 + 0.06 * vis;
    let dlg = Rect::from_center_size(rect.center(), Vec2::new(420.0 * s, 170.0 * s) * pop);
    let dr = CornerRadius::same((14.0 * s).round() as u8);
    painter.rect_filled(dlg, dr, Color32::from_black_alpha((240.0 * vis) as u8));
    painter.rect_stroke(
        dlg,
        dr,
        Stroke::new(1.0, Color32::from_white_alpha((70.0 * vis) as u8)),
        StrokeKind::Inside,
    );
    painter.text(
        Pos2::new(dlg.center().x, dlg.min.y + 36.0 * s * pop),
        Align2::CENTER_CENTER,
        title,
        FontId::proportional(20.0 * s),
        Color32::WHITE.gamma_multiply(vis),
    );
    painter.text(
        Pos2::new(dlg.center().x, dlg.min.y + 66.0 * s * pop),
        Align2::CENTER_CENTER,
        if err.is_some() { "Update failed" } else { stage },
        FontId::proportional(13.0 * s),
        Color32::from_gray(190).gamma_multiply(vis),
    );
    if let Some(err) = err {
        // Failure — clipped error line above a centered Close button.
        let clip = Rect::from_min_max(
            Pos2::new(dlg.min.x + 20.0 * s, dlg.min.y + 82.0 * s),
            Pos2::new(dlg.max.x - 20.0 * s, dlg.min.y + 104.0 * s),
        );
        painter.with_clip_rect(clip).text(
            clip.center(),
            Align2::CENTER_CENTER,
            err,
            FontId::proportional(11.0 * s),
            Color32::from_rgb(0xE0, 0x70, 0x70).gamma_multiply(vis),
        );
        let b = Rect::from_center_size(
            Pos2::new(dlg.center().x, dlg.min.y + 126.0 * s * pop),
            Vec2::new(140.0 * s, 38.0 * s),
        );
        let resp = ui.interact(b, ui.scope_id().with("emu-upd-close"), Sense::click());
        if resp.hovered() {
            ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
        }
        let br = CornerRadius::same((8.0 * s).round() as u8);
        painter.rect_filled(
            b,
            br,
            Color32::from_gray(if resp.hovered() { 70 } else { 50 }).gamma_multiply(vis),
        );
        painter.rect_stroke(
            b,
            br,
            Stroke::new(1.0, Color32::from_white_alpha((120.0 * vis) as u8)),
            StrokeKind::Inside,
        );
        painter.text(
            b.center(),
            Align2::CENTER_CENTER,
            "Close",
            FontId::proportional(15.0 * s),
            Color32::WHITE.gamma_multiply(vis),
        );
        return if resp.clicked() { UpdPhase::Closed } else { UpdPhase::Running };
    }
    if succeeded {
        return UpdPhase::Closed;
    }
    // Progress bar — same track/fill styling as the settings card's.
    let track = Rect::from_min_size(
        Pos2::new(dlg.min.x + 40.0 * s, dlg.min.y + 118.0 * s * pop),
        Vec2::new(dlg.width() - 80.0 * s, 8.0 * s),
    );
    painter.rect_filled(track, CornerRadius::same(4), Color32::from_gray(50).gamma_multiply(vis));
    painter.rect_filled(
        Rect::from_min_size(track.min, Vec2::new(track.width() * frac.clamp(0.0, 1.0), track.height())),
        CornerRadius::same(4),
        Color32::from_rgb(0x1E, 0x6B, 0x3A).gamma_multiply(vis),
    );
    UpdPhase::Running
}

/// Overlay header title — the resolved/custom title when present,
/// else the cleaned file stem.
fn rom_title(p: &Path) -> String {
    emu_meta::cached_title(p)
        // A cached 3DS product code is a stale scan artifact — the
        // resolver heals it, but headers shouldn't flash it meanwhile.
        .filter(|t| !emu_meta::looks_like_3ds_product_code(t))
        .or_else(|| {
            p.file_stem()
                .and_then(|s| s.to_str())
                .map(|s| emu_meta::display_title(s))
        })
        .unwrap_or_else(|| p.display().to_string())
}

/// Resolve the Xenia storage root for the overlays — the configured
/// launcher's directory first (or a managed install when unset).
fn xenia_storage(cfg: &settings::Emulation) -> Option<PathBuf> {
    let configured = cfg
        .emulators
        .get(XENIA_HANDLER)
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    let launcher = configured.filter(|p| p.exists()).or_else(emu_dl::xenia_exe);
    xenia_cfg::storage_root(launcher.as_deref().and_then(|p| p.parent()))
}

/// Resolve the RPCS3 emulator directory for the patches overlay —
/// Lacrima's `ResolveEmulatorDirectory`: prefer the AES-managed
/// install when it already holds the patch DB, else the configured
/// launcher's directory, else the managed dir anyway.
fn rpcs3_storage(cfg: &settings::Emulation) -> Option<PathBuf> {
    let managed = emu_dl::rpcs3_dir();
    let configured = cfg
        .emulators
        .get(RPCS3_HANDLER)
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .filter(|p| p.exists())
        .and_then(|p| p.parent().map(|d| d.to_path_buf()));
    let managed_has_db = managed
        .as_ref()
        .is_some_and(|m| m.join("patches").join("patch.yml").is_file());
    if managed_has_db {
        return managed;
    }
    configured.or(managed)
}

/// Resolve the shadPS4 emulator directory — the dir holding the exe
/// (`user/` under it carries patches/cheats). Lacrima's
/// ResolveShadPs4EmulatorDirectory semantics: the configured
/// launcher's dir first (upgraded off qtlauncher via
/// resolve_exe_path), else the managed install.
fn shadps4_storage(cfg: &settings::Emulation) -> Option<PathBuf> {
    let configured = cfg
        .emulators
        .get(SHADPS4_HANDLER)
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .filter(|p| p.exists())
        .map(|p| shadps4::resolve_exe_path(&p));
    let exe = configured.or_else(emu_dl::shadps4_exe);
    exe.and_then(|p| p.parent().map(|d| d.to_path_buf()))
}

/// Resolve the Cemu emulator directory for the graphic-packs overlay
/// — `CemuPathsService.ResolveEmulatorDirectory`: the configured
/// launcher's directory first, else the managed install.
fn cemu_storage(cfg: &settings::Emulation) -> Option<PathBuf> {
    let configured = cfg
        .emulators
        .get(CEMU_HANDLER)
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .filter(|p| p.exists())
        .and_then(|p| p.parent().map(|d| d.to_path_buf()));
    configured.or_else(|| emu_dl::cemu_dir().filter(|d| d.is_dir()))
}

/// Destination rect + UV for a captured frame in `rect`, blended by
/// `crop_t`: 0 = pure aspect-fit, 1 = aspect-fill covering `rect`.
/// The UV is NOT blended — it's the centre-crop matching `dest`'s
/// actual aspect, so the sampled region and the draw rect always
/// agree: zero distortion at every point of the transition (blending
/// a fixed-shape uv against an animating dest squashes the frame —
/// the "jumping" artifact).
///
/// `stretch` is Lacrima's SelectedStretch: 0 Uniform (aspect-fit),
/// 1 UniformToFill (crop to cover — crop_t pinned to 1 by the
/// caller), 2 Fill (stretch to `rect`, aspect ignored). `pillar` is
/// RemoveArcadePillarboxBars: measured left/right black-bar insets
/// in frame px (0,0 when off or none detected) — the sampled window
/// shrinks to the content between them.
/// `force` is the aspect-menu override: `Some(a)` shapes `dest` to
/// `a` while `eff` (the real content aspect) keeps driving the
/// center-crop — the sampled region is the middle `a`-aspect slice
/// of the frame. The game window itself is NEVER resized (a hidden
/// window's renderer can die on SetWindowPos and never come back —
/// the display-side crop is also instantly reversible, which a dead
/// swapchain was not). `None` = the frame's own aspect.
/// `disp` is the full frame's intended display aspect for
/// non-square-pixel sources (`FrameSlot::aspect` — PSX native modes
/// display at 4:3 no matter the pixel width); `0.0` = square pixels.
/// It corrects `eff` so the whole frame still maps to `dest` —
/// unlike `force`, nothing is cropped away.
pub(crate) fn frame_dest_uv(
    rect: Rect,
    fw: usize,
    fh: usize,
    crop_t: f32,
    stretch: u8,
    pillar: (f32, f32),
    force: Option<f64>,
    disp: f32,
) -> (Rect, Rect) {
    let (pl, pr) = pillar;
    let fwf = fw as f32;
    let fhf = fh as f32;
    // Pixel-aspect correction: how much the display stretches each
    // frame pixel horizontally (PSX 640x240 → 0.5 → 4:3 display).
    let par = if disp > 0.0 { disp * fhf / fwf } else { 1.0 };
    let cw = (fwf - pl - pr).max(1.0);
    let eff = cw / fhf * par; // content display aspect
    let dasp = force.unwrap_or(eff as f64).max(0.01) as f32;
                        // Pillar window in uv: [wl, wr] horizontally, full height.
    let wl = (pl / fwf).clamp(0.0, 0.5);
    let wr = (1.0 - pr / fwf).clamp(0.5, 1.0);
    let ww = wr - wl;
    let cx = (wl + wr) * 0.5;
    if stretch == 2 {
        // Fill — the frame covers `rect`, aspect ignored (the uv
        // still honours the pillar crop so it doesn't re-appear).
        let uv = Rect::from_min_max(Pos2::new(wl, 0.0), Pos2::new(wr, 1.0));
        return (rect, uv);
    }
    let fit = (rect.width() / (fhf * dasp)).min(rect.height() / fhf);
    let fit_dest =
        Rect::from_center_size(rect.center(), Vec2::new(fhf * dasp * fit, fhf * fit));
    let dest = lerp_rect(fit_dest, rect, crop_t);
    let d = dest.width() / dest.height();
    let uw = (d / eff).min(1.0) * ww;
    let uh = (eff / d).min(1.0);
    let uv = Rect::from_min_max(
        Pos2::new(cx - uw / 2.0, 0.5 - uh / 2.0),
        Pos2::new(cx + uw / 2.0, 0.5 + uh / 2.0),
    );
    (dest, uv)
}

/// Non-client chrome correction for the cloak-path kinds (Decomp,
/// Dolphin, Cemu, Eden): the captured frame is the window's visible
/// bounds — title bar and borders included — but game content and
/// input live in the client rect. Returns `(content_w, content_h,
/// pillar_in_client_px, client_subrect_uv)` so the fit aspect uses
/// the client size, pillar insets shift into client space, and the
/// returned sub-rect composes a content-space uv into frame space
/// (`uv_in_frame`) — chrome is never sampled. Identity `(fw, fh,
/// pillar, None)` for borderless windows or unreadable geometry —
/// the restyle-free equivalent of Lacrima's caption strip, with no
/// calls into a possibly-busy game thread.
pub(crate) fn client_frame_fit(
    session: Option<&xenia::Session>,
    fw: usize,
    fh: usize,
    pillar: (f32, f32),
) -> (usize, usize, (f32, f32), Option<Rect>) {
    match session.and_then(|s| s.client_frame()) {
        Some(cf) => client_frame_fit_of(cf, fw, fh, pillar),
        None => (fw, fh, pillar, None),
    }
}

/// The pure half of `client_frame_fit` — split out for tests. `cf` is
/// `Session::client_frame`'s `(frame_w, frame_h, off_x, off_y,
/// client_w, client_h)` in window px.
fn client_frame_fit_of(
    cf: (f32, f32, f32, f32, f32, f32),
    fw: usize,
    fh: usize,
    pillar: (f32, f32),
) -> (usize, usize, (f32, f32), Option<Rect>) {
    let (w, h, ox, oy, cw, ch) = cf;
    // A mid-resize/minimized window can report a frame that doesn't
    // contain its client rect — draw the raw frame rather than crop
    // to garbage. (2px tolerance for DWM rounding.)
    if ox < 0.0 || oy < 0.0 || ox + cw > w + 2.0 || oy + ch > h + 2.0 {
        return (fw, fh, pillar, None);
    }
    // Borderless/full-client → the compose is an identity; report it
    // as `None` so callers skip the extra rect math entirely.
    let sub = if ox <= 0.5 && oy <= 0.5 && (w - cw).abs() <= 1.5 && (h - ch).abs() <= 1.5 {
        None
    } else {
        Some(Rect::from_min_size(
            Pos2::new(ox / w, oy / h),
            Vec2::new(cw / w, ch / h),
        ))
    };
    // Frame-space pillar insets shift by the client's left/top
    // (right inset by the trailing non-client strip).
    let pl = (pillar.0 - ox).max(0.0);
    let pr = (pillar.1 - (w - ox - cw)).max(0.0);
    (cw as usize, ch as usize, (pl, pr), sub)
}

/// Compose a content-space uv into frame space through a sub-rect —
/// `inner` samples the client area, the result samples the frame.
pub(crate) fn uv_in_frame(sub: Rect, inner: Rect) -> Rect {
    Rect::from_min_size(
        Pos2::new(
            sub.min.x + inner.min.x * sub.width(),
            sub.min.y + inner.min.y * sub.height(),
        ),
        Vec2::new(inner.width() * sub.width(), inner.height() * sub.height()),
    )
}

/// Per-view tunnel state the shared forwarder reads/writes — the
/// emulation and re/decomp views carry the same fields, so the
/// bundle hands them over without duplicating the message plumbing.
pub(crate) struct TunIo<'a> {
    pub on: &'a mut bool,
    /// `(dest, uv)` — the frame's draw mapping, refreshed per draw.
    pub map: Option<(Rect, Rect)>,
    /// Frame pixel size — the Linux coord space; Windows uses the
    /// window's client rect instead.
    #[allow(dead_code)] // read only in the cfg(not(windows)) tunnel
    pub frame: Option<(f64, f64)>,
    pub buttons: &'a mut u8,
    pub mods: &'a mut u8,
    pub sent: &'a mut u32,
    pub dbg: &'a mut Option<String>,
}

/// The embedded core's input path — there is no emulator window to
/// PostMessage into, so while `input_tun` owns the session the pad
/// bitmask is fed straight from egui key state. Key layout mirrors
/// the core's own frontends (arrows = D-pad, Z/X/A/S =
/// ✕/○/□/△, Q/W/E/R = L1/R1/L2/R2, Enter = Start,
/// Backspace = Select, Tab = fast-forward). The consume list is the
/// PostMessage tunnel's plus the pad keys, so game input can't also
/// fire app shortcuts underneath.
/// "3m ago"-style age for the savestate menu.
fn state_age_label(d: std::time::Duration) -> String {
    let s = d.as_secs();
    match s {
        0..=59 => "just now".to_string(),
        60..=3599 => format!("{}m ago", s / 60),
        3600..=86_399 => format!("{}h ago", s / 3600),
        _ => format!("{}d ago", s / 86_400),
    }
}

fn psx_pad_input(
    ui: &egui::Ui,
    session: &mut psx::Session,
    active: bool,
    sent: &mut u32,
    note: &mut Option<(String, std::time::Instant)>,
) {
    // Pump gilrs every frame regardless of the active gate — its
    // button state only refreshes on next_event, and connect/
    // disconnect notes must fire while paused or tunnel-off too.
    if let Some(n) = session.gamepad.pump() {
        *note = Some((n, std::time::Instant::now()));
    }
    let pad_bits = session.gamepad.bits();
    if !active {
        session.set_pad_bits(0);
        session.set_turbo(false);
        return;
    }
    let (bits, turbo) = pad_keys(ui);
    // F9: write the next few GPU frames to %TEMP%es_psx_dumps so a
    // rendering glitch can be replayed offline.
    if ui.input(|i| i.key_pressed(egui::Key::F9)) {
        psx::request_dump(4);
        *note = Some(("Saving GPU frame dump…".to_string(), std::time::Instant::now()));
    }
    state_keys(ui, &*session, note);
    let bits = bits | pad_bits;
    *sent += bits.count_ones();
    session.set_pad_bits(bits);
    session.set_turbo(turbo);
    consume_pad_keys(ui);
}

/// Keyboard → PSX-pad bits (active-high `aruanpsx::buttons`) plus the
/// Tab fast-forward flag. Shared by both embedded cores — the CPS
/// session remaps the same bits onto its arcade panel.
fn pad_keys(ui: &egui::Ui) -> (u16, bool) {
    use aruanpsx::buttons as b;
    ui.input(|i| {
        let d = |k: egui::Key| i.keys_down.contains(&k);
        let mut bits = 0u16;
        for (k, m) in [
            (egui::Key::ArrowUp, b::UP),
            (egui::Key::ArrowDown, b::DOWN),
            (egui::Key::ArrowLeft, b::LEFT),
            (egui::Key::ArrowRight, b::RIGHT),
            (egui::Key::Z, b::CROSS),
            (egui::Key::X, b::CIRCLE),
            (egui::Key::A, b::SQUARE),
            (egui::Key::S, b::TRIANGLE),
            (egui::Key::Q, b::L1),
            (egui::Key::W, b::R1),
            (egui::Key::E, b::L2),
            (egui::Key::R, b::R2),
            (egui::Key::Enter, b::START),
            (egui::Key::Backspace, b::SELECT),
        ] {
            if d(k) {
                bits |= m;
            }
        }
        (bits, d(egui::Key::Tab))
    })
}

/// While an embedded core owns input, its keys must not fire app
/// shortcuts underneath.
fn consume_pad_keys(ui: &egui::Ui) {
    // Same shortcut suppression as the PostMessage tunnel — while
    // the game owns input, app shortcuts must not fire underneath.
    // Esc stays: it releases the tunnel via the global chain.
    ui.ctx().input_mut(|i| {
        i.consume_key(egui::Modifiers::NONE, egui::Key::Backspace);
        i.consume_key(egui::Modifiers::NONE, egui::Key::F12);
        i.consume_key(egui::Modifiers::CTRL, egui::Key::F);
        for k in [egui::Key::F5, egui::Key::F6, egui::Key::F7, egui::Key::F9] {
            i.consume_key(egui::Modifiers::NONE, k);
        }
        for k in [
            egui::Key::ArrowUp,
            egui::Key::ArrowDown,
            egui::Key::ArrowLeft,
            egui::Key::ArrowRight,
        ] {
            i.consume_key(egui::Modifiers::CTRL, k);
            i.consume_key(egui::Modifiers::NONE, k);
        }
        for k in [
            egui::Key::Z,
            egui::Key::X,
            egui::Key::A,
            egui::Key::S,
            egui::Key::Q,
            egui::Key::W,
            egui::Key::E,
            egui::Key::R,
            egui::Key::Enter,
            egui::Key::Tab,
        ] {
            i.consume_key(egui::Modifiers::NONE, k);
        }
    });
}

/// F5 save / F7 load the quick slot, F6 cycles it (1..=9) — both
/// embedded cores; the worker's result message becomes the note.
fn state_keys(
    ui: &egui::Ui,
    session: &dyn StateSlots,
    note: &mut Option<(String, std::time::Instant)>,
) {
    let (f5, f6, f7) = ui.input(|i| {
        (
            i.key_pressed(egui::Key::F5),
            i.key_pressed(egui::Key::F6),
            i.key_pressed(egui::Key::F7),
        )
    });
    if f6 {
        let n = session.quick_slot() % psx::STATE_SLOTS + 1;
        session.set_quick_slot(n);
        *note = Some((format!("State slot {n}"), std::time::Instant::now()));
    }
    if f5 {
        session.request_state(psx::StateReq::Save(session.quick_slot()));
    }
    if f7 {
        session.request_state(psx::StateReq::Load(session.quick_slot()));
    }
    if let Some(m) = session.take_state_msg() {
        *note = Some((m, std::time::Instant::now()));
    }
}

/// The embedded CPS-1 core's input — same keys/pads as the PSX core
/// (Z/X/A = buttons 1-3, Enter = start, Backspace = coin) plus the
/// MAME/FBNeo coin/start keys 5/1; gamepad Select = coin, Start =
/// start; same savestate keys.
fn cps_pad_input(
    ui: &egui::Ui,
    session: &mut cps::Session,
    active: bool,
    sent: &mut u32,
    note: &mut Option<(String, std::time::Instant)>,
) {
    if let Some(n) = session.gamepad.pump() {
        *note = Some((n, std::time::Instant::now()));
    }
    let pad_bits = session.gamepad.bits();
    if !active {
        session.set_pad_bits(0);
        session.set_turbo(false);
        return;
    }
    let (mut bits, turbo) = pad_keys(ui);
    // MAME/FBNeo defaults on top of the shared map: 5 = coin,
    // 1 = 1P start (Backspace/Enter still work).
    ui.input(|i| {
        if i.keys_down.contains(&egui::Key::Num5) {
            bits |= aruanpsx::buttons::SELECT;
        }
        if i.keys_down.contains(&egui::Key::Num1) {
            bits |= aruanpsx::buttons::START;
        }
    });
    // F9: debug dump of the current frame (state + layers + report)
    // to %TEMP%/aes_cps_dumps — the path follows as a note.
    if ui.input(|i| i.key_pressed(egui::Key::F9)) {
        session.request_dump();
        *note = Some(("Saving debug dump…".to_string(), std::time::Instant::now()));
    }
    state_keys(ui, &*session, note);
    let bits = bits | pad_bits;
    *sent += bits.count_ones();
    session.set_pad_bits(bits);
    session.set_turbo(turbo);
    consume_pad_keys(ui);
    ui.ctx().input_mut(|i| {
        i.consume_key(egui::Modifiers::NONE, egui::Key::Num5);
        i.consume_key(egui::Modifiers::NONE, egui::Key::Num1);
    });
}

/// The embedded NES's pad: the shared keyboard/gamepad map (Z / X = B /
/// A, Enter / Backspace = Start / Select), F9 for a debug dump and
/// Ctrl+R for the console's reset button.
fn nes_pad_input(
    ui: &egui::Ui,
    session: &mut nes::Session,
    active: bool,
    sent: &mut u32,
    note: &mut Option<(String, std::time::Instant)>,
) {
    if let Some(n) = session.gamepad.pump() {
        *note = Some((n, std::time::Instant::now()));
    }
    let pad_bits = session.gamepad.bits();
    if !active {
        session.set_pad_bits(0);
        session.set_turbo(false);
        return;
    }
    let (bits, turbo) = pad_keys(ui);
    // F9: debug dump of the current frame (state + views + report) to
    // %TEMP%/aes_nes_dumps — the path follows as a note.
    if ui.input(|i| i.key_pressed(egui::Key::F9)) {
        session.request_dump();
        *note = Some(("Saving debug dump…".to_string(), std::time::Instant::now()));
    }
    if ui.input(|i| i.modifiers.command && i.key_pressed(egui::Key::R)) {
        session.request_reset();
        *note = Some(("Reset".to_string(), std::time::Instant::now()));
    }
    state_keys(ui, &*session, note);
    let bits = bits | pad_bits;
    *sent += bits.count_ones();
    session.set_pad_bits(bits);
    session.set_turbo(turbo);
    consume_pad_keys(ui);
}

/// The embedded SNES's pad: the shared keyboard/gamepad map (Z / X / A /
/// S = B / A / Y / X, Q / W = L / R, Enter / Backspace = Start / Select),
/// F9 for a debug dump and Ctrl+R for the console's reset button.
fn snes_pad_input(
    ui: &egui::Ui,
    session: &mut snes::Session,
    active: bool,
    sent: &mut u32,
    note: &mut Option<(String, std::time::Instant)>,
) {
    if let Some(n) = session.gamepad.pump() {
        *note = Some((n, std::time::Instant::now()));
    }
    let pad_bits = session.gamepad.bits();
    if !active {
        session.set_pad_bits(0);
        session.set_turbo(false);
        return;
    }
    let (bits, turbo) = pad_keys(ui);
    // F9: debug dump of the current frame (state + views + report) to
    // %TEMP%/aes_snes_dumps — the path follows as a note.
    if ui.input(|i| i.key_pressed(egui::Key::F9)) {
        session.request_dump();
        *note = Some(("Saving debug dump…".to_string(), std::time::Instant::now()));
    }
    if ui.input(|i| i.modifiers.command && i.key_pressed(egui::Key::R)) {
        session.request_reset();
        *note = Some(("Reset".to_string(), std::time::Instant::now()));
    }
    state_keys(ui, &*session, note);
    let bits = bits | pad_bits;
    *sent += bits.count_ones();
    session.set_pad_bits(bits);
    session.set_turbo(turbo);
    consume_pad_keys(ui);
}

/// The embedded 3DS's pad: the shared keyboard/gamepad buttons (X / Z /
/// S / A = A / B / X / Y, Q / W = L / R, Enter / Backspace = Start /
/// Select, arrows = D-pad) and the gamepad's left stick as the circle
/// pad.
fn n3ds_pad_input(
    ui: &egui::Ui,
    session: &mut n3ds::Session,
    active: bool,
    (map, armed): (Option<(Rect, Rect)>, &mut bool),
    sent: &mut u32,
    note: &mut Option<(String, std::time::Instant)>,
) {
    if let Some(n) = session.gamepad.pump() {
        *note = Some((n, std::time::Instant::now()));
    }
    if !active {
        session.set_pad(0, (0, 0));
        session.set_touch(None);
        session.set_turbo(false);
        *armed = false;
        return;
    }
    // The mouse is the stylus: held primary button on the bottom screen,
    // pressed where nothing else (a combo box list, a menu) covers it.
    let (pressed, down, pos) =
        ui.input(|i| (i.pointer.primary_pressed(), i.pointer.primary_down(), i.pointer.latest_pos()));
    let free = pos.is_some_and(|p| crate::input_gate::pointer_free(ui.ctx(), ui.layer_id(), p));
    let held = crate::input_gate::held_gesture(armed, pressed, down, free);
    let touch = match (held, pos, map) {
        (true, Some(p), Some(m)) => n3ds_touch_at(session.layout(), m, p),
        _ => None,
    };
    session.set_touch(touch);
    let (keys, turbo) = pad_keys(ui);
    if ui.input(|i| i.key_pressed(egui::Key::F9)) {
        session.request_dump();
        *note = Some(("Saving debug dump…".to_string(), std::time::Instant::now()));
    }
    let bits = keys | session.gamepad.digital();
    let (left, _) = session.gamepad.sticks();
    *sent += bits.count_ones();
    session.set_pad(n3ds::pad_buttons(bits), n3ds_circle(left));
    session.set_turbo(turbo);
    consume_pad_keys(ui);
    state_keys(ui, &*session, note);
}

/// The gamepad's left stick (-1..1, up positive — `Gamepad::sticks`) as
/// the 3DS circle pad (-0x9C..0x9C, +y up). Both sides are up-positive:
/// negating y inverted up/down in every game (ALBW walked backwards).
fn n3ds_circle([x, y]: [f32; 2]) -> (i16, i16) {
    let axis = |v: f32| (v.clamp(-1.0, 1.0) * 156.0) as i16;
    (axis(x), axis(y))
}

/// The cover-layout cycle for the game screen's fade `cap_a` (0 = cover
/// list, 1 = game screen): its opacity, and whether it takes clicks. It
/// belongs to the cover list only and fades out while the game screen is
/// up; the album-list toggle is not affected and always shows.
fn cover_controls(cap_a: f32) -> (f32, bool) {
    ((1.0 - cap_a).clamp(0.0, 1.0), cap_a < 0.5)
}

/// The game context menu's "Shader" submenu: None plus every capture
/// shader, the current one ticked. Returns true when the choice changed.
/// Shared by every game view (emulation sections and Re/Decomp).
pub(crate) fn shader_menu(
    ui: &mut egui::Ui,
    shaders: Option<&cap_shader::CaptureShader>,
    current: &mut String,
) -> bool {
    let Some(names) = shaders.map(|c| c.names().to_vec()) else {
        return false;
    };
    let mut changed = false;
    ui.menu_button("Shader", |ui| {
        egui::ScrollArea::vertical().max_height(360.0).show(ui, |ui| {
            let choices = std::iter::once((String::new(), "None".to_string()))
                .chain(names.into_iter().map(|n| (n.clone(), n)));
            for (name, label) in choices {
                if ui.selectable_label(*current == name, label).clicked() {
                    if *current != name {
                        *current = name;
                        changed = true;
                    }
                    ui.close();
                }
            }
        });
    });
    changed
}

/// Shortest gap between two section-tile cover refreshes while covers
/// stream in.
const SECTION_COVER_EVERY: std::time::Duration = std::time::Duration::from_millis(500);

/// A screen point to a 3DS bottom-screen pixel, through the drawn
/// picture's rect and uv (`EmuView::tun_map`) and the screen layout.
fn n3ds_touch_at(
    (layout, swapped): (retro_layout::Layout, bool),
    (dest, uv): (Rect, Rect),
    p: Pos2,
) -> Option<(u16, u16)> {
    if !dest.contains(p) {
        return None;
    }
    let u = uv.min.x + (p.x - dest.min.x) / dest.width() * uv.width();
    let v = uv.min.y + (p.y - dest.min.y) / dest.height() * uv.height();
    n3ds::touch_point(layout, swapped, u, v)
}

/// The embedded GBA's pad: the shared keyboard/gamepad map (X / Z = A /
/// B, Q / W = L / R, Enter / Backspace = Start / Select), F9 for a debug
/// dump and Ctrl+R for a power cycle.
fn gba_pad_input(
    ui: &egui::Ui,
    session: &mut gba::Session,
    active: bool,
    sent: &mut u32,
    note: &mut Option<(String, std::time::Instant)>,
) {
    if let Some(n) = session.gamepad.pump() {
        *note = Some((n, std::time::Instant::now()));
    }
    let pad_bits = session.gamepad.bits();
    if !active {
        session.set_pad_bits(0);
        session.set_turbo(false);
        return;
    }
    let (bits, turbo) = pad_keys(ui);
    if ui.input(|i| i.key_pressed(egui::Key::F9)) {
        session.request_dump();
        *note = Some(("Saving debug dump…".to_string(), std::time::Instant::now()));
    }
    if ui.input(|i| i.modifiers.command && i.key_pressed(egui::Key::R)) {
        session.request_reset();
        *note = Some(("Reset".to_string(), std::time::Instant::now()));
    }
    state_keys(ui, &*session, note);
    let bits = bits | pad_bits;
    *sent += bits.count_ones();
    session.set_pad_bits(bits);
    session.set_turbo(turbo);
    consume_pad_keys(ui);
}

/// The embedded Mega Drive's pad: the shared keyboard/gamepad map
/// (`genesis::pad_inputs`: A / Z / X = A / B / C, Q / S / W = X / Y / Z,
/// Enter / Backspace = Start / Mode), F9 for a debug dump and Ctrl+R for
/// the console's reset button.
fn md_pad_input(
    ui: &egui::Ui,
    session: &mut genesis::Session,
    active: bool,
    sent: &mut u32,
    note: &mut Option<(String, std::time::Instant)>,
) {
    if let Some(n) = session.gamepad.pump() {
        *note = Some((n, std::time::Instant::now()));
    }
    let pad_bits = session.gamepad.bits();
    if !active {
        session.set_pad_bits(0);
        session.set_turbo(false);
        return;
    }
    let (bits, turbo) = pad_keys(ui);
    if ui.input(|i| i.key_pressed(egui::Key::F9)) {
        session.request_dump();
        *note = Some(("Saving debug dump…".to_string(), std::time::Instant::now()));
    }
    if ui.input(|i| i.modifiers.command && i.key_pressed(egui::Key::R)) {
        session.request_reset();
        *note = Some(("Reset".to_string(), std::time::Instant::now()));
    }
    state_keys(ui, &*session, note);
    let bits = bits | pad_bits;
    *sent += bits.count_ones();
    session.set_pad_bits(bits);
    session.set_turbo(turbo);
    consume_pad_keys(ui);
}

/// The embedded N64's pad: arrows / the left stick steer the analog
/// stick, I J K L / the right stick are the C buttons, the rest follows
/// `n64::pad_from`; F9 = debug dump, Ctrl+R = the console's reset button.
fn n64_pad_input(
    ui: &egui::Ui,
    session: &mut n64::Session,
    active: bool,
    (rumble_on, rumble_strength): (bool, f32),
    sent: &mut u32,
    note: &mut Option<(String, std::time::Instant)>,
) {
    use aruannex::n64::button as nb;
    if let Some(n) = session.gamepad.pump() {
        *note = Some((n, std::time::Instant::now()));
    }
    // Rumble Pak → the pads' motors, only while the game is being played
    // (not paused, the view up and the window focused).
    let live = active && ui.input(|i| i.focused) && !session.is_paused();
    let level = n64::rumble_strength(session.rumble_level(), rumble_on, rumble_strength, live);
    session.gamepad.set_rumble(level);
    if !active {
        session.set_pad(aruannex::n64::Pad::default());
        session.set_turbo(false);
        return;
    }
    let (keys, turbo) = pad_keys(ui);
    let keys_c = ui.input(|i| {
        let mut c = 0u16;
        for (k, m) in [
            (egui::Key::I, nb::C_UP),
            (egui::Key::K, nb::C_DOWN),
            (egui::Key::J, nb::C_LEFT),
            (egui::Key::L, nb::C_RIGHT),
        ] {
            if i.keys_down.contains(&k) {
                c |= m;
            }
        }
        c
    });
    if ui.input(|i| i.key_pressed(egui::Key::F9)) {
        session.request_dump();
        *note = Some(("Saving debug dump…".to_string(), std::time::Instant::now()));
    }
    if ui.input(|i| i.modifiers.command && i.key_pressed(egui::Key::R)) {
        session.request_reset();
        *note = Some(("Reset".to_string(), std::time::Instant::now()));
    }
    state_keys(ui, &*session, note);
    let (left, right) = session.gamepad.sticks();
    let pad = n64::pad_from(&n64::HostInput { keys, keys_c, pad: session.gamepad.digital(), left, right });
    *sent += pad.buttons.count_ones();
    session.set_pad(pad);
    session.set_turbo(turbo);
    consume_pad_keys(ui);
    ui.ctx().input_mut(|i| {
        for k in [egui::Key::I, egui::Key::J, egui::Key::K, egui::Key::L] {
            i.consume_key(egui::Modifiers::NONE, k);
        }
    });
}

/// Display name of an N64 accessory choice (`n64::ACC_*`).
fn n64_accessory_name(choice: u8) -> &'static str {
    match choice {
        n64::ACC_PAK => "Controller Pak",
        n64::ACC_RUMBLE => "Rumble Pak",
        n64::ACC_NONE => "None",
        _ => "Auto",
    }
}

/// The input tunnel — the emulator window is parked invisible and
/// offscreen, so focus-based input can't reach it. While
/// `input_tun` is on, every pointer/key event over the frame rect is
/// re-mapped through the same dest→uv transform the draw used and
/// posted into the emulator's WndProc (client coords), so its own
/// UI — sign-in dialogs, menus, text fields — is fully usable in
/// the captured stream. LMB/MMB/wheel/keys forward; RMB keeps the
/// app context menu and Esc releases the tunnel (it never reaches
/// the game — see the Esc chain in main.rs).
#[cfg(windows)]
pub(crate) fn tunnel_input(
    ui: &egui::Ui,
    session: Option<&xenia::Session>,
    io: TunIo<'_>,
    active: bool,
) {
    if !*io.on || !active {
        return;
    }
    let Some((dest, uv)) = io.map else {
        *io.on = false;
        return;
    };
    let Some(session) = session else {
        *io.on = false;
        return;
    };
    if !matches!(session.status(), xenia::Status::Capturing) {
        return;
    }
    let Some((fw, fh, ox, oy, cw, ch)) = session.client_frame() else {
        *io.dbg = Some("no client rect".into());
        return;
    };
    *io.dbg = None;
    // egui point → emulator client pixel. `uv` is the sampled frame
    // window (pillar crops included) normalized 0..1 over the whole
    // captured frame — which includes the title bar for kinds that
    // keep their chrome, so the map works in window px and subtracts
    // the client offset instead of assuming frame == client.
    // Callers gate `dest.contains` themselves; the map clamps so
    // drags/releases that leave the frame still resolve to an edge.
    let map = |p: Pos2| -> Option<(i32, i32)> {
        if dest.width() <= 0.0 || dest.height() <= 0.0 {
            return None;
        }
        let p = Pos2::new(
            p.x.clamp(dest.min.x, dest.max.x),
            p.y.clamp(dest.min.y, dest.max.y),
        );
        let tx = (p.x - dest.min.x) / dest.width();
        let ty = (p.y - dest.min.y) / dest.height();
        // Frame fraction → window px → client px, clamped into the
        // client rect so clicks on captured chrome land on the edge
        // rather than at negative/overflowing coordinates.
        Some((
            ((uv.min.x + tx * uv.width()) * fw - ox)
                .round()
                .clamp(0.0, cw - 1.0) as i32,
            ((uv.min.y + ty * uv.height()) * fh - oy)
                .round()
                .clamp(0.0, ch - 1.0) as i32,
        ))
    };
    // Presses and the wheel only reach the game where no combo box
    // list or menu covers the picture.
    let free = ui
        .input(|i| i.pointer.latest_pos())
        .is_some_and(|p| crate::input_gate::pointer_free(ui.ctx(), ui.layer_id(), p));
    let btns = io.buttons;
    let mods = io.mods;
    let sent = io.sent;
    ui.input(|i| {
        // MK_* wParam flags (stable Win32 values — MK_SHIFT=0x04,
        // MK_CONTROL=0x08; the held-button bits match MK_LBUTTON/
        // MK_RBUTTON/MK_MBUTTON numbering).
        let mk = |b: u8, m: egui::Modifiers| -> usize {
            let mut w = b as usize;
            if m.shift {
                w |= 0x04;
            }
            if m.ctrl {
                w |= 0x08;
            }
            w
        };
        for ev in &i.events {
            match ev {
                egui::Event::PointerMoved(p) => {
                    // Hover feeds the emulator's UI even with no
                    // buttons; while dragging, clamp so drags that
                    // leave the frame still track.
                    let in_dest = dest.contains(*p);
                    if in_dest || *btns != 0 {
                        if let Some((x, y)) = map(*p) {
                            *sent +=
                                session.post_at(WM_MOUSEMOVE, WPARAM(mk(*btns, i.modifiers)), x, y)
                                    as u32;
                        }
                    }
                }
                egui::Event::PointerButton {
                    pos,
                    button,
                    pressed,
                    modifiers,
                } => {
                    // RMB keeps the app's session menu — the tunnel
                    // forwards LMB/MMB only.
                    let (down, up, bit) = match button {
                        egui::PointerButton::Primary => (WM_LBUTTONDOWN, WM_LBUTTONUP, 0x01u8),
                        egui::PointerButton::Middle => (WM_MBUTTONDOWN, WM_MBUTTONUP, 0x10u8),
                        _ => continue,
                    };
                    let held = *btns & bit != 0;
                    if *pressed {
                        *btns |= bit;
                    } else {
                        *btns &= !bit;
                    }
                    // Presses need a point inside the frame; releases
                    // always forward when the button was held so a
                    // drag-out can't leave it stuck.
                    if (*pressed && free && dest.contains(*pos)) || (!*pressed && held) {
                        if *pressed {
                            // Re-assert activation on every click
                            // (posted, not a real focus steal; same
                            // FIFO queue as the button so it lands
                            // first) — then WM_MOUSEACTIVATE, the
                            // handshake real clicks run before the
                            // button message. WndProcs that gate
                            // clicks on it (SDL's capture logic)
                            // need to see it.
                            session.send_activation();
                            // LOWORD=HTCLIENT(1), HIWORD=the mouse
                            // message that prompted it.
                            session.post(
                                WM_MOUSEACTIVATE,
                                WPARAM(0),
                                LPARAM(1 | ((down as isize) << 16)),
                            );
                        }
                        if let Some((x, y)) = map(*pos) {
                            *sent += session.post_at(
                                if *pressed { down } else { up },
                                WPARAM(mk(*btns, *modifiers)),
                                x,
                                y,
                            ) as u32;
                        }
                    }
                }
                egui::Event::MouseWheel {
                    unit,
                    delta,
                    modifiers,
                    ..
                } => {
                    if let Some(p) = i.pointer.latest_pos() {
                        if let Some((x, y)) = map(p) {
                            if !free || !dest.contains(p) {
                                continue;
                            }
                            // Wheel deltas are in 1/120 units in
                            // wParam's high word; screen coords in
                            // lParam.
                            let d = match unit {
                                egui::MouseWheelUnit::Line => delta.y * 40.0,
                                egui::MouseWheelUnit::Page => delta.y * 480.0,
                                _ => delta.y * 3.0,
                            }
                            .clamp(i16::MIN as f32, i16::MAX as f32)
                                as i16;
                            if d != 0 {
                                let (sx, sy) = session.client_to_screen(x, y);
                                *sent += session.post(
                                    WM_MOUSEWHEEL,
                                    WPARAM(((d as u16) as usize) << 16 | mk(*btns, *modifiers)),
                                    LPARAM(sx as isize & 0xFFFF | (sy as isize) << 16),
                                ) as u32;
                            }
                        }
                    }
                }
                egui::Event::Key {
                    key,
                    pressed,
                    repeat,
                    modifiers,
                    ..
                } => {
                    // Esc is the app's release key — never forwarded.
                    if *key == egui::Key::Escape {
                        continue;
                    }
                    let Some(vk) = xenia::key_vk(*key) else {
                        continue;
                    };
                    xenia::sync_mods(session, modifiers, mods);
                    *sent += session.post(
                        if *pressed { WM_KEYDOWN } else { WM_KEYUP },
                        WPARAM(vk as usize),
                        xenia::key_lparam(vk, *pressed, *repeat),
                    ) as u32;
                }
                egui::Event::Text(t) => {
                    for cu in t.encode_utf16() {
                        *sent += session.post(WM_CHAR, WPARAM(cu as usize), LPARAM(1)) as u32;
                    }
                }
                egui::Event::ModifiersChanged(m) => {
                    xenia::sync_mods(session, m, mods);
                }
                _ => {}
            }
        }
    });
    // While the game owns input the app's live shortcuts must not
    // also fire — Backspace would navigate back mid-game, F12 would
    // toggle fullscreen, Ctrl+F opens search, Ctrl+arrows seek the
    // player. They run after this view, so consuming here preempts
    // them; Esc is deliberately left — it releases the tunnel.
    ui.ctx().input_mut(|i| {
        i.consume_key(egui::Modifiers::NONE, egui::Key::Backspace);
        i.consume_key(egui::Modifiers::NONE, egui::Key::F12);
        i.consume_key(egui::Modifiers::CTRL, egui::Key::F);
        for k in [
            egui::Key::ArrowUp,
            egui::Key::ArrowDown,
            egui::Key::ArrowLeft,
            egui::Key::ArrowRight,
        ] {
            i.consume_key(egui::Modifiers::CTRL, k);
            i.consume_key(egui::Modifiers::NONE, k);
        }
    });
}

/// Linux input path — the emulator lives inside the nested compositor
/// (`Session::embedded`), so egui events translate to evdev codes and
/// ride the compositor's wl_seat straight to the client's surface.
/// Same toggle/geometry as the Windows PostMessage tunnel; the big
/// differences are evdev codes instead of VKs, axis values instead of
/// WM_MOUSEWHEEL deltas, and modifiers — egui reports them only via
/// ModifiersChanged, so their key events are synthesized on edges
/// (smithay's xkb updates and forwards wl_keyboard.modifiers itself).
#[cfg(not(windows))]
pub(crate) fn tunnel_input(
    ui: &egui::Ui,
    session: Option<&xenia::Session>,
    io: TunIo<'_>,
    active: bool,
) {
    use crate::emulation::wlcomp::WlInput;
    if !*io.on || !active {
        return;
    }
    let Some((dest, uv)) = io.map else {
        *io.on = false;
        return;
    };
    let Some(session) = session else {
        *io.on = false;
        return;
    };
    if !session.embedded() || !matches!(session.status(), xenia::Status::Capturing) {
        return;
    }
    // Surface-local coords equal captured pixels at buffer scale 1 —
    // the frame texture size is the client coordinate space.
    let Some((cw, ch)) = io.frame else {
        *io.dbg = Some("no frame yet".into());
        return;
    };
    *io.dbg = None;
    let map = |p: Pos2| -> Option<(f64, f64)> {
        if dest.width() <= 0.0 || dest.height() <= 0.0 {
            return None;
        }
        let p = Pos2::new(
            p.x.clamp(dest.min.x, dest.max.x),
            p.y.clamp(dest.min.y, dest.max.y),
        );
        let tx = (p.x - dest.min.x) / dest.width();
        let ty = (p.y - dest.min.y) / dest.height();
        Some((
            (uv.min.x + tx * uv.width()) as f64 * cw,
            (uv.min.y + ty * uv.height()) as f64 * ch,
        ))
    };
    // Presses and the wheel only reach the game where no combo box
    // list or menu covers the picture.
    let free = ui
        .input(|i| i.pointer.latest_pos())
        .is_some_and(|p| crate::input_gate::pointer_free(ui.ctx(), ui.layer_id(), p));
    let btns = io.buttons;
    let mods = io.mods;
    let sent = io.sent;
    // Synthesized modifier keys — ModifiersChanged only carries the
    // *new* state, so edges are detected against our shadow bitmask.
    // Bit layout mirrors the Windows tunnel (bit0 shift, bit1 ctrl,
    // bit2 alt, bit3 super).
    let send_mod = |session: &xenia::Session, mods: &mut u8, bit: u8, down: bool, code: u32| {
        let held = *mods & bit != 0;
        if down != held {
            if down {
                *mods |= bit;
            } else {
                *mods &= !bit;
            }
            session.send_input(WlInput::Key {
                code,
                pressed: down,
            });
        }
    };
    ui.input(|i| {
        for ev in &i.events {
            match ev {
                egui::Event::PointerMoved(p) => {
                    if dest.contains(*p) || *btns != 0 {
                        if let Some((x, y)) = map(*p) {
                            session.send_input(WlInput::PointerMotion { x, y });
                            *sent += 1;
                        }
                    }
                }
                egui::Event::PointerButton {
                    pos,
                    button,
                    pressed,
                    ..
                } => {
                    // RMB keeps the app's session menu — LMB/MMB/
                    // side-buttons forward as BTN_LEFT/MIDDLE/etc.
                    let (code, bit) = match button {
                        egui::PointerButton::Primary => (0x110, 0x01u8), // BTN_LEFT
                        egui::PointerButton::Middle => (0x112, 0x02u8), // BTN_MIDDLE
                        egui::PointerButton::Extra1 => (0x114, 0x04u8), // BTN_SIDE
                        egui::PointerButton::Extra2 => (0x115, 0x08u8), // BTN_EXTRA
                        _ => continue,
                    };
                    let held = *btns & bit != 0;
                    if *pressed {
                        *btns |= bit;
                    } else {
                        *btns &= !bit;
                    }
                    if (*pressed && free && dest.contains(*pos)) || (!*pressed && held) {
                        if map(*pos).is_some() {
                            session.send_input(WlInput::PointerButton {
                                button: code,
                                pressed: *pressed,
                            });
                            *sent += 1;
                        }
                    }
                }
                egui::Event::MouseWheel { delta, .. } => {
                    if let Some(p) = i.pointer.latest_pos() {
                        if free && dest.contains(p) {
                            session.send_input(WlInput::PointerAxis {
                                horizontal: delta.x as f64 * 15.0,
                                vertical: delta.y as f64 * 15.0,
                            });
                            *sent += 1;
                        }
                    }
                }
                egui::Event::Key {
                    key, pressed, ..
                } => {
                    // Esc is the app's release key — never forwarded.
                    if *key == egui::Key::Escape {
                        continue;
                    }
                    if let Some(code) = key_evdev(*key) {
                        session.send_input(WlInput::Key {
                            code,
                            pressed: *pressed,
                        });
                        *sent += 1;
                    }
                }
                egui::Event::ModifiersChanged(m) => {
                    send_mod(session, mods, 0x01, m.shift, 42); // KEY_LEFTSHIFT
                    send_mod(session, mods, 0x02, m.ctrl, 29); // KEY_LEFTCTRL
                    send_mod(session, mods, 0x04, m.alt, 56); // KEY_LEFTALT
                    send_mod(session, mods, 0x08, m.mac_cmd || m.command, 125); // KEY_LEFTMETA
                }
                // Text lands through the keycodes — wl_keyboard has no
                // char event; the client's xkb composes it.
                _ => {}
            }
        }
    });
    // Same shortcut suppression as the Windows tunnel — while the
    // emulator owns input, Backspace/F12/Ctrl+F/arrows must not fire
    // app shortcuts underneath. Esc stays — it releases the tunnel.
    ui.ctx().input_mut(|i| {
        i.consume_key(egui::Modifiers::NONE, egui::Key::Backspace);
        i.consume_key(egui::Modifiers::NONE, egui::Key::F12);
        i.consume_key(egui::Modifiers::CTRL, egui::Key::F);
        for k in [
            egui::Key::ArrowUp,
            egui::Key::ArrowDown,
            egui::Key::ArrowLeft,
            egui::Key::ArrowRight,
        ] {
            i.consume_key(egui::Modifiers::CTRL, k);
            i.consume_key(egui::Modifiers::NONE, k);
        }
    });
}

/// egui Key → evdev keycode (linux/input-event-codes.h). Named char
/// keys map to the physical key that produces them unshifted —
/// clients re-derive the shifted char through their own xkb state.
#[cfg(not(windows))]
fn key_evdev(key: egui::Key) -> Option<u32> {
    Some(match key {
        egui::Key::Escape => 1,
        egui::Key::Num1 | egui::Key::Exclamationmark => 2,
        egui::Key::Num2 => 3,
        egui::Key::Num3 => 4,
        egui::Key::Num4 => 5,
        egui::Key::Num5 => 6,
        egui::Key::Num6 => 7,
        egui::Key::Num7 => 8,
        egui::Key::Num8 => 9,
        egui::Key::Num9 => 10,
        egui::Key::Num0 => 11,
        egui::Key::Minus => 12,
        egui::Key::Equals | egui::Key::Plus => 13,
        egui::Key::Backspace => 14,
        egui::Key::Tab => 15,
        egui::Key::Q => 16,
        egui::Key::W => 17,
        egui::Key::E => 18,
        egui::Key::R => 19,
        egui::Key::T => 20,
        egui::Key::Y => 21,
        egui::Key::U => 22,
        egui::Key::I => 23,
        egui::Key::O => 24,
        egui::Key::P => 25,
        egui::Key::OpenBracket | egui::Key::OpenCurlyBracket => 26,
        egui::Key::CloseBracket | egui::Key::CloseCurlyBracket => 27,
        egui::Key::Enter => 28,
        egui::Key::A => 30,
        egui::Key::S => 31,
        egui::Key::D => 32,
        egui::Key::F => 33,
        egui::Key::G => 34,
        egui::Key::H => 35,
        egui::Key::J => 36,
        egui::Key::K => 37,
        egui::Key::L => 38,
        egui::Key::Semicolon | egui::Key::Colon => 39,
        egui::Key::Quote => 40,
        egui::Key::Backtick => 41,
        egui::Key::Backslash | egui::Key::Pipe => 43,
        egui::Key::Z => 44,
        egui::Key::X => 45,
        egui::Key::C => 46,
        egui::Key::V => 47,
        egui::Key::B => 48,
        egui::Key::N => 49,
        egui::Key::M => 50,
        egui::Key::Comma => 51,
        egui::Key::Period => 52,
        egui::Key::Slash | egui::Key::Questionmark => 53,
        egui::Key::Space => 57,
        egui::Key::F1 => 59,
        egui::Key::F2 => 60,
        egui::Key::F3 => 61,
        egui::Key::F4 => 62,
        egui::Key::F5 => 63,
        egui::Key::F6 => 64,
        egui::Key::F7 => 65,
        egui::Key::F8 => 66,
        egui::Key::F9 => 67,
        egui::Key::F10 => 68,
        egui::Key::F11 => 87,
        egui::Key::F12 => 88,
        egui::Key::F13 => 183,
        egui::Key::F14 => 184,
        egui::Key::F15 => 185,
        egui::Key::F16 => 186,
        egui::Key::F17 => 187,
        egui::Key::F18 => 188,
        egui::Key::F19 => 189,
        egui::Key::F20 => 190,
        egui::Key::F21 => 191,
        egui::Key::F22 => 192,
        egui::Key::F23 => 193,
        egui::Key::F24 => 194,
        egui::Key::Home => 102,
        egui::Key::ArrowUp => 103,
        egui::Key::PageUp => 104,
        egui::Key::ArrowLeft => 105,
        egui::Key::ArrowRight => 106,
        egui::Key::End => 107,
        egui::Key::ArrowDown => 108,
        egui::Key::PageDown => 109,
        egui::Key::Insert => 110,
        egui::Key::Delete => 111,
        _ => return None,
    })
}

/// Capture-side presentation state shared by the Emulation and
/// Re/Decomp views — stats-overlay bookkeeping plus the pillarbox
/// detect/crop state, so `draw_session`, `draw_capture`,
/// `draw_stats_overlay` and the pillar helpers run against either.
pub(crate) struct CapFx {
    /// Stats overlay — capture fps/frametime tracking and the
    /// rolling frametime ring for the graph.
    pub stats_instant: Option<std::time::Instant>,
    /// Last-seen `GpuState::arrived` — the fps delta is measured on
    /// the producer's delivery counter, not the displayed seq, so
    /// frames the drain skipped for a newer one still count.
    pub stats_seq: u64,
    pub stats_fps: f32,
    pub stats_ft_ms: f32,
    /// Frames and milliseconds of the stats window (exponentially
    /// decaying sums): fps and frame time both come from them.
    pub stats_frames: f32,
    pub stats_ms: f32,
    pub frametimes: std::collections::VecDeque<f32>,
    pub gpu_desc: Option<String>,
    /// Pillarbox auto-crop ("Remove side pillars") — measured bar
    /// insets in frame px. `cur` tweens toward `tgt`; `tgt` only
    /// moves after `stable` consecutive identical detections
    /// (Lacrima's 6-frame debounce).
    pub pillar_cur: (f32, f32),
    pub pillar_tgt: (u32, u32),
    pub pillar_last: (u32, u32),
    pub pillar_stable: u32,
    pub pillar_from: (f32, f32),
    pub pillar_prog: f32,
    /// User-locked crop — wins over detection (Lacrima's
    /// ArcadePillarboxCropResolver.IsLocked).
    pub pillar_lock: Option<(u32, u32, u32)>,
}

impl Default for CapFx {
    fn default() -> Self {
        Self {
            stats_instant: None,
            stats_seq: 0,
            stats_fps: 0.0,
            stats_ft_ms: 0.0,
            stats_frames: 0.0,
            stats_ms: 0.0,
            frametimes: std::collections::VecDeque::new(),
            gpu_desc: None,
            pillar_cur: (0.0, 0.0),
            pillar_tgt: (0, 0),
            pillar_last: (0, 0),
            pillar_stable: 0,
            pillar_from: (0.0, 0.0),
            pillar_prog: 1.0,
            pillar_lock: None,
        }
    }
}

/// Stats bookkeeping on newly arrived capture frames — capture fps
/// and the rolling frametime ring (Lacrima's PortalCaptureFps /
/// PortalFrametimeGraphGeometry). `arrived` is the producer's seq
/// delta since the last tick: the UI repaints at display-vs sync
/// rate while WGC can deliver faster, so a 120fps source on a 60Hz
/// UI carries arrived=2 per tick — counting ticks would report the
/// monitor's rate, not the capture's.
pub(crate) fn fx_stats_tick(fx: &mut CapFx, arrived: u64) {
    let now = std::time::Instant::now();
    if let Some(last) = fx.stats_instant.replace(now) {
        let dt = now.duration_since(last).as_secs_f32() * 1000.0;
        let ms = dt / arrived.max(1) as f32;
        // One ring entry per arrived frame (capped — a stalled tick
        // must not flood the graph with interpolated points).
        for _ in 0..arrived.min(8) {
            fx.frametimes.push_back(ms);
        }
        while fx.frametimes.len() > 240 {
            fx.frametimes.pop_front();
        }
        stats_add(fx, arrived, dt);
    }
}

/// `arrived` frames over `dt` ms into the overlay's fps / frame time.
/// Frames and time are summed over a decaying window: fps = frames /
/// time, frame time = time / frames. Averaging each tick's rate instead
/// (an average of 1 / dt) read high whenever frames landed unevenly on
/// the UI's ticks — "66.9 fps" beside "17.26 ms" for a 59.83 Hz 3DS on a
/// faster display.
fn stats_add(fx: &mut CapFx, arrived: u64, dt: f32) {
    const KEEP: f32 = 0.85;
    fx.stats_frames = fx.stats_frames * KEEP + arrived.max(1) as f32;
    fx.stats_ms = fx.stats_ms * KEEP + dt;
    fx.stats_ft_ms = fx.stats_ms / fx.stats_frames;
    fx.stats_fps = 1000.0 * fx.stats_frames / fx.stats_ms.max(0.01);
}

/// Whether pillarbox bars are detected on this session's frames.
/// Embedded cores (AruanCPSX/AruanPSX) publish exactly the game's
/// picture — there are no window bars to find, and dark intro/scene
/// frames read as bars: the crop shrank and grew the width all the
/// time. They only crop when the game has a locked crop.
pub(crate) fn pillar_detection_active(wanted: bool, embedded: bool, locked: bool) -> bool {
    wanted && (!embedded || locked)
}

/// Pillarbox detect + 6-frame debounce on a CPU-mirror frame —
/// a locked crop wins outright (EnforceLockedArcadeCrop), otherwise
/// the bars are measured (PillarboxBarDetector, aggressive profile)
/// and resolved before the debounce retargets the tween.
pub(crate) fn fx_pillar_detect(fx: &mut CapFx, buf: &[u8], w: usize, h: usize) {
    let det = if let Some((ll, lr, lfw)) = fx.pillar_lock {
        pillarbox::scale_locked(ll, lr, lfw, w as u32)
    } else {
        pillarbox::resolve(
            w as u32,
            pillarbox::detect(buf, w, h, pillarbox::Profile::Aggressive),
        )
    };
    let locked = fx.pillar_lock.is_some();
    if det == fx.pillar_last {
        fx.pillar_stable = fx.pillar_stable.saturating_add(1).min(60);
    } else {
        fx.pillar_last = det;
        fx.pillar_stable = 1;
    }
    if (locked || fx.pillar_stable >= 6) && det != fx.pillar_tgt {
        fx.pillar_tgt = det;
        fx.pillar_from = fx.pillar_cur;
        fx.pillar_prog = 0.0;
    }
}

/// The eased insets tween (`cur` → `tgt`, PillarboxCropAnimator)
/// plus the off-reset — disabling the option tweens the bars back
/// in instead of snapping the frame.
pub(crate) fn fx_pillar_tween(fx: &mut CapFx, active: bool, dt: f32, ctx: &egui::Context) {
    if fx.pillar_prog < 1.0 {
        fx.pillar_prog = (fx.pillar_prog + dt / 0.3).min(1.0);
        let e = crate::ease_out_cubic(fx.pillar_prog);
        let (fl, fr) = fx.pillar_from;
        fx.pillar_cur = (
            fl + (fx.pillar_tgt.0 as f32 - fl) * e,
            fr + (fx.pillar_tgt.1 as f32 - fr) * e,
        );
        if fx.pillar_prog < 1.0 {
            ctx.request_repaint();
        }
    }
    if !active && (fx.pillar_tgt != (0, 0) || fx.pillar_cur != (0.0, 0.0)) {
        fx.pillar_from = fx.pillar_cur;
        fx.pillar_tgt = (0, 0);
        fx.pillar_last = (0, 0);
        fx.pillar_stable = 0;
        fx.pillar_prog = 0.0;
    }
}

/// Live render adjustments for the zero-copy path — the GPU-side
/// shader/passthrough applies these since no CPU swizzle ran.
fn render_adjust(render: &settings::RenderOpts) -> (f32, f32, [f32; 4]) {
    let [r, g, b] = render.tint;
    (
        render.brightness,
        render.saturation,
        [r as f32 / 255.0, g as f32 / 255.0, b as f32 / 255.0, 1.0],
    )
}

/// SelectedCaptureAspectRatioKey → ratio — "handler" (or anything
/// unrecognized) means the frame's own aspect (no forced crop).
/// Pure mapping, needed on all platforms: the display-side aspect
/// crop consumes it, no window calls involved.
pub(crate) fn aspect_ratio_of(key: &str) -> Option<f64> {
    match key {
        "4:3" => Some(4.0 / 3.0),
        "16:9" => Some(16.0 / 9.0),
        "21:9" => Some(21.0 / 9.0),
        "32:9" => Some(32.0 / 9.0),
        "1:1" => Some(1.0),
        _ => None,
    }
}

/// How far the frame covers the view (0 = fit, 1 = fill and crop).
/// UniformToFill / Fill always cover; Uniform snaps to fill when the
/// frame is within 12% of the view's shape — except a picture whose
/// edges are content (`edges`: the composed 3DS screens, where a snap
/// cut the small screen off on wide windows).
pub(crate) fn fill_target(stretch: u8, eff: f32, dst: f32, edges: bool) -> f32 {
    match stretch {
        1 | 2 => 1.0,
        _ if edges => 0.0,
        _ => ((eff / dst - 1.0).abs() < 0.12) as u8 as f32,
    }
}

pub(crate) fn lerp_rect(a: Rect, b: Rect, t: f32) -> Rect {
    let l = |x: f32, y: f32| x + (y - x) * t;
    Rect::from_min_max(
        Pos2::new(l(a.min.x, b.min.x), l(a.min.y, b.min.y)),
        Pos2::new(l(a.max.x, b.max.x), l(a.max.y, b.max.y)),
    )
}

/// The capture presentation layer (Lacrima's
/// EmulatorCapturePresentationLayer): an opaque black backing + the
/// latest WGC frame aspect-fit + a centered status line while the
/// render window resolves. The whole layer paints at `alpha` — the
/// caller eases it for the list ⇄ game fade. No labels or search
/// chrome draw on top of a live capture.
fn draw_session(
    ui: &mut egui::Ui,
    painter: &egui::Painter,
    rect: Rect,
    target: Rect,
    emu: &mut EmuView,
    alpha: f32,
    s: f32,
    letterbox_fill: bool,
) {
    // Opaque backing — never a compositor hole, matching the
    // #FF000000 Border behind Lacrima's capture host.
    painter.rect_filled(rect, 0.0, Color32::BLACK.gamma_multiply(alpha));

    // Back-cover letterbox fill (DrawLetterboxBackground): the ROM's
    // "Back Cover" `.meta` payload — bar-cropped like the other web
    // art — UniformToFill'd under the frame so pillarbox/letterbox
    // area shows art. Kept through the fade-out once loaded.
    if letterbox_fill {
        if let Some(game) = emu.session.as_ref().map(|s| s.game().to_path_buf()) {
            if emu.letterbox_key.as_deref() != Some(game.as_path()) {
                emu.letterbox_key = Some(game);
                emu.letterbox_tex = emu
                    .letterbox_key
                    .as_deref()
                    .and_then(emu_meta::back_cover_path)
                    // `image::open` keys the decoder off the
                    // extension — `.k0` payloads need content
                    // sniffing (load_from_memory) instead.
                    .and_then(|p| std::fs::read(&p).ok())
                    .and_then(|b| image::load_from_memory(&b).ok())
                    .map(|img| {
                        let rgba = library::crop_black_bars(img).to_rgba8();
                        let (w, h) = rgba.dimensions();
                        crate::shared_tex::load_tex(
                            ui.ctx(),
                            "emu-letterbox",
                            egui::ColorImage::from_rgba_unmultiplied(
                                [w as usize, h as usize],
                                &rgba,
                            ),
                            egui::TextureOptions::LINEAR,
                        )
                    });
            }
        }
        if let Some(tex) = &emu.letterbox_tex {
            let uv = crate::tag_editor::cover_uv(
                Vec2::new(tex.size()[0] as f32, tex.size()[1] as f32),
                rect.size(),
            );
            painter.with_clip_rect(rect).image(
                tex.id(),
                rect,
                uv,
                Color32::WHITE.gamma_multiply(alpha),
            );
        }
    }
    // Lacrima's IsBackCoverLetterboxBackgroundActive: the fill only
    // shows where the frame's baked-in bars are cropped away, so an
    // active fill implies pillarbox detection even when "Remove side
    // pillars" is off (its effectiveEnableAutoCrop).
    let pillar_active = pillar_detection_active(
        emu.render.remove_pillars || (letterbox_fill && emu.letterbox_tex.is_some()),
        emu.session.as_ref().is_some_and(|s| s.embedded()),
        emu.fx.pillar_lock.is_some(),
    );

    let Some(session) = &emu.session else {
        emu.tun_map = None;
        // Session ended — the last frame (if any) still fades out.
        // The imported GPU ring stays alive (its wgpu textures hold
        // the shared allocation) so the zero-copy path fades too.
        let (fw, fh) = if let Some(g) = &emu.gpu_cap {
            (g.size[0] as usize, g.size[1] as usize)
        } else if let Some(t) = &emu.frame_tex {
            (t.size()[0], t.size()[1])
        } else {
            return;
        };
        // Session gone — keep the last client crop so the fade doesn't
        // flash window chrome back for a few frames.
        let (cw, ch, cu) = emu
            .client_uv
            .map(|r| {
                (
                    ((r.width() * fw as f32).max(1.0)) as usize,
                    ((r.height() * fh as f32).max(1.0)) as usize,
                    Some(r),
                )
            })
            .unwrap_or((fw, fh, None));
        let (dest, uv0) = frame_dest_uv(
            rect,
            cw,
            ch,
            emu.crop_t,
            emu.render.stretch,
            emu.fx.pillar_cur,
            aspect_ratio_of(&emu.render.aspect_key),
            emu.frame_aspect,
        );
        let uv = cu.map(|sub| uv_in_frame(sub, uv0)).unwrap_or(uv0);
        let seq = emu.frame_seq;
        let adjust = render_adjust(&emu.render);
        let cb = emu
            .gpu_cap
            .as_ref()
            .map(|gc| {
                (
                    gc.bgs[(seq % 3) as usize].clone(),
                    gc.fence.clone(),
                    gc.size,
                )
            })
            .and_then(|(bg, fence, size)| {
                emu.cap_shader.as_mut().and_then(|cs| {
                    cs.callback_gpu(
                        &emu.render.shader,
                        dest,
                        uv,
                        alpha,
                        size,
                        seq as f32,
                        ui.ctx().pixels_per_point(),
                        bg,
                        // The writer is gone — the fence was already
                        // signaled, but the wait is cheap + strictly
                        // correct cross-API ordering.
                        Some((fence, seq)),
                        adjust,
                    )
                })
            });
        match cb {
            Some(cb) => {
                painter.add(eframe::egui_wgpu::Callback::new_paint_callback(dest, cb));
            }
            None => {
                if let Some(tex) = &emu.frame_tex {
                    painter.image(tex.id(), dest, uv, Color32::WHITE.gamma_multiply(alpha));
                }
            }
        }
        return;
    };
    let status = session.status();
    let game_name = session
        .game()
        .file_stem()
        .map(|f| f.to_string_lossy().into_owned())
        .unwrap_or_else(|| "game".into());

    // Zero-copy import — the capture publishes a new ring generation
    // on every size change; a failed import pins the session to the
    // CPU mirror until a new generation appears. The capture side's
    // own failure (no ring at all) surfaces the same way.
    if emu.gpu_err.is_none() {
        if let Some(e) = session
            .gpu_state()
            .err
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
        {
            emu.gpu_err = Some(e);
        }
    }
    if emu.cap_shader.is_some() {
        let share = session
            .gpu_state()
            .share
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        if let Some(share) = share {
            if emu.gpu_cap.as_ref().map(|g| g.generation) != Some(share.generation)
                && emu.gpu_failed_gen != share.generation
            {
                match emu.cap_shader.as_mut().map(|cs| cs.import_share(&share)) {
                    Some(Ok(r)) => {
                        emu.gpu_cap = Some(r);
                        emu.gpu_failed_gen = 0;
                        emu.gpu_err = None;
                    }
                    Some(Err(e)) => {
                        emu.gpu_failed_gen = share.generation;
                        emu.gpu_err = Some(e);
                    }
                    None => {}
                }
            }
        }
    }
    // The capture's CPU readback only earns its keep when something
    // actually needs pixels there — display on the mirror path, or
    // pillarbox detection.
    session
        .render()
        .want_cpu
        .store(pillar_active || emu.gpu_cap.is_none(), Ordering::Relaxed);

    // Pull the newest captured frame — on the zero-copy path only the
    // ring seq matters (stats + shader FrameCount); on the CPU mirror
    // path the slot's pixels are swapped in and uploaded. Skipped
    // while the layer is fully faded out so hidden sessions don't
    // burn uploads.
    if alpha > 0.02 {
        let gpu_live = emu.gpu_cap.is_some();
        let mut new_seq: Option<u64> = None;
        // Embedded-PSX host-GPU path — the worker publishes an op
        // stream instead of CPU pixels while `hw_render` is engaged;
        // the latest merged batch moves to the view and the
        // `psx_gpu` renderer replays it into its scaled target.
        if let Some(px) = session.psx().filter(|s| s.hw_active()) {
            if let Some(f) = px.take_hw_frame() {
                new_seq = Some(f.seq);
                emu.psx_frame = Some(Arc::new(f));
            }
            emu.frame_aspect = psx::PSX_DISPLAY_ASPECT;
        }
        // The CPU slot is consumed when the display needs its pixels
        // (mirror path) or pillarbox detection does.
        if !gpu_live || pillar_active {
            // Swap the frame into `frame_buf` — the slot gets the old
            // buffer back so the capture thread's scratch<->slot
            // ping-pong stays allocation-free.
            let mut slot = session.frames().lock().unwrap_or_else(|p| p.into_inner());
            if slot.seq != emu.slot_seq
                && slot.w > 0
                && slot.h > 0
                && slot.rgba.len() == slot.w * slot.h * 4
            {
                let (w, h) = (slot.w, slot.h);
                std::mem::swap(&mut slot.rgba, &mut emu.frame_buf);
                let seq = slot.seq;
                emu.frame_aspect = slot.aspect;
                drop(slot);
                emu.slot_seq = seq;
                if !gpu_live {
                    let img = egui::ColorImage {
                        size: [w, h],
                        source_size: Vec2::new(w as f32, h as f32),
                        // Opaque frames — premult == unmult.
                        pixels: bytemuck::cast_slice::<u8, egui::Color32>(&emu.frame_buf).to_vec(),
                    };
                    match &mut emu.frame_tex {
                        Some(tex) if tex.size() == [w, h] => {
                            tex.set(img, egui::TextureOptions::LINEAR)
                        }
                        _ => {
                            emu.frame_tex = Some(crate::shared_tex::load_tex(
                                ui.ctx(),
                                "emu-capture",
                                img,
                                egui::TextureOptions::LINEAR,
                            ));
                        }
                    }
                    // The GPU shader path samples its own texture —
                    // upload the same frame straight from the staging
                    // buffer (dedup'd by seq inside).
                    if !emu.render.shader.is_empty() {
                        if let Some(cs) = &mut emu.cap_shader {
                            cs.upload_frame(seq, &emu.frame_buf, w as u32, h as u32);
                        }
                    }
                    new_seq = Some(seq);
                }
                // Remove-side-pillars: a locked per-ROM crop wins
                // outright (Lacrima's EnforceLockedArcadeCrop); otherwise
                // measure the frame's black bars (PillarboxBarDetector,
                // aggressive profile since AggressivePillarboxCrop ==
                // RemoveArcadePillarboxBars there) + the arcade resolver,
                // then the 6-stable-frame debounce before retargeting.
                if pillar_active {
                    // Locked crops enforce immediately — detection
                    // doesn't run on a locked resolver either.
                    fx_pillar_detect(&mut emu.fx, &emu.frame_buf, w, h);
                }
            }
        }
        // Zero-copy path — the ring's signaled seq IS the frame
        // counter (and the fence value to wait on before sampling).
        if gpu_live {
            let seq = session.gpu_state().seq.load(Ordering::Acquire);
            if seq != emu.frame_seq {
                new_seq = Some(seq);
            }
        }
        if let Some(seq) = new_seq {
            // Stats-overlay bookkeeping — capture-side fps and the
            // rolling frametime ring. The fps delta is measured on
            // the producer's `arrived` counter: it also counts the
            // frames the drain skipped for a newer one, which the
            // displayed seq delta cannot.
            let a = session.gpu_state().arrived.load(Ordering::Acquire);
            let arrived = a.saturating_sub(emu.fx.stats_seq).clamp(1, 64);
            emu.fx.stats_seq = a;
            emu.frame_seq = seq;
            fx_stats_tick(&mut emu.fx, arrived);
        }
    }

    // Ease the aspect-fill blend — the crop/letterbox glides instead
    // of snapping when the destination aspect crosses the ~12% fill
    // threshold (strip/band resizes, fullscreen transitions).
    // On the host-GPU path the "frame" is the display crop of the
    // core's scaled render target — report its native dims so the
    // dest/fit math sees the same shape the CPU path published.
    let frame_dims = if session.psx().is_some_and(|s| s.hw_active()) {
        emu.psx_frame.as_ref().map(|f| {
            (
                (f.crop.2.saturating_sub(f.crop.0)).max(1) as usize,
                (f.crop.3.saturating_sub(f.crop.1)).max(1) as usize,
            )
        })
    } else if let Some(g) = &emu.gpu_cap {
        Some((g.size[0] as usize, g.size[1] as usize))
    } else {
        emu.frame_tex.as_ref().map(|t| (t.size()[0], t.size()[1]))
    };
    let mut dbg_want_dt = None;
    if let Some((fw, fh)) = frame_dims {
        // The pillar crop replaces the frame's aspect with the
        // measured content's — the fill decision uses the debounced
        // TARGET insets so it can't flip mid-tween (crop_t bounce).
        // The display-aspect hint applies the same way it does in
        // frame_dest_uv — non-square-pixel cores fill/fit against
        // their display shape, not the pixel aspect.
        let par = if emu.frame_aspect > 0.0 {
            emu.frame_aspect * fh as f32 / fw as f32
        } else {
            1.0
        };
        let eff =
            ((fw as f32 - emu.fx.pillar_tgt.0 as f32 - emu.fx.pillar_tgt.1 as f32).max(1.0)) / fh as f32
                * par;
        // `want` uses the TARGET aspect, not the animating rect's —
        // otherwise it flips as the easing aspect sweeps through the
        // fill band mid-transition and crop_t reverses (the bounce).
        let dst = target.width() / target.height();
        let edges = emu.session.as_ref().is_some_and(|s| matches!(s, Session::N3ds(_)));
        let want = fill_target(emu.render.stretch, eff, dst, edges);
        let dt = ui.ctx().input(|i| i.stable_dt).min(0.1);
        // Tween the pillar insets toward the debounced target — off
        // tweens back to (0,0) so the bars slide back in.
        fx_pillar_tween(&mut emu.fx, pillar_active, dt, ui.ctx());
        // Fixed-duration cubic tween — same easing + duration as the
        // strip slide so the blend and the rect move in concert
        // (an exponential ease races ahead mid-transition and reads
        // as the two animations fighting).
        if want != emu.crop_target {
            emu.crop_from = emu.crop_t;
            emu.crop_target = want;
            emu.crop_prog = 0.0;
        }
        if emu.crop_prog < 1.0 {
            emu.crop_prog = (emu.crop_prog + dt / 0.55).min(1.0);
            let e = crate::ease_in_out_cubic(emu.crop_prog);
            emu.crop_t = emu.crop_from + (emu.crop_target - emu.crop_from) * e;
            if emu.crop_prog < 1.0 {
                ui.ctx().request_repaint();
            } else {
                emu.crop_t = emu.crop_target;
            }
        }
        dbg_want_dt = Some((want, dt));
    }

    if let Some((fw, fh)) = frame_dims {
        let (cw, ch, pillar, cu) = client_frame_fit(
            emu.session.as_ref().and_then(Session::external),
            fw,
            fh,
            emu.fx.pillar_cur,
        );
        let (dest, uv0) = frame_dest_uv(
            rect,
            cw,
            ch,
            emu.crop_t,
            emu.render.stretch,
            pillar,
            aspect_ratio_of(&emu.render.aspect_key),
            emu.frame_aspect,
        );
        let uv = cu.map(|sub| uv_in_frame(sub, uv0)).unwrap_or(uv0);
        emu.client_uv = cu;
        // The tunnel maps screen → frame → client through this same
        // transform — refresh it wherever the draw moved to.
        emu.tun_map = Some((dest, uv));
        // The zero-copy ring drives the draw when imported — the
        // newest signaled slot is sampled in place after the D3D12
        // queue waits on the cross-API fence. Otherwise the CPU
        // mirror path: named shader via PaintCallback or plain blit.
        let seq = emu.frame_seq;
        let adjust = render_adjust(&emu.render);
        // Embedded-PSX host-GPU path — replay the published op stream
        // into the scaled target and scanout the display crop, all
        // inside the paint callback. The CPU mirror/shader paths
        // below handle external captures and the PSX's own
        // 24bpp/native-scale frames.
        if let Some(px) = session.psx().filter(|s| s.hw_active()) {
            let cb = emu.psx_frame.clone().and_then(|frame| {
                let cs = emu.cap_shader.as_mut()?;
                let (dev, queue, fmt) = cs.wgpu_parts();
                // Recreate the renderer when the requested internal
                // scale changed — the scaled target's size is fixed
                // at construction.
                let want = px.hw_scale();
                let stale = emu.psx_hw.as_ref().is_none_or(|r| {
                    r.lock().unwrap_or_else(|p| p.into_inner()).scale() != want
                });
                if stale {
                    emu.psx_hw = Some(Arc::new(Mutex::new(psx_gpu::HwRenderer::new(
                        dev, queue, want, fmt,
                    ))));
                }
                emu.psx_hw.clone().and_then(|r| {
                    // A selected overlay shader samples a texture
                    // holding ONLY the display crop (opaque, filled
                    // in prepare) over uv 0..1 — the shaders'
                    // coordinate space must span the image itself,
                    // not a window into VRAM that moves with every
                    // buffer flip (see `HwRenderer::display_view`).
                    // Sizes stay native so tap math steps native px.
                    let shader_cb = if emu.render.shader.is_empty() {
                        None
                    } else {
                        let (x0, y0, x1, y1) = frame.crop;
                        let (cw, ch) = (x1.saturating_sub(x0), y1.saturating_sub(y0));
                        let view = r
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .display_view(cw, ch);
                        let uv = Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0));
                        let bg = cs.view_bind_group(&view);
                        cs.callback_tex(
                            &emu.render.shader,
                            dest,
                            uv,
                            alpha,
                            [cw, ch],
                            [cw, ch],
                            frame.seq as f32,
                            ui.ctx().pixels_per_point(),
                            bg,
                            adjust,
                        )
                    };
                    psx_gpu::PsxGpuCallback::new(
                        r,
                        frame,
                        px.tex_filter(),
                        px.true_color(),
                        true,
                        (adjust.0, adjust.1, adjust.2, alpha),
                        shader_cb,
                    )
                })
            });
            match cb {
                Some(cb) => {
                    painter.add(eframe::egui_wgpu::Callback::new_paint_callback(dest, cb));
                }
                None => {
                    if let Some(tex) = &emu.frame_tex {
                        painter.image(tex.id(), dest, uv, Color32::WHITE.gamma_multiply(alpha));
                    }
                }
            }
        } else {
        let cb = match emu.gpu_cap.as_ref().map(|gc| {
            (
                gc.bgs[(seq % 3) as usize].clone(),
                gc.fence.clone(),
                gc.size,
            )
        }) { Some((bg, fence, size)) => {
            emu.cap_shader.as_mut().and_then(|cs| {
                cs.callback_gpu(
                    &emu.render.shader,
                    dest,
                    uv,
                    alpha,
                    size,
                    seq as f32,
                    ui.ctx().pixels_per_point(),
                    bg,
                    Some((fence, seq)),
                    adjust,
                )
            })
        } _ => {
            emu.cap_shader.as_mut().and_then(|cs| {
                cs.callback(
                    &emu.render.shader,
                    dest,
                    uv,
                    alpha,
                    [fw as u32, fh as u32],
                    emu.frame_seq as f32,
                    ui.ctx().pixels_per_point(),
                )
            })
        }};
        match cb {
            Some(cb) => {
                // Must be the egui_wgpu::Callback wrapper — the
                // renderer downcasts the Arc to that exact type; a
                // bare PaintCallback shape is silently culled.
                painter.add(eframe::egui_wgpu::Callback::new_paint_callback(dest, cb));
            }
            None => {
                if let Some(tex) = &emu.frame_tex {
                    painter.image(tex.id(), dest, uv, Color32::WHITE.gamma_multiply(alpha));
                } else if emu.gpu_cap.is_some() {
                    // The interop path is live but its pipeline failed
                    // — surface it instead of a silent black frame.
                    emu.gpu_err = Some("capture pipeline build failed".to_string());
                }
            }
        }
        }
        if let (Some(f), Some((want, dt))) = (&mut emu.motion_log, dbg_want_dt) {
            use std::io::Write as _;
            let t = emu.motion_t0.elapsed().as_secs_f32();
            let _ = writeln!(
                f,
                "t={t:.3} dt={:.1}ms rect={:.0}x{:.0} dest={:.0}x{:.0} crop={:.2} want={want}",
                dt * 1000.0,
                rect.width(),
                rect.height(),
                dest.width(),
                dest.height(),
                emu.crop_t,
            );
        }
    }

    // First launch of a QSound set / Pang! 3: the worker is recovering
    // the sound or game program's key — a progress card over the (still black)
    // game screen instead of the generic launch text.
    let preparing = session.cps().and_then(|c| c.preparing());
    if let Some(p) = preparing {
        let what = session.cps().map_or(cps::PREPARING_SOUND, |c| c.preparing_label());
        draw_preparing_card(painter, rect, &game_name, what, p, alpha, s);
        ui.ctx().request_repaint_after(std::time::Duration::from_millis(100));
    }
    // Centered status — the launch gate while resolving, failure/
    // exit notices; nothing overlays a live capture.
    let msg = if preparing.is_some() { None } else { match &status {
        xenia::Status::Resolving => Some(format!("Launching {game_name}…")),
        xenia::Status::Failed(e) => Some(format!("Capture failed: {e}")),
        xenia::Status::Exited => Some("Emulator exited".into()),
        xenia::Status::Capturing => {
            if cfg!(windows) {
                (emu.frame_seq == 0).then(|| format!("Waiting for frames — {game_name}"))
            } else if session.embedded() {
                (emu.frame_tex.is_none())
                    .then(|| format!("Waiting for frames — {game_name}"))
            } else {
                Some(format!("{game_name} is running in its own window"))
            }
        }
    } };
    if let Some(msg) = msg {
        painter.text(
            rect.center(),
            Align2::CENTER_CENTER,
            msg,
            FontId::proportional(24.0 * s),
            Color32::from_gray(160).gamma_multiply(alpha),
        );
    }

    // Statistics overlay (Lacrima's PortalCaptureStatsOverlay) — a
    // bottom-left panel at RenderOverlayOpacity with capture fps /
    // frametime, optional GPU info, and the frametime graph.
    if emu.render.stats_overlay && matches!(session.status(), xenia::Status::Capturing) {
        let source = match session.builtin_core() {
            Some((core, gpu)) => StatsSource::Builtin { core, gpu },
            None => StatsSource::Capture { gpu_live: emu.gpu_cap.is_some(), gpu_err: emu.gpu_err.as_deref() },
        };
        draw_stats_overlay(painter, rect, &mut emu.fx, &emu.render, source, alpha, s);
    }

    // Input-tunnel state badge — bottom-right, doubles as the
    // diagnostic (the counter must rise on input; if it doesn't, our
    // side is dead; if it does, the emulator side ignores them).
    if emu.input_tun {
        let label = match &emu.tun_dbg {
            Some(e) => format!("INPUT → EMULATOR — {e}"),
            None => format!("INPUT → EMULATOR — {} msgs", emu.tun_sent),
        };
        let pos = Pos2::new(rect.max.x - 16.0 * s, rect.max.y - 16.0 * s);
        painter.text(
            pos,
            Align2::RIGHT_BOTTOM,
            label,
            FontId::proportional(15.0 * s),
            Color32::from_rgb(0x60, 0xD8, 0x80).gamma_multiply(alpha),
        );
    }

    // Gamepad hot-plug note — bottom-left mirror of the tunnel badge;
    // holds for PAD_NOTE_HOLD s then fades over PAD_NOTE_FADE s.
    if let Some((text, t0)) = &emu.pad_note {
        let dt = t0.elapsed().as_secs_f32();
        if let Some(a) = pad_note_alpha(dt) {
            // The fade animates — egui repaints on demand, so keep a
            // repaint requested or the note freezes mid-fade.
            painter.ctx().request_repaint();
            let pos = Pos2::new(rect.min.x + 16.0 * s, rect.max.y - 16.0 * s);
            painter.text(
                pos,
                Align2::LEFT_BOTTOM,
                text.clone(),
                FontId::proportional(15.0 * s),
                Color32::from_rgb(0x60, 0xD8, 0x80).gamma_multiply(alpha * a),
            );
        } else {
            emu.pad_note = None;
        }
    }
}

/// Pad-note lifecycle: `Some(opacity 0..=1)` while shown — full
/// opacity for HOLD seconds, linear fade over FADE — then `None`
/// (expired; the caller drops the note).
fn pad_note_alpha(dt: f32) -> Option<f32> {
    const HOLD: f32 = 4.0;
    const FADE: f32 = 0.8;
    if dt < HOLD {
        Some(1.0)
    } else if dt < HOLD + FADE {
        Some(1.0 - (dt - HOLD) / FADE)
    } else {
        None
    }
}

/// Lacrima's PortalCaptureStatsOverlay — a #C0000000 rounded panel
/// anchored bottom-left of the capture (Margin 16,16,16,24), whole
/// panel at RenderOverlayOpacity. Content: capture fps + frametime,
/// a status line, optional GPU renderer/vendor, and the 520x40
/// frametime polyline with 16.7/33.3 ms guides. Shared by the
/// Emulation and Re/Decomp capture draws via `CapFx`.
/// Geometry of the first-launch preparation card centred in the game
/// viewport `rect`: (card, progress-bar track).
fn preparing_card_rects(rect: Rect, s: f32) -> (Rect, Rect) {
    let w = (460.0 * s).min(rect.width() - 32.0 * s).max(120.0 * s);
    let card = Rect::from_center_size(rect.center(), Vec2::new(w, 132.0 * s));
    let track = Rect::from_min_size(
        Pos2::new(card.min.x + 24.0 * s, card.max.y - 36.0 * s),
        Vec2::new(card.width() - 48.0 * s, 8.0 * s),
    );
    (card, track)
}

/// Centred card over the game viewport while a session prepares
/// (QSound key recovery on a set's first launch): title, what is
/// happening, a progress bar with percentage.
fn draw_preparing_card(painter: &egui::Painter, rect: Rect, game: &str, what: &str, progress: f32, alpha: f32, s: f32) {
    let (card, track) = preparing_card_rects(rect, s);
    let a = |c: Color32| c.gamma_multiply(alpha);
    painter.rect_filled(card, 12.0 * s, a(Color32::from_black_alpha(215)));
    painter.rect_stroke(card, 12.0 * s, egui::Stroke::new(1.0 * s, a(Color32::from_white_alpha(28))), egui::StrokeKind::Inside);
    let clip = painter.with_clip_rect(card);
    clip.text(
        Pos2::new(card.center().x, card.min.y + 30.0 * s),
        Align2::CENTER_CENTER,
        format!("Preparing {game}"),
        FontId::proportional(20.0 * s),
        a(Color32::from_gray(225)),
    );
    clip.text(
        Pos2::new(card.center().x, card.min.y + 58.0 * s),
        Align2::CENTER_CENTER,
        what,
        FontId::proportional(14.0 * s),
        a(Color32::from_gray(150)),
    );
    let p = progress.clamp(0.0, 1.0);
    painter.rect_filled(track, 4.0 * s, a(Color32::from_white_alpha(30)));
    let fill = Rect::from_min_size(track.min, Vec2::new(track.width() * p, track.height()));
    painter.rect_filled(fill, 4.0 * s, a(Color32::from_rgb(0x4C, 0x9E, 0xEB)));
    clip.text(
        Pos2::new(track.max.x, track.min.y - 6.0 * s),
        Align2::RIGHT_BOTTOM,
        format!("{:.0}%", p * 100.0),
        FontId::proportional(13.0 * s),
        a(Color32::from_gray(170)),
    );
}

/// Where the frames in the stats overlay come from.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum StatsSource<'a> {
    /// An external emulator's window captured through WGC (zero-copy DX12
    /// interop when `gpu_live`, else the CPU mirror, with the interop
    /// failure if there was one).
    Capture { gpu_live: bool, gpu_err: Option<&'a str> },
    /// A built-in core drawing in-process: nothing is captured — its
    /// frames are handed over directly (CPU-rendered, or on the GPU for
    /// AruanPSX's hardware renderer).
    Builtin { core: &'static str, gpu: bool },
}

impl StatsSource<'_> {
    /// The overlay's three labels: frame rate, frame time, source.
    fn labels(&self) -> (&'static str, &'static str, String) {
        match *self {
            Self::Capture { gpu_live: true, .. } => ("Capture FPS", "Capture frame time", "WGC — DX12 interop".into()),
            Self::Capture { gpu_err: Some(e), .. } => ("Capture FPS", "Capture frame time", format!("WGC — CPU capture ({e})")),
            Self::Capture { .. } => ("Capture FPS", "Capture frame time", "WGC — CPU capture".into()),
            Self::Builtin { core, gpu } => (
                "FPS",
                "Frame time",
                format!("{core} ({} Renderer)", if gpu { "GPU" } else { "CPU" }),
            ),
        }
    }
}

/// The stats panel's width: the graph's width, widened to the longest
/// measured line so no label spills past the panel edge (a fixed width cut
/// off the built-in core's source line).
fn stats_panel_width(painter: &egui::Painter, texts: &[String], fid: &FontId, gw: f32, s: f32) -> f32 {
    let widest = texts
        .iter()
        .map(|t| painter.layout_no_wrap(t.clone(), fid.clone(), Color32::WHITE).rect.width())
        .fold(0.0_f32, f32::max);
    gw.max(200.0 * s).max(widest) + 20.0 * s
}

pub(crate) fn draw_stats_overlay(
    painter: &egui::Painter,
    rect: Rect,
    fx: &mut CapFx,
    render: &settings::RenderOpts,
    source: StatsSource,
    alpha: f32,
    s: f32,
) {
    let (fps_label, ft_label, source_label) = source.labels();
    let op = (render.overlay_opacity * alpha).clamp(0.0, 1.0);
    if op <= 0.01 {
        return;
    }
    let gpu = if render.gpu_info {
        Some(
            fx.gpu_desc
                .get_or_insert_with(|| {
                    crate::emulation::wgc::gpu_desc()
                        .map(|(n, v)| format!("{n} ({v})"))
                        .unwrap_or_else(|| "Unknown".into())
                })
                .as_str(),
        )
    } else {
        None
    };
    let fid = FontId::monospace(15.0 * s);
    let line_h = 21.0 * s;
    let lines = 3 + gpu.is_some() as usize;
    let graph = render.frametime_graph;
    let gw = 330.0 * s;
    let gh = 44.0 * s;
    let texts = [
        format!("{fps_label}: {:.1}", fx.stats_fps),
        format!("{ft_label}: {:.2} ms", fx.stats_ft_ms),
        source_label.clone(),
        gpu.map(|g| format!("GPU: {g}")).unwrap_or_default(),
    ];
    let w = stats_panel_width(painter, &texts, &fid, gw, s);
    let h = lines as f32 * line_h + 10.0 * s + if graph { gh + 10.0 * s } else { 0.0 };
    let panel = Rect::from_min_size(
        Pos2::new(rect.min.x + 16.0 * s, rect.max.y - 24.0 * s - h),
        Vec2::new(w, h),
    );
    painter.rect_filled(
        panel,
        CornerRadius::same((8.0 * s) as u8),
        Color32::from_black_alpha((192.0 * op) as u8),
    );
    let white = Color32::WHITE.gamma_multiply(op);
    let gray = Color32::from_gray(221).gamma_multiply(op);
    let amber = Color32::from_rgb(0xFF, 0xCC, 0x66).gamma_multiply(op);
    let mut y = panel.min.y + 5.0 * s + line_h * 0.5;
    let x = panel.min.x + 10.0 * s;
    let line = |painter: &egui::Painter, txt: String, c: Color32, y: &mut f32| {
        painter.text(Pos2::new(x, *y), Align2::LEFT_CENTER, txt, fid.clone(), c);
        *y += line_h;
    };
    line(painter, format!("{fps_label}: {:.1}", fx.stats_fps), white, &mut y);
    line(painter, format!("{ft_label}: {:.2} ms", fx.stats_ft_ms), white, &mut y);
    line(painter, source_label, amber, &mut y);
    if let Some(g) = gpu {
        line(painter, format!("GPU: {g}"), gray, &mut y);
    }
    if graph && !fx.frametimes.is_empty() {
        let gr = Rect::from_min_size(Pos2::new(x, y + 4.0 * s), Vec2::new(gw, gh));
        // 16.7/33.3 ms guide lines (60/30 fps marks on a 0..50ms span).
        for ms in [16.7_f32, 33.3] {
            let gy = gr.max.y - (ms / 50.0).min(1.0) * gr.height();
            painter.hline(
                gr.min.x..=gr.max.x,
                gy,
                Stroke::new(1.0, Color32::from_white_alpha((40.0 * op) as u8)),
            );
        }
        let n = fx.frametimes.len();
        let ft: Vec<f32> = fx.frametimes.iter().copied().collect();
        // 2-tap smoothing — a raw per-frame polyline visibly
        // flickers; Lacrima's geometry is smoothed the same way.
        let sm = |i: usize| -> f32 {
            if i == 0 {
                ft[0]
            } else {
                (ft[i - 1] + ft[i]) * 0.5
            }
        };
        let pts: Vec<Pos2> = (0..n)
            .map(|i| {
                Pos2::new(
                    gr.min.x + gr.width() * i as f32 / (n.max(2) - 1) as f32,
                    gr.max.y - (sm(i) / 50.0).min(1.0) * gr.height(),
                )
            })
            .collect();
        painter.add(Shape::line(
            pts,
            Stroke::new(
                1.5 * s,
                Color32::from_rgb(0, 0xFF, 0xFF).gamma_multiply(op * 0.7),
            ),
        ));
    }
}

/// The item area with a section loaded and no session: the shared
/// `Carousel` widget in ROM mode — the audio view's exact list (the
/// band's layout icon drives Emulation.CoverLayoutMode, so carousel /
/// vertical / horizontal grids all work). Menus speak emulation:
/// Add Roms / Scan Folder / Play / Remove / Clear Section.
fn draw_items(
    ui: &mut egui::Ui,
    rect: Rect,
    emu: &mut EmuView,
    cfg: &mut settings::Emulation,
    car_cfg: &settings::Carousel,
    cover_layout: u8,
    alpha: f32,
    interactive: bool,
    s: f32,
) {
    let key = emu.loaded_key.clone().unwrap_or_default();
    // The Xenia item-menu entries only make sense for the X360
    // section wired to the xenia handler.
    emu.cards.xenia_menu =
        key == XENIA_SECTION && emu.active_handler(cfg).as_deref() == Some(XENIA_HANDLER);
    emu.cards.rpcs3_menu =
        key == PS3_SECTION && emu.active_handler(cfg).as_deref() == Some(RPCS3_HANDLER);
    emu.cards.shadps4_menu =
        key == PS4_SECTION && emu.active_handler(cfg).as_deref() == Some(SHADPS4_HANDLER);
    emu.cards.cemu_menu =
        key == WIIU_SECTION && emu.active_handler(cfg).as_deref() == Some(CEMU_HANDLER);
    let mode = match cover_layout {
        1 => carousel::Mode::VerticalGrid,
        2 => carousel::Mode::HorizontalGrid,
        _ => carousel::Mode::Carousel,
    };
    let action = emu.cards.ui(
        ui,
        rect,
        rect,
        &mut emu.row,
        None,
        false,
        &emu.search.text,
        car_cfg,
        mode,
        alpha,
        interactive,
        false,
        s,
    );
    // Card-order edits persist (Lacrima keeps the section's item
    // order across sessions too).
    if emu.cards.take_reorder_dirty() {
        emu.sync_order(cfg);
    }
    if let Some(note) = &emu.notice {
        ui.painter().text(
            Pos2::new(rect.center().x, rect.max.y - 10.0 * s),
            Align2::CENTER_BOTTOM,
            note,
            FontId::proportional(16.0 * s),
            Color32::from_rgb(0xE0, 0x9A, 0x5A).gamma_multiply(alpha),
        );
    }
    // Covers stream in on resolver threads — a rotating arc plus a
    // one-line label (Lacrima's LoadingControl idiom) at the item
    // area's bottom edge while fetches are still in flight.
    if !emu.meta_rxs.is_empty() {
        ui.ctx().request_repaint();
        let col = Color32::from_rgb(0x2E, 0xB5, 0xFF).gamma_multiply(alpha);
        let r = 9.0 * s;
        let cy = rect.max.y - 34.0 * s;
        let cx = rect.center().x - 58.0 * s;
        let t0 = (ui.ctx().input(|i| i.time) as f32) * std::f32::consts::TAU * 0.7;
        let pts: Vec<Pos2> = (0..=20)
            .map(|i| {
                let a = t0 + i as f32 / 20.0 * std::f32::consts::TAU * 0.78;
                Pos2::new(cx + a.cos() * r, cy + a.sin() * r)
            })
            .collect();
        ui.painter()
            .add(egui::Shape::line(pts, Stroke::new(2.2 * s, col)));
        ui.painter().text(
            Pos2::new(cx + r + 8.0 * s, cy),
            Align2::LEFT_CENTER,
            "Fetching covers…",
            FontId::proportional(13.0 * s),
            col,
        );
    }
    match action {
        // One session at a time. Play on the RUNNING game just brings
        // the capture viewport back; Play on a different game is
        // Lacrima's RequestEmulatorLaunch — queue the request and
        // close the running emulator first, the new launch fires
        // once the old session reports finished.
        carousel::Action::Play(p) => emu.play_card(&p, cfg),
        // "Edit Metadata" — the EmulationMetadataOverlay port.
        carousel::Action::Edit(p) => {
            let platform = emu
                .sections
                .iter()
                .find(|c| section_key(c) == key)
                .map(|c| c.title.clone())
                .unwrap_or_default();
            emu.editor.open(ui.ctx(), p, platform, key == XENIA_SECTION);
        }
        // Xenia per-game overlays — the storage root resolves the
        // same way a launch does (launcher dir ⇄ managed install).
        carousel::Action::Patches(p) => {
            let handler = emu.active_handler(cfg);
            if key == PS3_SECTION && handler.as_deref() == Some(RPCS3_HANDLER) {
                emu.rpcs3_patches
                    .open(&p, &rom_title(&p), rpcs3_storage(cfg));
            } else if key == PS4_SECTION && handler.as_deref() == Some(SHADPS4_HANDLER) {
                emu.shad_patches
                    .open(&p, &rom_title(&p), shadps4_storage(cfg));
            } else {
                emu.patches.open(&p, &rom_title(&p), xenia_storage(cfg));
            }
        }
        // PS4 + shadPS4: the ShadPs4CheatsOverlay (Lacrima's
        // ShadPs4CheatsMenuItem).
        carousel::Action::Cheats(p) => {
            if key == PS4_SECTION && emu.active_handler(cfg).as_deref() == Some(SHADPS4_HANDLER) {
                emu.shad_cheats
                    .open(&p, &rom_title(&p), shadps4_storage(cfg));
            }
        }
        carousel::Action::CustomConfig(p) => {
            emu.cfg_ov.open(&p, &rom_title(&p), xenia_storage(cfg));
        }
        // WIIU + cemu — the CemuGraphicPacksOverlay (Lacrima's
        // CemuGraphicPacksMenuItem).
        carousel::Action::GraphicPacks(p) => {
            if key == WIIU_SECTION && emu.active_handler(cfg).as_deref() == Some(CEMU_HANDLER) {
                emu.cemu_packs.open(&p, &rom_title(&p), cemu_storage(cfg));
            }
        }
        // Confirmed deletes come back through `pending_delete` —
        // main.rs runs them through the shared dialog.
        carousel::Action::Delete(paths) => emu.pending_delete = Some(paths),
        carousel::Action::Clear => emu.clear_games(cfg),
        carousel::Action::ClearCache => emu.clear_section_cache(),
        carousel::Action::AddRoms => {
            let patterns = section_patterns(&key);
            let mut dlg = rfd::FileDialog::new().set_title("Add ROMs");
            if !patterns.is_empty() {
                dlg = dlg.add_filter(&format!("{key} ROMs"), patterns);
            }
            dlg = dlg
                .add_filter("ROM Archives", ARCHIVE_EXTS)
                .add_filter("All Files", &["*"]);
            if let Some(files) = dlg.pick_files() {
                emu.add_games(cfg, files);
            }
        }
        carousel::Action::ScanFolder => {
            if let Some(dir) = rfd::FileDialog::new()
                .set_title("Scan folder for ROMs")
                .pick_folder()
            {
                // The recursive walk can take seconds on a big tree —
                // run it off-thread, the results drain in view().
                let key2 = key.clone();
                let (tx, rx) = mpsc::channel();
                std::thread::spawn(move || {
                    // A panic mid-walk (a weird filename anywhere in
                    // the tree) must still deliver a result — a dead
                    // sender leaves the UI spinning on "Scanning…".
                    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        scan_rom_folder(&dir, &key2)
                    }))
                    .unwrap_or_default();
                    let _ = tx.send(res);
                });
                emu.scan_rx = Some(rx);
                emu.notice = Some("Scanning folder…".into());
            }
        }
        _ => {}
    }
}

/// ScanFolder — Lacrima's `ScanFolderForRomPaths`: depth-first walk
/// for the section's handler patterns (plus the archive extensions
/// Lacrima always adds), dot-files skipped. For PS3/PS4 an installed-
/// game folder (`Ps3InstalledGameHelper.IsInstalledGameFolder`) is
/// added whole as ONE rom and never descended into — its inner
/// .pkg/.bin files are never scanned. Runs on a worker; the caller
/// drains the result off the UI thread.
fn scan_rom_folder(root: &Path, key: &str) -> Vec<PathBuf> {
    let pats = section_patterns(key);
    // EmulationConsoleCatalog.SupportsFolderImport — PS3/PS4 each get
    // their own installed-folder check.
    let accept = |ext: &str| {
        pats.iter().any(|p| p.eq_ignore_ascii_case(ext)) || ARCHIVE_EXTS.contains(&ext)
    };
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    // Canonical dedup — a directory junction pointing back at an
    // ancestor would loop the DFS forever.
    let mut visited = HashSet::new();
    while let Some(dir) = stack.pop() {
        let canon = std::fs::canonicalize(&dir).unwrap_or_else(|_| dir.clone());
        if !visited.insert(canon) {
            continue;
        }
        let installed = match key {
            "PS3" => emu_meta::ps3_is_installed_folder(&dir),
            "PS4" => emu_meta::ps4_is_installed_folder(&dir),
            _ => false,
        };
        if installed {
            out.push(dir);
            continue;
        }
        let Ok(rd) = std::fs::read_dir(&dir) else {
            continue;
        };
        for e in rd.flatten() {
            // ShouldSkipFilesystemEntry — dot/hidden + macOS `._`.
            if e.file_name().to_string_lossy().starts_with('.') {
                continue;
            }
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else if p
                .extension()
                .and_then(|x| x.to_str())
                .is_some_and(|x| accept(&x.to_lowercase()))
                || scan_claims_by_header(key, &p)
            {
                out.push(p);
            }
        }
    }
    // CollapseDiscImageArtifacts — a cue/gdi/m3u descriptor owns its
    // track files; they aren't separate roms.
    let desc = |p: &Path| {
        matches!(
            p.extension()
                .and_then(|e| e.to_str())
                .map(|e| e.to_lowercase())
                .as_deref(),
            Some("cue" | "gdi" | "m3u")
        )
    };
    let norm = |p: &Path| p.to_string_lossy().replace('/', "\\").to_lowercase();
    let referenced: std::collections::HashSet<String> = out
        .iter()
        .filter(|p| desc(p))
        .flat_map(|p| emu_meta::descriptor_refs(p))
        .map(|r| norm(&r))
        .collect();
    if !referenced.is_empty() {
        out.retain(|p| desc(p) || !referenced.contains(&norm(p)));
    }
    out.sort();
    out
}

/// Strip position of a section: its index in the saved drag order, or —
/// for a section the save doesn't know (one added by a newer build) —
/// right after the nearest catalog predecessor the save does know, so a
/// new console lands beside its relatives (32X next to Genesis) instead
/// of trailing the strip. With no saved order this is the catalog order.
fn section_sort_key(key: &str, saved: &[String]) -> (usize, usize) {
    let saved_at = |k: &str| saved.iter().position(|s| s == k);
    if let Some(i) = saved_at(key) {
        return (i + 1, 0);
    }
    let ci = CONSOLES
        .iter()
        .position(|c| c.0 == key)
        .unwrap_or(CONSOLES.len());
    let anchor = CONSOLES[..ci]
        .iter()
        .rev()
        .find_map(|c| saved_at(c.0))
        .map_or(0, |i| i + 1);
    (anchor, ci + 1)
}

/// A file the folder scan takes for `key` although its extension is not
/// in the section's patterns: a 32X image saved as `.bin` (the Genesis
/// extension) is recognized by its header.
fn scan_claims_by_header(key: &str, p: &Path) -> bool {
    key == SEGA32X_SECTION
        && p.extension().is_some_and(|x| x.eq_ignore_ascii_case("bin"))
        && emu_meta::is_32x_file(p)
}

/// The Settings-overlay Emulation tab (Lacrima's SettingsOverlay
/// "Emulation" TabItem): Miscellaneous toggles, the Gameplay
/// Recording output folder, and the expandable Consoles cards.
/// Handler controls render as placeholders — wiring lands with the
/// emulator-session work.
pub fn settings_tab(
    ui: &mut egui::Ui,
    panel: Rect,
    t: f32,
    emu: &mut EmuView,
    cfg: &mut settings::Emulation,
    s: f32,
) {
    // Same scrollable-body pattern as the Audio tab: paint into the
    // panel, clip to the band between the tab strip and the footer,
    // track the offset in persisted data.
    // Clip ends just above the footer separator (-70s) — content must
    // never underlap the "Open AES Directory" row.
    let body = Rect::from_min_max(
        Pos2::new(panel.min.x, panel.min.y + 78.0 * s),
        Pos2::new(panel.max.x, panel.max.y - 74.0 * s),
    );
    let scroll_id = ui.scope_id().with("emu-scroll");
    let mut scroll = ui
        .ctx()
        .data_mut(|d| d.get_persisted::<f32>(scroll_id).unwrap_or(0.0));
    let hover = ui.ctx().input(|i| i.pointer.hover_pos());
    if hover.is_some_and(|p| body.contains(p) && crate::input_gate::pointer_free(ui.ctx(), ui.layer_id(), p)) {
        let dy = ui.ctx().input(|i| i.smooth_scroll_delta.y);
        if dy != 0.0 {
            scroll -= dy;
        }
    }
    scroll = scroll.max(0.0);

    let mut cui = ui.new_child(UiBuilder::new().max_rect(panel));
    cui.set_clip_rect(body);
    let painter = cui.painter().clone();
    let x = panel.min.x + 30.0 * s;
    let right = panel.max.x - 30.0 * s;
    let mut y = panel.min.y + 95.0 * s - scroll;
    let whitesmoke = Color32::from_rgb(0xF5, 0xF5, 0xF5);
    let darkgray = Color32::from_gray(0xA9);

    let header = |painter: &egui::Painter, y: &mut f32, name: &str| {
        painter.text(
            Pos2::new(x, *y),
            Align2::LEFT_TOP,
            name,
            FontId::proportional(30.0 * s),
            Color32::WHITE.gamma_multiply(t),
        );
        *y += 46.0 * s;
        painter.line_segment(
            [Pos2::new(x, *y), Pos2::new(right, *y)],
            Stroke::new(1.0, Color32::from_gray(55).gamma_multiply(t)),
        );
        *y += 25.0 * s;
    };
    let label = FontId::proportional(20.0 * s);
    let toggle_row = |ui: &mut egui::Ui, y: f32, name: &str, on: &mut bool, salt: &str| {
        painter.text(
            Pos2::new(x, y),
            Align2::LEFT_TOP,
            name,
            label.clone(),
            whitesmoke.gamma_multiply(t),
        );
        let w = painter
            .layout_no_wrap(name.to_owned(), label.clone(), Color32::WHITE)
            .rect
            .width();
        let sw = Rect::from_min_size(
            Pos2::new(x + w + 8.0 * s, y - 2.0 * s),
            Vec2::new(44.0 * s, 22.0 * s),
        );
        crate::toggle_switch(ui, sw, salt, on, t);
    };

    // --- Miscellaneous ------------------------------------------------
    header(&painter, &mut y, "Miscellaneous");
    toggle_row(
        &mut cui,
        y,
        "Use first ROM item cover for album tiles",
        &mut cfg.use_first_item_cover,
        "emu-first-cover",
    );
    y += 40.0 * s;
    toggle_row(
        &mut cui,
        y,
        "Gameplay Autoplay",
        &mut cfg.gameplay_autoplay,
        "emu-autoplay",
    );
    y += 40.0 * s;
    toggle_row(
        &mut cui,
        y,
        "Fill letterbox bars with back cover art",
        &mut cfg.back_cover_letterbox_fill,
        "emu-letterbox",
    );
    y += 55.0 * s;

    // --- Gameplay Recording -------------------------------------------
    header(&painter, &mut y, "Gameplay Recording");
    painter.text(
        Pos2::new(x, y),
        Align2::LEFT_TOP,
        "Output folder",
        label.clone(),
        whitesmoke.gamma_multiply(t),
    );
    y += 34.0 * s;
    // TextBox (#2B2B2B fill, DimGray border) + Browse button, Lacrima's
    // "*,Auto" column pair with 10px spacing.
    let btn_w = 90.0 * s;
    let box_rect = Rect::from_min_size(
        Pos2::new(x, y),
        Vec2::new((right - x - btn_w - 10.0 * s).max(60.0 * s), 30.0 * s),
    );
    crate::settings_text_box(
        &mut cui,
        &painter,
        box_rect,
        &mut cfg.recording_dir,
        Some("Folder for recorded videos"),
        FontId::proportional(16.0 * s),
        Some(Color32::from_rgb(0x2B, 0x2B, 0x2B).gamma_multiply(0.4)),
        Color32::from_gray(105),
        t,
        s,
    );
    let (clicked, _) = crate::flat_button(
        &mut cui,
        Pos2::new(box_rect.max.x + 10.0 * s, y - 1.0 * s),
        "Browse",
        s,
        true,
        Color32::from_rgb(0x22, 0x22, 0x22),
        Color32::WHITE,
        t,
    );
    if clicked {
        if let Some(dir) = rfd::FileDialog::new()
            .set_title("Folder for recorded videos")
            .pick_folder()
        {
            cfg.recording_dir = dir.to_string_lossy().into_owned();
        }
    }
    y += 62.0 * s;

    // --- Consoles -----------------------------------------------------
    header(&painter, &mut y, "Consoles");
    painter.text(
        Pos2::new(x, y),
        Align2::LEFT_TOP,
        "Expand a console section to configure the supported emulator handlers for it.",
        FontId::proportional(16.0 * s),
        darkgray.gamma_multiply(t),
    );
    y += 40.0 * s;

    // Section cards: #151515 fill, #343434 border, radius 8, 12px gap
    // — Lacrima's EmulationSectionItem template. The cards mirror the
    // Emulation view's strip order — both render `emu.sections`, so a
    // persisted or just-dragged order shows identically here.
    let ordered: Vec<(String, String, String)> = emu
        .sections
        .iter()
        .map(|s| {
            let k = section_key(s);
            let art = CONSOLES
                .iter()
                .find(|(ck, _, _)| *ck == k)
                .map(|(_, _, a)| (*a).to_string())
                .unwrap_or_default();
            (k, s.title.clone(), art)
        })
        .collect();
    for (key, title, art) in &ordered {
        let key = key.as_str();
        let open = emu.expanded.contains(key);
        let head_h = 88.0 * s;
        // Sections with a wired handler host the handler row — a bit
        // taller than the empty-state cards. RetroArch cards get one
        // more row (the core selector pushes the buttons + status
        // slot down ~32px), so their body grows to match.
        let body_h = if open {
            card_body_h(key) * s
        } else {
            0.0
        };
        let card = Rect::from_min_size(Pos2::new(x, y), Vec2::new(right - x, head_h + body_h));
        painter.rect_filled(
            card,
            CornerRadius::same((8.0 * s) as u8),
            Color32::from_rgb(0x15, 0x15, 0x15).gamma_multiply(t),
        );
        painter.rect_stroke(
            card,
            CornerRadius::same((8.0 * s) as u8),
            Stroke::new(1.0, Color32::from_rgb(0x34, 0x34, 0x34).gamma_multiply(t)),
            StrokeKind::Inside,
        );
        let head = Rect::from_min_size(card.min, Vec2::new(card.width(), head_h));
        let resp = cui.interact(head, cui.scope_id().with(("emu-section", key)), Sense::click());
        if resp.clicked() {
            if open {
                emu.expanded.remove(key);
            } else {
                emu.expanded.insert(key.to_string());
            }
        }
        if resp.hovered() {
            cui.ctx().set_cursor_icon(CursorIcon::PointingHand);
        }
        // 96x60 console-art thumb (border + corner clip), title, then
        // the +/- expander glyph on the right.
        let thumb = Rect::from_min_size(
            card.min + Vec2::new(14.0 * s, 14.0 * s),
            Vec2::new(96.0 * s, 60.0 * s),
        );
        painter.rect_filled(
            thumb,
            CornerRadius::same((8.0 * s) as u8),
            Color32::BLACK.gamma_multiply(t),
        );
        if !art.is_empty() {
            let src = library::CoverSrc::File(
                settings::data_root()
                    .map(|d| d.join("Assets").join("Consoles").join(format!("{art}.png")))
                    .unwrap_or_default(),
            );
            if let Some(tex) = emu.row.cover_tex(ui.ctx(), &src) {
                paint::paint_cover(
                    &painter,
                    tex.id(),
                    tex.size(),
                    thumb.shrink(1.0),
                    8.0 * s,
                    t,
                );
            }
        }
        painter.rect_stroke(
            thumb,
            CornerRadius::same((8.0 * s) as u8),
            Stroke::new(1.0, Color32::from_rgb(0x34, 0x34, 0x34).gamma_multiply(t)),
            StrokeKind::Inside,
        );
        painter.text(
            Pos2::new(thumb.max.x + 14.0 * s, head.center().y),
            Align2::LEFT_CENTER,
            title,
            label.clone(),
            whitesmoke.gamma_multiply(t),
        );
        painter.text(
            Pos2::new(card.max.x - 14.0 * s - 14.0 * s, head.center().y),
            Align2::CENTER_CENTER,
            if open { "-" } else { "+" },
            FontId::proportional(24.0 * s),
            darkgray.gamma_multiply(t),
        );
        if open {
            let inner = Rect::from_min_size(
                Pos2::new(card.min.x + 14.0 * s, card.min.y + head_h),
                Vec2::new(card.width() - 28.0 * s, body_h - 14.0 * s),
            );
            painter.rect_filled(
                inner,
                CornerRadius::same((8.0 * s) as u8),
                Color32::from_rgb(0x1D, 0x1D, 0x1D).gamma_multiply(t),
            );
            painter.rect_stroke(
                inner,
                CornerRadius::same((8.0 * s) as u8),
                Stroke::new(1.0, Color32::from_rgb(0x34, 0x34, 0x34).gamma_multiply(t)),
                StrokeKind::Inside,
            );
            if let Some(spec) = handler_spec(key) {
                // Handler row — Lacrima's EmulationHandlerAppItem:
                // name, launcher path, then the right-aligned
                // Set-default/Browse/Clear/Download row, with the
                // download progress block underneath.
                let m = 12.0 * s;
                let mut ry = inner.min.y + m;
                // RetroArch-backed sections (3DS, N64) get a second
                // row: the core selector beneath the retroarch.exe
                // path box — listing only THAT section's cores.
                let core_section = libretro::Section::from_key(key);
                let core_select = spec.handler == RETROARCH_HANDLER && core_section.is_some();
                let font14 = FontId::proportional(14.0 * s);
                let name_font = FontId::proportional(18.0 * s);
                // The embedded core's row sits above the managed one —
                // same layout, but the path box holds the core's
                // firmware image and there's no Download (it ships
                // inside the app).
                if let Some((ehandler, ename)) = embedded_handler(key) {
                    painter.text(
                        Pos2::new(inner.min.x + m, ry + 2.0 * s),
                        Align2::LEFT_TOP,
                        ename,
                        name_font.clone(),
                        whitesmoke.gamma_multiply(t),
                    );
                    {
                        let name_w = painter
                            .layout_no_wrap(ename.to_owned(), name_font.clone(), whitesmoke)
                            .rect
                            .width();
                        painter.text(
                            Pos2::new(inner.min.x + m + name_w + 10.0 * s, ry + 7.0 * s),
                            Align2::LEFT_TOP,
                            "Built-in",
                            font14.clone(),
                            darkgray.gamma_multiply(t * 0.8),
                        );
                    }
                    let ebox = Rect::from_min_size(
                        Pos2::new(inner.min.x + m, ry + 32.0 * s),
                        Vec2::new(inner.width() - m * 2.0, 26.0 * s),
                    );
                    // Only AruanPSX needs a firmware file; AruanCPSX and
                    // AruanNEX run games as-is, so their rows explain the
                    // RetroArch fallback instead of a path box.
                    let firmware = ehandler == ARUANPSX_HANDLER;
                    // AruanGEN's 32X runs without a BIOS; Sega's boot
                    // ROMs are an optional choice on its row.
                    let mars_bios = ehandler == ARUANGEN_HANDLER && key == SEGA32X_SECTION;
                    if mars_bios {
                        if emu.mars_bios_hint.as_ref().map_or(true, |(at, _)| at.elapsed() > std::time::Duration::from_millis(1500)) {
                            let present = genesis::bios_32x_dir().is_some_and(|d| genesis::bios_32x_present(&d));
                            emu.mars_bios_hint = Some((std::time::Instant::now(), present));
                        }
                        let present = emu.mars_bios_hint.as_ref().is_some_and(|(_, p)| *p);
                        let label = genesis::bios_32x_label(cfg.sega32x_real_bios, present);
                        let mut bui = cui.new_child(UiBuilder::new().max_rect(ebox).layout(Layout::left_to_right(Align::Center)));
                        bui.set_opacity(t);
                        let response = bui
                            .interact(ebox, bui.scope_id().with("32x-bios-select"), Sense::click())
                            .on_hover_text(
                                "Runs 32X games in-process, no BIOS needed. Put 32X_G_BIOS.BIN, 32X_M_BIOS.BIN and 32X_S_BIOS.BIN in the bios folder to offer Sega's boot ROMs. As the unpinned default, games it can't run launch through RetroArch.",
                            );
                        let popup_id = egui::Popup::default_response_id(&response);
                        let open = egui::Popup::is_id_open(bui.ctx(), popup_id);
                        egui::Popup::menu(&response).width(ebox.width()).show(|ui| {
                            ui.set_min_width(ui.available_width());
                            ui.spacing_mut().item_spacing.y = 0.0;
                            ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Truncate);
                            for (l, real) in genesis::bios_32x_choices(present) {
                                if ui
                                    .selectable_label(l == label, RichText::new(l).font(font14.clone()))
                                    .clicked()
                                {
                                    cfg.sega32x_real_bios = real;
                                    emu.settings_dirty = true;
                                }
                            }
                        });
                        let fill = if response.hovered() || open { Color32::from_rgb(0x34, 0x34, 0x34) } else { Color32::from_rgb(0x2B, 0x2B, 0x2B) };
                        painter.rect_filled(ebox, CornerRadius::same(4), fill.gamma_multiply(0.55 * t));
                        painter.rect_stroke(
                            ebox,
                            CornerRadius::same(4),
                            Stroke::new(1.0, Color32::from_gray(if response.hovered() { 125 } else { 85 }).gamma_multiply(t)),
                            egui::StrokeKind::Inside,
                        );
                        let text_rect = ebox.shrink2(Vec2::new(10.0 * s, 0.0));
                        painter.with_clip_rect(text_rect).text(
                            Pos2::new(text_rect.min.x, ebox.center().y),
                            Align2::LEFT_CENTER,
                            format!("BIOS: {label}"),
                            font14.clone(),
                            Color32::from_gray(225).gamma_multiply(t),
                        );
                        painter.text(
                            Pos2::new(ebox.max.x - 10.0 * s, ebox.center().y),
                            Align2::RIGHT_CENTER,
                            "▾",
                            font14.clone(),
                            Color32::from_gray(170).gamma_multiply(t),
                        );
                    } else if firmware {
                        // BIOS selector: the built-in AES-PSX (default) and
                        // every dump found in the BIOS folders.
                        if emu.bios_hint.as_ref().map_or(true, |(at, _)| at.elapsed() > std::time::Duration::from_millis(1500)) {
                            emu.bios_hint = Some((std::time::Instant::now(), psx::bios_choices(cfg)));
                        }
                        let choices = emu.bios_hint.as_ref().map(|(_, c)| c.clone()).unwrap_or_default();
                        let current = match psx::resolve_bios(cfg) {
                            psx::Bios::Builtin => psx::BUILTIN_BIOS.to_string(),
                            psx::Bios::File(p) => p.to_string_lossy().into_owned(),
                        };
                        let label = choices
                            .iter()
                            .find(|(_, v)| v.eq_ignore_ascii_case(&current))
                            .map(|(l, _)| l.clone())
                            .unwrap_or_else(|| aruanbx::psx::NAME.to_string());
                        let mut bui = cui.new_child(UiBuilder::new().max_rect(ebox).layout(Layout::left_to_right(Align::Center)));
                        bui.set_opacity(t);
                        let response = bui.interact(ebox, bui.scope_id().with("psx-bios-select"), Sense::click());
                        let popup_id = egui::Popup::default_response_id(&response);
                        let open = egui::Popup::is_id_open(bui.ctx(), popup_id);
                        egui::Popup::menu(&response).width(ebox.width()).show(|ui| {
                            ui.set_min_width(ui.available_width());
                            ui.spacing_mut().item_spacing.y = 0.0;
                            egui::ScrollArea::vertical().max_height(180.0 * s).show(ui, |ui| {
                                ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Truncate);
                                for (l, v) in &choices {
                                    if ui
                                        .selectable_label(v.eq_ignore_ascii_case(&current), RichText::new(l).font(font14.clone()))
                                        .on_hover_text(v.as_str())
                                        .clicked()
                                    {
                                        cfg.emulators.insert(ehandler.to_string(), v.clone());
                                        emu.settings_dirty = true;
                                    }
                                }
                            });
                        });
                        let fill = if response.hovered() || open { Color32::from_rgb(0x34, 0x34, 0x34) } else { Color32::from_rgb(0x2B, 0x2B, 0x2B) };
                        painter.rect_filled(ebox, CornerRadius::same(4), fill.gamma_multiply(0.55 * t));
                        painter.rect_stroke(
                            ebox,
                            CornerRadius::same(4),
                            Stroke::new(1.0, Color32::from_gray(if response.hovered() { 125 } else { 85 }).gamma_multiply(t)),
                            egui::StrokeKind::Inside,
                        );
                        let text_rect = ebox.shrink2(Vec2::new(10.0 * s, 0.0));
                        painter.with_clip_rect(text_rect).text(
                            Pos2::new(text_rect.min.x, ebox.center().y),
                            Align2::LEFT_CENTER,
                            format!("BIOS: {label}"),
                            font14.clone(),
                            Color32::from_gray(225).gamma_multiply(t),
                        );
                        painter.text(
                            Pos2::new(ebox.max.x - 10.0 * s, ebox.center().y),
                            Align2::RIGHT_CENTER,
                            "▾",
                            font14.clone(),
                            Color32::from_gray(170).gamma_multiply(t),
                        );
                    } else {
                        painter.with_clip_rect(ebox).text(
                            Pos2::new(ebox.min.x, ebox.center().y),
                            Align2::LEFT_CENTER,
                            if ehandler == ARUANNEX_HANDLER && key == N64_SECTION {
                                "Runs N64 games in-process. As the unpinned default, games it can't run launch through RetroArch."
                            } else if ehandler == ARUANNEX_HANDLER && key == THREE_DS_SECTION {
                                "Runs decrypted 3DS games in-process. As the unpinned default, games it can't run launch through RetroArch."
                            } else if ehandler == ARUANNEX_HANDLER && key == GBA_SECTION {
                                "Runs GBA games in-process, no BIOS needed. As the unpinned default, games it can't run launch through RetroArch."
                            } else if ehandler == ARUANNEX_HANDLER && key == SNES_SECTION {
                                "Runs SNES games in-process. As the unpinned default, coprocessor carts it can't run yet launch through RetroArch."
                            } else if ehandler == ARUANGEN_HANDLER {
                                "Runs Mega Drive / Genesis games in-process. As the unpinned default, 32X / SG-1000 games launch through RetroArch."
                            } else if ehandler == ARUANNEX_HANDLER {
                                "Runs NES games in-process. As the unpinned default, games it can't run launch through RetroArch."
                            } else {
                                "Runs CPS-1/2/3 sets in-process. As the unpinned default, other sets launch through RetroArch."
                            },
                            font14.clone(),
                            darkgray.gamma_multiply(t),
                        );
                    }
                    // Right-aligned buttons — Set default | Clear |
                    // Browse (the managed row minus Download).
                    let btn_font = FontId::proportional(14.0 * s);
                    let measure = |p: &egui::Painter, text: &str| {
                        p.layout_no_wrap(text.to_owned(), btn_font.clone(), Color32::WHITE)
                            .rect
                            .width()
                            + 30.0 * s
                    };
                    let eby = ry + 68.0 * s;
                    let mut bx = inner.max.x - m;
                    if firmware {
                        let w = measure(&painter, "Browse");
                        bx -= w;
                        let (browse, _) = crate::flat_button(
                            &mut cui,
                            Pos2::new(bx, eby),
                            "Browse",
                            s,
                            true,
                            Color32::from_rgb(0x22, 0x22, 0x22),
                            Color32::WHITE,
                            t,
                        );
                        if browse {
                            if let Some(file) = rfd::FileDialog::new()
                                .set_title("Locate PSX BIOS")
                                .add_filter("BIOS", &["bin", "rom", "img"])
                                .pick_file()
                            {
                                cfg.emulators.insert(
                                    ehandler.into(),
                                    file.to_string_lossy().into_owned(),
                                );
                                emu.settings_dirty = true;
                            }
                        }
                        bx -= 12.0 * s;
                    }
                    if firmware
                        && cfg
                            .emulators
                            .get(ehandler)
                            .is_some_and(|p| !p.trim().is_empty())
                    {
                        let w = measure(&painter, "Clear");
                        bx -= w;
                        let (clr, _) = crate::flat_button(
                            &mut cui,
                            Pos2::new(bx, eby),
                            "Clear",
                            s,
                            true,
                            Color32::from_rgb(0x3A, 0x20, 0x20),
                            Color32::WHITE,
                            t,
                        );
                        if clr {
                            cfg.emulators.remove(ehandler);
                            emu.settings_dirty = true;
                        }
                        bx -= 12.0 * s;
                    }
                    if ehandler == ARUANPSX_HANDLER || mars_bios {
                        let w = measure(&painter, "Folder");
                        bx -= w;
                        let (fol, _) = crate::flat_button(
                            &mut cui,
                            Pos2::new(bx, eby),
                            "Folder",
                            s,
                            true,
                            Color32::from_rgb(0x22, 0x22, 0x22),
                            Color32::WHITE,
                            t,
                        );
                        if fol {
                            let dir = if mars_bios { genesis::bios_32x_dir() } else { psx::bios_dir() };
                            if let Some(dir) = dir {
                                let _ = std::fs::create_dir_all(&dir);
                                let _ = if cfg!(windows) {
                                    std::process::Command::new("explorer").arg(&dir).spawn()
                                } else if cfg!(target_os = "macos") {
                                    std::process::Command::new("open").arg(&dir).spawn()
                                } else {
                                    std::process::Command::new("xdg-open").arg(&dir).spawn()
                                };
                            }
                        }
                        bx -= 12.0 * s;
                    }
                    // The pinned choice wins; unpinned, the section's
                    // fallback IS the default — which for PSX is this
                    // built-in row.
                    let eff_default = cfg
                        .default_handlers
                        .get(key)
                        .map(String::as_str)
                        .or_else(|| fallback_handler(key));
                    if eff_default == Some(ehandler) {
                        painter.text(
                            Pos2::new(bx - 8.0 * s, eby + 15.0 * s),
                            Align2::RIGHT_CENTER,
                            "Default",
                            btn_font.clone(),
                            Color32::from_rgb(0x7C, 0xFF, 0x7C).gamma_multiply(t),
                        );
                    } else {
                        let w = measure(&painter, "Set default");
                        bx -= w;
                        let (set_def, _) = crate::flat_button(
                            &mut cui,
                            Pos2::new(bx, eby),
                            "Set default",
                            s,
                            true,
                            Color32::from_rgb(0x1E, 0x4B, 0x7A),
                            Color32::WHITE,
                            t,
                        );
                        if set_def {
                            cfg.default_handlers
                                .insert(key.to_string(), ehandler.to_string());
                            emu.settings_dirty = true;
                        }
                    }
                    ry += 104.0 * s;
                }
                painter.text(
                    Pos2::new(inner.min.x + m, ry + 2.0 * s),
                    Align2::LEFT_TOP,
                    spec.name,
                    name_font.clone(),
                    whitesmoke.gamma_multiply(t),
                );
                // Installed/version hint next to the name — offset by
                // the name's real width (a fixed 64px underlaps
                // "RetroArch" at 18pt) and clipped to the card so a
                // long path can't run off the right edge.
                {
                    let stale = emu.installed_hint.get(spec.handler).map_or(true, |(t, _)| {
                        t.elapsed() > std::time::Duration::from_millis(1500)
                    });
                    if stale {
                        let exe = (spec.installed_exe)();
                        emu.installed_hint
                            .insert(spec.handler.to_string(), (std::time::Instant::now(), exe));
                    }
                    if let Some(Some(exe)) = emu.installed_hint.get(spec.handler).map(|(_, p)| p) {
                        let name_w = painter
                            .layout_no_wrap(spec.name.to_owned(), name_font.clone(), whitesmoke)
                            .rect
                            .width();
                        let hint_x = inner.min.x + m + name_w + 10.0 * s;
                        let hint_clip = Rect::from_min_max(
                            Pos2::new(hint_x, inner.min.y),
                            Pos2::new(inner.max.x - m, ry + 30.0 * s),
                        );
                        painter.with_clip_rect(hint_clip).text(
                            Pos2::new(hint_x, ry + 7.0 * s),
                            Align2::LEFT_TOP,
                            exe.parent()
                                .map(|p| p.display().to_string())
                                .unwrap_or_default(),
                            FontId::proportional(12.0 * s),
                            darkgray.gamma_multiply(t * 0.8),
                        );
                    }
                }

                // Path TextBox — Lacrima shows the launcher path; ours
                // is directly editable too.
                let box_rect = Rect::from_min_size(
                    Pos2::new(inner.min.x + m, ry + 32.0 * s),
                    Vec2::new(inner.width() - m * 2.0, 26.0 * s),
                );
                let entry = cfg.emulators.entry(spec.handler.to_string()).or_default();
                crate::settings_text_box(
                    &mut cui,
                    &painter,
                    box_rect,
                    entry,
                    Some(spec.exe_hint),
                    font14.clone(),
                    Some(Color32::from_rgb(0x2B, 0x2B, 0x2B).gamma_multiply(0.4)),
                    Color32::from_gray(105),
                    t,
                    s,
                );
                let mut combo_response = None;
                let mut combo_open = false;
                let mut combo_text = String::new();
                let mut combo_rect = box_rect;
                if let Some(core_section) = core_section.filter(|_| core_select) {
                    combo_rect = Rect::from_min_size(
                        Pos2::new(inner.min.x + m, ry + 64.0 * s),
                        Vec2::new(inner.width() - m * 2.0, 26.0 * s),
                    );
                    let mut cui2 = cui.new_child(
                        UiBuilder::new()
                            .max_rect(combo_rect)
                            .layout(Layout::left_to_right(Align::Center)),
                    );
                    cui2.set_opacity(t);
                    if emu.cores_hint.get(key).map_or(true, |(t, _)| {
                        t.elapsed() > std::time::Duration::from_secs(1)
                    }) {
                        emu.cores_hint.insert(
                            key.to_string(),
                            (
                                std::time::Instant::now(),
                                libretro::installed_cores(core_section),
                            ),
                        );
                    }
                    let cores = emu
                        .cores_hint
                        .get(key)
                        .map(|(_, c)| c.clone())
                        .unwrap_or_default();
                    if let Some(first) = cores.first() {
                        let sel = selected_core(cfg, core_section);
                        if !cores.iter().any(|c| c.id.eq_ignore_ascii_case(sel)) {
                            *sel = first.id.clone();
                            emu.settings_dirty = true;
                        }
                    }
                    let selected = cores
                        .iter()
                        .find(|c| {
                            c.id.eq_ignore_ascii_case(selected_core(cfg, core_section).as_str())
                        })
                        .or_else(|| cores.first());
                    combo_text = selected
                        .map(|c| c.display_name.clone())
                        .unwrap_or_else(|| "No cores installed".to_string());
                    let response = cui2.interact(
                        combo_rect,
                        cui2.scope_id().with(format!("{key}-libretro-core")),
                        Sense::click(),
                    );
                    let popup_id = egui::Popup::default_response_id(&response);
                    combo_open = egui::Popup::is_id_open(cui2.ctx(), popup_id);
                    if !cores.is_empty() {
                        egui::Popup::menu(&response)
                            .width(combo_rect.width())
                            .show(|ui| {
                                ui.set_min_width(ui.available_width());
                                ui.spacing_mut().item_spacing.y = 0.0;
                                egui::ScrollArea::vertical()
                                    .max_height(180.0 * s)
                                    .show(ui, |ui| {
                                        ui.style_mut().wrap_mode =
                                            Some(egui::TextWrapMode::Truncate);
                                        for core in &cores {
                                            if ui
                                                .selectable_label(
                                                    selected_core(cfg, core_section)
                                                        .eq_ignore_ascii_case(&core.id),
                                                    RichText::new(&core.display_name)
                                                        .font(font14.clone()),
                                                )
                                                .clicked()
                                                && *selected_core(cfg, core_section) != core.id
                                            {
                                                *selected_core(cfg, core_section) = core.id.clone();
                                                emu.settings_dirty = true;
                                            }
                                        }
                                    });
                            });
                    }
                    combo_response = Some(response);
                }
                if let Some(response) = combo_response {
                    let fill = if response.is_pointer_button_down_on() {
                        Color32::from_rgb(0x20, 0x20, 0x20)
                    } else if response.hovered() || combo_open {
                        Color32::from_rgb(0x34, 0x34, 0x34)
                    } else {
                        Color32::from_rgb(0x2B, 0x2B, 0x2B)
                    };
                    painter.rect_filled(
                        combo_rect,
                        CornerRadius::same(4),
                        fill.gamma_multiply(0.55 * t),
                    );
                    painter.rect_stroke(
                        combo_rect,
                        CornerRadius::same(4),
                        Stroke::new(
                            1.0,
                            Color32::from_gray(if response.hovered() { 125 } else { 85 })
                                .gamma_multiply(t),
                        ),
                        StrokeKind::Inside,
                    );
                    let text_clip = Rect::from_min_max(
                        Pos2::new(combo_rect.min.x + 10.0 * s, combo_rect.min.y),
                        Pos2::new(combo_rect.max.x - 30.0 * s, combo_rect.max.y),
                    );
                    let text_color = if combo_text == "No cores installed" {
                        darkgray
                    } else {
                        whitesmoke
                    };
                    painter.with_clip_rect(text_clip).text(
                        Pos2::new(text_clip.min.x, combo_rect.center().y),
                        Align2::LEFT_CENTER,
                        combo_text,
                        font14.clone(),
                        text_color.gamma_multiply(t),
                    );
                    let chevron = Rect::from_center_size(
                        Pos2::new(combo_rect.max.x - 17.0 * s, combo_rect.center().y),
                        Vec2::new(9.0 * s, 5.0 * s),
                    );
                    let points = if combo_open {
                        vec![
                            chevron.left_bottom(),
                            chevron.right_bottom(),
                            chevron.center_top(),
                        ]
                    } else {
                        vec![
                            chevron.left_top(),
                            chevron.right_top(),
                            chevron.center_bottom(),
                        ]
                    };
                    painter.add(Shape::convex_polygon(
                        points,
                        Color32::from_gray(145).gamma_multiply(t),
                        Stroke::NONE,
                    ));
                    if response.hovered() {
                        cui.ctx().set_cursor_icon(CursorIcon::PointingHand);
                    }
                }

                // Right-aligned button row — Lacrima's
                // Set default | Browse | Clear | Download. A job
                // under a sibling section's key counts too — shared
                // handlers (RetroArch, Dolphin) install into one
                // directory, so only one can run at a time.
                let downloading = emu.dl.values().any(|j| j.handler == spec.handler);
                let is_default = cfg
                    .default_handlers
                    .get(spec.section)
                    .is_some_and(|h| h == spec.handler);
                let has_path = cfg
                    .emulators
                    .get(spec.handler)
                    .is_some_and(|p| !p.trim().is_empty());
                let btn_font = FontId::proportional(14.0 * s);
                let measure = |p: &egui::Painter, text: &str| {
                    p.layout_no_wrap(text.to_owned(), btn_font.clone(), Color32::WHITE)
                        .rect
                        .width()
                        + 30.0 * s
                };
                // The extra combo row pushes the buttons down on the
                // 3DS card.
                let by = ry + if core_select { 96.0 } else { 68.0 } * s;
                let mut bx = inner.max.x - m;

                // Download (green #1E6B3A) — reads "Update" once a
                // managed install exists; the worker path is the same
                // (fetch newest release → overwrite the managed dir).
                let dl_label =
                    if emu.installed_hint.get(spec.handler).is_some_and(|(_, p)| p.is_some()) {
                        "Update"
                    } else {
                        "Download"
                    };
                let w = measure(&painter, dl_label);
                bx -= w;
                let (dl_clicked, _) = crate::flat_button(
                    &mut cui,
                    Pos2::new(bx, by),
                    dl_label,
                    s,
                    !downloading,
                    Color32::from_rgb(0x1E, 0x6B, 0x3A),
                    Color32::WHITE,
                    t,
                );
                if dl_clicked {
                    emu.dl.insert(
                        key.to_string(),
                        DlJob {
                            handler: spec.handler,
                            name: spec.name,
                            cores: None,
                            shared: (spec.download)(),
                        },
                    );
                    emu.dl_msg.remove(key);
                }
                bx -= 12.0 * s;

                // RetroArch-backed sections: the Libretro core
                // packages download separately from the frontend —
                // and only the cores matching THIS section's filter.
                if let Some(core_section) = core_section.filter(|_| core_select) {
                    let w = measure(&painter, "Download all cores");
                    bx -= w;
                    let (cores_clicked, _) = crate::flat_button(
                        &mut cui,
                        Pos2::new(bx, by),
                        "Download all cores",
                        s,
                        !downloading,
                        Color32::from_rgb(0x1E, 0x6B, 0x3A),
                        Color32::WHITE,
                        t,
                    );
                    if cores_clicked {
                        emu.dl.insert(
                            key.to_string(),
                            DlJob {
                                handler: spec.handler,
                                name: spec.name,
                                cores: Some(core_section),
                                shared: libretro::download_cores(core_section),
                            },
                        );
                        emu.dl_msg.remove(key);
                    }
                    bx -= 12.0 * s;
                }

                // Clear (dark red #3A2020 — Lacrima shows it only when
                // a path is set).
                if has_path {
                    let w = measure(&painter, "Clear");
                    bx -= w;
                    let (clr, _) = crate::flat_button(
                        &mut cui,
                        Pos2::new(bx, by),
                        "Clear",
                        s,
                        true,
                        Color32::from_rgb(0x3A, 0x20, 0x20),
                        Color32::WHITE,
                        t,
                    );
                    if clr {
                        cfg.emulators.remove(spec.handler);
                        emu.settings_dirty = true;
                    }
                    bx -= 12.0 * s;
                }

                // Browse.
                {
                    let w = measure(&painter, "Browse");
                    bx -= w;
                    let (browse, _) = crate::flat_button(
                        &mut cui,
                        Pos2::new(bx, by),
                        "Browse",
                        s,
                        true,
                        Color32::from_rgb(0x22, 0x22, 0x22),
                        Color32::WHITE,
                        t,
                    );
                    if browse {
                        if let Some(file) = rfd::FileDialog::new()
                            .set_title(spec.dialog_title)
                            .add_filter(spec.name, &["exe"])
                            .pick_file()
                        {
                            cfg.emulators
                                .insert(spec.handler.into(), file.to_string_lossy().into_owned());
                            emu.settings_dirty = true;
                        }
                    }
                    bx -= 12.0 * s;
                }

                // Set default (blue #1E4B7A) / Default chip (#7CFF7C).
                if is_default {
                    painter.text(
                        Pos2::new(bx - 8.0 * s, by + 15.0 * s),
                        Align2::RIGHT_CENTER,
                        "Default",
                        btn_font.clone(),
                        Color32::from_rgb(0x7C, 0xFF, 0x7C).gamma_multiply(t),
                    );
                } else {
                    let w = measure(&painter, "Set default");
                    bx -= w;
                    let (set_def, _) = crate::flat_button(
                        &mut cui,
                        Pos2::new(bx, by),
                        "Set default",
                        s,
                        true,
                        Color32::from_rgb(0x1E, 0x4B, 0x7A),
                        Color32::WHITE,
                        t,
                    );
                    if set_def {
                        cfg.default_handlers
                            .insert(spec.section.into(), spec.handler.into());
                        emu.settings_dirty = true;
                    }
                }

                // Progress block (Lacrima's IsDownloading row) + the
                // last result line. Finished jobs are released by
                // whichever card renders first — the result is keyed
                // to the owner so the right card shows the message
                // and refreshes the right core list.
                let py = by + 38.0 * s;
                let finished: Vec<String> = emu
                    .dl
                    .iter()
                    .filter(|(_, job)| {
                        job.shared
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .done
                            .is_some()
                    })
                    .map(|(k, _)| k.clone())
                    .collect();
                for k in finished {
                    if let Some(job) = emu.dl.remove(&k) {
                        let res = job
                            .shared
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .done
                            .clone()
                            .unwrap_or_else(|| Err("download aborted".to_string()));
                        let msg = match res {
                            Ok(result) => {
                                if let Some(core_section) = job.cores {
                                    // The core pack returns a summary,
                                    // not a path — re-default the
                                    // selection to the first install
                                    // when the stored id is gone.
                                    let cores = libretro::installed_cores(core_section);
                                    emu.cores_hint.insert(
                                        core_section.key().to_string(),
                                        (std::time::Instant::now(), cores.clone()),
                                    );
                                    if let Some(first) = cores.first() {
                                        let sel = selected_core(cfg, core_section);
                                        if !cores.iter().any(|c| c.id.eq_ignore_ascii_case(sel)) {
                                            *sel = first.id.clone();
                                        }
                                    }
                                    emu.settings_dirty = true;
                                    result
                                } else {
                                    cfg.emulators.insert(job.handler.into(), result);
                                    emu.settings_dirty = true;
                                    emu.installed_hint.remove(job.handler);
                                    format!("{} installed", job.name)
                                }
                            }
                            Err(e) => e,
                        };
                        emu.dl_msg.insert(k, msg);
                    }
                }
                let mut status_line = emu.dl_msg.get(key).cloned();
                if let Some(job) = emu.dl.get(key) {
                    let (stage, frac) = {
                        let p = job.shared.lock().unwrap_or_else(|e| e.into_inner());
                        (p.stage.clone(), p.frac)
                    };
                    // Keep repainting while the download runs —
                    // egui is reactive, so without this the bar
                    // only moves on input events.
                    ui.ctx().request_repaint();
                    let track = Rect::from_min_size(
                        Pos2::new(inner.min.x + m, py),
                        Vec2::new(inner.width() - m * 2.0, 6.0 * s),
                    );
                    painter.rect_filled(
                        track,
                        CornerRadius::same(3),
                        Color32::from_gray(50).gamma_multiply(t),
                    );
                    painter.rect_filled(
                        Rect::from_min_size(
                            track.min,
                            Vec2::new(track.width() * frac, track.height()),
                        ),
                        CornerRadius::same(3),
                        Color32::from_rgb(0x1E, 0x6B, 0x3A).gamma_multiply(t),
                    );
                    status_line = Some(stage);
                }
                // Status + hint share the card's inner width — clip
                // both so a long download summary can't spill past
                // the right edge and over the next card.
                let foot_clip = Rect::from_min_max(
                    Pos2::new(inner.min.x + m, inner.min.y),
                    Pos2::new(inner.max.x - m, inner.max.y),
                );
                let foot_painter = painter.with_clip_rect(foot_clip);
                if let Some(msg) = status_line {
                    // Fixed slot above the hint — ~14px of clear
                    // margin between the status and the hint text.
                    foot_painter.text(
                        Pos2::new(inner.min.x + m, inner.max.y - 36.0 * s),
                        Align2::LEFT_BOTTOM,
                        msg,
                        FontId::proportional(13.0 * s),
                        Color32::from_gray(0xCC).gamma_multiply(t),
                    );
                }
                // Launch hint — where games come from.
                foot_painter.text(
                    Pos2::new(inner.min.x + 12.0 * s, inner.max.y - 10.0 * s),
                    Align2::LEFT_BOTTOM,
                    "Add games in the Emulation view (right-click → Add Roms), then double-click a card to play.",
                    FontId::proportional(13.0 * s),
                    darkgray.gamma_multiply(t),
                );
            } else {
                painter.text(
                    inner.center(),
                    Align2::CENTER_CENTER,
                    "No emulator handlers configured for this section yet",
                    FontId::proportional(16.0 * s),
                    darkgray.gamma_multiply(t),
                );
            }
        }
        y += card.height() + 12.0 * s;
    }

    // Scroll bookkeeping: clamp against the real content height and
    // show the thin scrollbar thumb when it overflows.
    let content_h = (y + scroll) - (panel.min.y + 95.0 * s);
    let max_scroll = (content_h - body.height()).max(0.0);
    scroll = scroll.min(max_scroll);
    ui.ctx().data_mut(|d| d.insert_persisted(scroll_id, scroll));
    if max_scroll > 1.0 {
        let thumb_h = (body.height() * (body.height() / content_h)).max(24.0);
        let thumb_y = body.min.y + (body.height() - thumb_h) * (scroll / max_scroll);
        let thumb = Rect::from_min_size(
            Pos2::new(body.max.x - 5.0, thumb_y),
            Vec2::new(3.0, thumb_h),
        );
        ui.painter().rect_filled(
            thumb,
            CornerRadius::same(2),
            Color32::from_white_alpha(70).gamma_multiply(t),
        );
    }
}

/// Lacrima's RenderOptionsOverlay — a right-side panel covering the
/// item area only (the band and section strip stay visible). Only
/// the first ("Rendering") tab is implemented; every control writes
/// the live RenderOpts, which the caller writes through to its
/// `cfg.render` slot per change — Lacrima's SectionSettings
/// AutoSave. Shared by the Emulation and Re/Decomp views; returns
/// true when the opts changed (the caller owns the dirty flag).
pub(crate) fn render_panel(
    ui: &mut egui::Ui,
    open: &mut bool,
    render: &mut settings::RenderOpts,
    live: bool,
    cap_shader: Option<&cap_shader::CaptureShader>,
    n64: bool,
    area: Rect,
    alpha: f32,
    interactive: bool,
    s: f32,
) -> bool {
    // The panel only exists while a capture runs — a session ending
    // slides it closed instead of leaving a floating settings slab.
    if !live {
        *open = false;
    }
    // Same slide as the global settings overlay — 0.3s wall-clock
    // animate_bool + ease_out_cubic; the panel just slides out and
    // back over the content.
    let slide =
        ui.ctx()
            .animate_bool_with_time(ui.scope_id().with("render-panel-slide"), *open, 0.3);
    let t = crate::ease_out_cubic(slide);
    if t <= 0.001 {
        return false;
    }
    // The view scale `s` shrinks with the window — panel contents
    // stay readable via a floor; geometry matches the settings
    // overlay (38% slab over the full content height).
    let ps = s.clamp(0.56, 0.82);
    let w = (area.width() * 0.30).clamp(230.0, area.width());
    let panel = Rect::from_min_max(Pos2::new(area.max.x - w * t, area.min.y), area.max);
    let painter = ui.painter().clone();
    painter.rect_filled(panel, 0.0, Color32::from_black_alpha((242.0 * alpha) as u8));
    painter.vline(
        panel.min.x,
        panel.y_range(),
        Stroke::new(s.max(1.0), Color32::from_white_alpha((51.0 * alpha) as u8)),
    );
    // Clicking the exposed content left of the panel closes it —
    // the panel itself swallows clicks (settings overlay pattern).
    let outside = Rect::from_min_max(area.min, Pos2::new(panel.min.x, area.max.y));
    if ui
        .interact(outside, ui.scope_id().with("render-scrim"), Sense::click())
        .clicked()
    {
        *open = false;
    }
    let _ = ui.interact(panel, ui.scope_id().with("render-panel"), Sense::click());

    // Contents live in a FIXED-WIDTH rect anchored at panel.min
    // and extending past the screen edge (settings-overlay style:
    // contents are laid out once at full width and translate with
    // the panel). If `inner` were derived from the visible `panel`
    // sliver, its width would grow during the slide and egui would
    // reflow the rows every frame — the "area shrinking" look.
    let inner = Rect::from_min_max(
        panel.min + Vec2::new(28.0 * ps, 18.0 * ps),
        Pos2::new(panel.min.x + w - 28.0 * ps, area.max.y - 18.0 * ps),
    );
    let mut pui = ui.new_child(
        UiBuilder::new()
            .max_rect(inner)
            .layout(Layout::top_down(Align::Min)),
    );
    pui.set_clip_rect(inner.intersect(area));
    if !(interactive && slide > 0.999) {
        pui.disable();
    }

    let before = render.clone();
    let accent = Color32::from_rgb(0x12, 0xC0, 0xF0);

    // Header — the tab name at title size + a painted X close
    // (the "✕" char isn't in the UI font — it rendered as a
    // checkbox-like tofu box).
    let mut close = false;
    pui.horizontal(|ui| {
        let r = ui.label(
            RichText::new("Rendering")
                .size(20.0 * ps)
                .strong()
                .color(Color32::WHITE),
        );
        // Accent underline marks it as the selected tab — future
        // tabs render at the same title size.
        ui.painter().hline(
            r.rect.min.x..=r.rect.max.x,
            r.rect.max.y + 3.0 * ps,
            Stroke::new(2.0 * ps, accent),
        );
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            let (xr, resp) = ui.allocate_exact_size(Vec2::splat(26.0 * ps), Sense::click());
            if resp.clicked() {
                close = true;
            }
            if resp.hovered() {
                ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
            }
            let c = xr.center();
            let k = 5.5 * ps;
            let stroke = Stroke::new(
                1.8 * ps,
                (if resp.hovered() {
                    Color32::WHITE
                } else {
                    Color32::from_gray(170)
                })
                .gamma_multiply(alpha),
            );
            ui.painter()
                .line_segment([c + Vec2::new(-k, -k), c + Vec2::new(k, k)], stroke);
            ui.painter()
                .line_segment([c + Vec2::new(k, -k), c + Vec2::new(-k, k)], stroke);
        });
    });
    if close {
        *open = false;
    }
    pui.add_space(6.0 * ps);
    ui.painter().hline(
        inner.min.x..=inner.max.x,
        pui.cursor().min.y,
        Stroke::new(1.0, Color32::from_white_alpha(28)),
    );
    pui.add_space(14.0 * ps);

    // Rows — scrollable if the item area is shorter than the list.
    egui::ScrollArea::vertical()
        .auto_shrink([false; 2])
        .show(&mut pui, |pui| {
            render_panel_rows(pui, render, cap_shader, n64, ps);
        });

    *render != before
}

fn render_panel_rows(
    pui: &mut egui::Ui,
    render: &mut settings::RenderOpts,
    cap_shader: Option<&cap_shader::CaptureShader>,
    n64: bool,
    ps: f32,
) {
    // N64 section: controller port 1's accessory (the default for games
    // without their own choice in the capture menu) and the Rumble Pak's
    // gamepad vibration.
    if n64 {
        pui.horizontal(|ui| {
            row_label(ui, "Accessory", ps);
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                egui::ComboBox::from_id_salt("render-n64-accessory")
                    .selected_text(n64_accessory_name(render.n64_accessory))
                    .width(170.0 * ps)
                    .show_ui(ui, |ui| {
                        for v in [n64::ACC_AUTO, n64::ACC_PAK, n64::ACC_RUMBLE, n64::ACC_NONE] {
                            ui.selectable_value(&mut render.n64_accessory, v, n64_accessory_name(v));
                        }
                    })
                    .response
                    .on_hover_text("Auto = Rumble Pak, or the Controller Pak for games that save on it");
            });
        });
        pui.add_space(10.0 * ps);
        render_toggle(pui, "Rumble", &mut render.n64_rumble, ps);
        render_slider(pui, "Rumble Strength", &mut render.n64_rumble_strength, 0.0, 1.0, 1.0, ps);
        pui.add_space(6.0 * ps);
    }
    // SelectedStretch — Uniform / UniformToFill / Fill.
    pui.horizontal(|ui| {
        row_label(ui, "Stretch", ps);
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            egui::ComboBox::from_id_salt("render-stretch")
                .selected_text(
                    ["Uniform", "Uniform to Fill", "Fill"][render.stretch.min(2) as usize],
                )
                .width(170.0 * ps)
                .show_ui(ui, |ui| {
                    for (i, n) in ["Uniform", "Uniform to Fill", "Fill"].iter().enumerate() {
                        ui.selectable_value(&mut render.stretch, i as u8, *n);
                    }
                });
        });
    });
    pui.add_space(10.0 * ps);

    render_slider(
        pui,
        "Brightness",
        &mut render.brightness,
        0.25,
        2.0,
        1.0,
        ps,
    );
    render_slider(
        pui,
        "Saturation",
        &mut render.saturation,
        0.0,
        2.0,
        1.0,
        ps,
    );
    render_slider(
        pui,
        "Overlay Opacity",
        &mut render.overlay_opacity,
        0.05,
        1.0,
        0.55,
        ps,
    );

    render_toggle(pui, "Disable VSync", &mut render.disable_vsync, ps);
    render_toggle(
        pui,
        "Remove side pillars",
        &mut render.remove_pillars,
        ps,
    );
    pui.add_space(6.0 * ps);
    render_toggle(pui, "Show Stats Overlay", &mut render.stats_overlay, ps);
    render_toggle(
        pui,
        "Show Frametime Graph",
        &mut render.frametime_graph,
        ps,
    );
    render_toggle(pui, "Show GPU Info", &mut render.gpu_info, ps);
    pui.add_space(6.0 * ps);

    // PortalCaptureTint — an RGB multiply over the capture.
    pui.horizontal(|ui| {
        row_label(ui, "Color Tint", ps);
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if ui
                .add(egui::Button::new(RichText::new("Reset").size(12.0 * ps)).frame(true))
                .on_hover_text("Reset to white (no tint)")
                .clicked()
            {
                render.tint = [255, 255, 255];
            }
            let [r, g, b] = render.tint;
            let mut c = Color32::from_rgb(r, g, b);
            if ui.color_edit_button_srgba(&mut c).changed() {
                render.tint = [c.r(), c.g(), c.b()];
            }
        });
    });
    pui.add_space(6.0 * ps);

    // SelectedShaderPath — the bundled capture post-process shaders
    // (Lacrima's "Shader file" ComboBox); hidden when the GPU path
    // isn't available.
    if let Some(cs) = cap_shader {
        pui.horizontal(|ui| {
            row_label(ui, "Shader", ps);
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let selected = if render.shader.is_empty() {
                    "None".to_string()
                } else {
                    render.shader.clone()
                };
                egui::ComboBox::from_id_salt("render-shader")
                    .selected_text(selected)
                    .width(170.0 * ps)
                    .show_ui(ui, |ui| {
                        ui.selectable_value(&mut render.shader, String::new(), "None");
                        for n in cs.names() {
                            ui.selectable_value(&mut render.shader, n.clone(), n.clone());
                        }
                    });
            });
        });
    }
}

/// The row label — Lacrima's rows are a left-hand label with the
/// control right-aligned on the same line.
fn row_label(ui: &mut egui::Ui, text: &str, ps: f32) {
    ui.label(
        RichText::new(text)
            .size(15.0 * ps)
            .color(Color32::from_gray(215)),
    );
}

/// Label | slider | "1.00" — Lacrima's Slider + value TextBlock row.
/// Double-click resets to `default` (Lacrima's DoubleTapped reset),
/// handled inside pill_slider's own interact so keyboard focus and
/// arrow-key nudging work exactly like the settings-page sliders.
fn render_slider(
    ui: &mut egui::Ui,
    label: &str,
    v: &mut f32,
    min: f32,
    max: f32,
    default: f32,
    ps: f32,
) {
    ui.horizontal(|ui| {
        row_label(ui, label, ps);
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            ui.label(
                RichText::new(format!("{v:.2}"))
                    .monospace()
                    .size(13.0 * ps)
                    .color(Color32::from_gray(160)),
            );
            let tw = (ui.available_width() - 8.0 * ps).max(40.0 * ps);
            let (track, _) = ui.allocate_exact_size(Vec2::new(tw, 12.0 * ps), Sense::hover());
            crate::pill_slider(
                ui,
                track,
                &format!("rs-{label}"),
                v,
                min,
                max,
                0.01,
                1.0,
                Some(default),
            );
        });
    });
    ui.add_space(12.0 * ps);
}

/// Label | switch + "On"/"Off" — Lacrima's ToggleSwitch row with the
/// state text beside the switch.
fn render_toggle(ui: &mut egui::Ui, label: &str, on: &mut bool, ps: f32) {
    ui.horizontal(|ui| {
        row_label(ui, label, ps);
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            ui.label(
                RichText::new(if *on { "On" } else { "Off" })
                    .size(13.0 * ps)
                    .color(Color32::from_gray(150)),
            );
            let (rect, _) = ui.allocate_exact_size(Vec2::new(46.0 * ps, 24.0 * ps), Sense::hover());
            crate::toggle_switch(ui, rect, &format!("rt-{label}"), on, 1.0);
        });
    });
    ui.add_space(12.0 * ps);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Scan Folder over a PS4 tree: the installed dump is added
    /// whole (never descended into), loose .pkg files are found —
    /// and a short alpha dir name ("Games") must not panic the
    /// worker via the title-id token scanner.
    #[test]
    fn ps4_scan_collects_installed_folders() {
        let base = std::env::temp_dir().join(format!("aes_scan_ps4_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let root = base.join("Games");
        let dump = root.join("CUSA12345 - Bloodborne");
        std::fs::create_dir_all(dump.join("sce_sys")).unwrap();
        std::fs::write(dump.join("sce_sys").join("param.sfo"), b"fake").unwrap();
        // A pkg INSIDE the dump must never surface as its own rom.
        std::fs::write(dump.join("patch.pkg"), b"x").unwrap();
        std::fs::write(root.join("Loose.pkg"), b"x").unwrap();
        let nested = root.join("Stuff").join("Inner");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(nested.join("deep.pkg"), b"x").unwrap();

        // Scanning "Games" exercises the short-name panic path: the
        // installed-folder check inspects each ancestor segment.
        let found = scan_rom_folder(&root, "PS4");
        assert!(found.contains(&dump));
        assert!(found.contains(&root.join("Loose.pkg")));
        assert!(found.contains(&nested.join("deep.pkg")));
        assert!(!found.contains(&dump.join("patch.pkg")));
        let _ = std::fs::remove_dir_all(&base);
    }

    /// Narrow band: right-cluster slots that would reach into the
    /// centered pause button park in the left gap instead of
    /// overlapping it. Wide bands pack normally from the right.
    #[test]
    fn band_slots_relocate_around_pause() {
        let pause = Rect::from_center_size(Pos2::new(400.0, 70.0), Vec2::splat(80.0));
        // pause = 360..440, gap 10 -> intruding centers in (320, 480).
        // Wide band, left toggles at 80/190: nothing intrudes.
        let mut taken = vec![80.0, 190.0];
        let mut left = 300.0;
        let mut rx = 700.0;
        assert_eq!(band_slot(true, false, &mut rx, &mut left, &mut taken, pause, 1.0), 700.0);
        assert_eq!(band_slot(true, false, &mut rx, &mut left, &mut taken, pause, 1.0), 590.0);
        assert_eq!(left, 300.0);
        // Narrower band: 480 stays (its left edge is exactly at the
        // zone's end), 370 intrudes -> parks at left_next=300. The
        // next packed position 260 is clear of the zone but blocks
        // the parked 300; the left gap is full by then, so it keeps
        // its packed spot (degenerate ultra-narrow fallback).
        let mut taken = vec![80.0, 190.0];
        let mut left = 300.0;
        let mut rx = 480.0;
        assert_eq!(band_slot(true, false, &mut rx, &mut left, &mut taken, pause, 1.0), 480.0);
        assert_eq!(band_slot(true, false, &mut rx, &mut left, &mut taken, pause, 1.0), 300.0);
        assert_eq!(left, 410.0);
        assert_eq!(band_slot(true, false, &mut rx, &mut left, &mut taken, pause, 1.0), 260.0);
        // Absent slots never consume a position.
        assert!(band_slot(false, false, &mut rx, &mut left, &mut taken, pause, 1.0).is_nan());
        assert_eq!(rx, 150.0);
        // A slot landing on a left toggle relocates into the free gap:
        // pause at 450 -> zone 400..500, 490 intrudes -> parks at 300.
        let pause2 = Rect::from_center_size(Pos2::new(450.0, 70.0), Vec2::splat(80.0));
        let mut taken2 = vec![80.0, 190.0];
        let mut left2 = 300.0;
        let mut rx2 = 600.0;
        assert_eq!(band_slot(true, false, &mut rx2, &mut left2, &mut taken2, pause2, 1.0), 600.0);
        assert_eq!(band_slot(true, false, &mut rx2, &mut left2, &mut taken2, pause2, 1.0), 300.0);
        assert_eq!(left2, 410.0);
        // force_park relocates even a slot that would not intrude.
        let mut taken3 = vec![80.0, 190.0];
        let mut left3 = 300.0;
        let mut rx3 = 700.0;
        assert_eq!(
            band_slot(true, true, &mut rx3, &mut left3, &mut taken3, pause, 1.0),
            300.0
        );
    }

    /// A window that keeps its chrome (cloak-path kinds: Decomp,
    /// Dolphin, Cemu, Eden) captures the title bar in the frame —
    /// the fit must use the client size and the sub-rect must crop
    /// the non-client area. Borderless geometry is an identity.
    #[test]
    fn client_frame_fit_crops_chrome() {
        // 1600x932 window: 8px side/bottom borders + 32px caption →
        // 1584x900 client.
        let cf = (1600.0, 932.0, 8.0, 32.0, 1584.0, 900.0);
        let (cw, ch, (pl, pr), sub) = client_frame_fit_of(cf, 1600, 932, (0.0, 0.0));
        assert_eq!((cw, ch), (1584, 900));
        let sub = sub.expect("chrome window crops");
        assert!((sub.min.x - 8.0 / 1600.0).abs() < 1e-6);
        assert!((sub.min.y - 32.0 / 932.0).abs() < 1e-6);
        assert!((sub.width() - 1584.0 / 1600.0).abs() < 1e-6);
        assert_eq!((pl, pr), (0.0, 0.0));
        // Pillar insets shift from frame space into client space:
        // 100px left bar → 92px in client px; right bar measured
        // from the frame edge loses the trailing 8px border.
        let (_, _, (pl, pr), _) = client_frame_fit_of(cf, 1600, 932, (100.0, 50.0));
        assert_eq!((pl, pr), (92.0, 42.0));
        // Borderless (off 0, client == frame) → identity, no sub-rect.
        let (cw, ch, p, sub) =
            client_frame_fit_of((1920.0, 1080.0, 0.0, 0.0, 1920.0, 1080.0), 1920, 1080, (9.0, 9.0));
        assert_eq!((cw, ch), (1920, 1080));
        assert_eq!(p, (9.0, 9.0));
        assert!(sub.is_none());
        // Broken containment (mid-resize) → identity fallback.
        let (cw, ch, _, sub) =
            client_frame_fit_of((800.0, 600.0, -10.0, 0.0, 900.0, 600.0), 800, 600, (0.0, 0.0));
        assert_eq!((cw, ch), (800, 600));
        assert!(sub.is_none());
    }

    /// A content-space uv composed through the client sub-rect lands
    /// inside the frame's client area — the tunnel maps clicks and
    /// the draw samples pixels through this same transform, so
    /// window chrome can never shift them.
    #[test]
    fn uv_in_frame_composes() {
        let sub = Rect::from_min_size(Pos2::new(0.1, 0.2), Vec2::new(0.8, 0.6));
        let inner = Rect::from_min_size(Pos2::new(0.25, 0.5), Vec2::new(0.5, 0.5));
        let out = uv_in_frame(sub, inner);
        assert!((out.min.x - (0.1 + 0.25 * 0.8)).abs() < 1e-6);
        assert!((out.min.y - (0.2 + 0.5 * 0.6)).abs() < 1e-6);
        assert!((out.width() - 0.5 * 0.8).abs() < 1e-6);
        assert!((out.height() - 0.5 * 0.6).abs() < 1e-6);
    }

    /// Forced aspect is display-side only: `dest` takes the forced
    /// aspect while the uv center-crops the same slice of the frame —
    /// no window resize, and `None` reverts to the frame's own
    /// aspect instantly (the old SetWindowPos path blacked the
    /// capture permanently once the hidden renderer died).
    #[test]
    fn frame_dest_uv_forced_aspect_crops_not_resizes() {
        let rect = Rect::from_min_size(Pos2::ZERO, Vec2::new(1600.0, 900.0));
        // 16:9 frame forced to 4:3 → dest is the centered 4:3 region
        // (1200x900) and the uv keeps full height over the middle
        // 75% of the width.
        let (dest, uv) =
            frame_dest_uv(rect, 1920, 1080, 0.0, 0, (0.0, 0.0), Some(4.0 / 3.0), 0.0);
        assert!((dest.width() / dest.height() - 4.0 / 3.0).abs() < 0.01);
        assert!((dest.center().x - 800.0).abs() < 1.0);
        assert!((uv.min.x - 0.125).abs() < 0.01);
        assert!((uv.width() - 0.75).abs() < 0.01);
        assert!(uv.min.y.abs() < 1e-6 && (uv.height() - 1.0).abs() < 1e-6);
        // No force → frame's own aspect, full-frame uv.
        let (dest2, uv2) =
            frame_dest_uv(rect, 1920, 1080, 0.0, 0, (0.0, 0.0), None, 0.0);
        assert!((dest2.width() / dest2.height() - 16.0 / 9.0).abs() < 0.01);
        assert!((uv2.width() - 1.0).abs() < 1e-6);
        // Wider force (32:9) → full width, top/bottom crop.
        let (_, uv3) = frame_dest_uv(
            rect,
            1920,
            1080,
            0.0,
            0,
            (0.0, 0.0),
            Some(32.0 / 9.0),
            0.0,
        );
        assert!((uv3.width() - 1.0).abs() < 1e-6);
        assert!(uv3.height() < 0.6);
    }

    /// The display-aspect hint (FrameSlot::aspect) — PSX native modes
    /// have non-square pixels: a 640x240 framebuffer displays at 4:3.
    /// The dest must fit 4:3 while the uv samples the WHOLE frame —
    /// forcing the same shape through `force` would center-crop the
    /// sides away instead.
    #[test]
    fn frame_dest_uv_display_aspect_stretches_not_crops() {
        let rect = Rect::from_min_size(Pos2::ZERO, Vec2::new(1600.0, 900.0));
        // 640x240 in a 16:9-ish rect → 4:3 dest (1200x900), full uv.
        let (dest, uv) = frame_dest_uv(rect, 640, 240, 0.0, 0, (0.0, 0.0), None, 4.0 / 3.0);
        assert!((dest.width() / dest.height() - 4.0 / 3.0).abs() < 0.01);
        assert!((uv.width() - 1.0).abs() < 1e-6 && (uv.height() - 1.0).abs() < 1e-6);
        // 320x240 (already 4:3 pixels) is unaffected — par == 1.
        let (dest2, uv2) = frame_dest_uv(rect, 320, 240, 0.0, 0, (0.0, 0.0), None, 4.0 / 3.0);
        assert!((dest2.width() - dest.width()).abs() < 0.01);
        assert!((uv2.width() - 1.0).abs() < 1e-6);
        // A 16:9 force on top crops vertically to the 16:9 slice of
        // the 4:3 display, same semantics as external captures.
        let (_, uv3) =
            frame_dest_uv(rect, 640, 240, 0.0, 0, (0.0, 0.0), Some(16.0 / 9.0), 4.0 / 3.0);
        assert!((uv3.width() - 1.0).abs() < 1e-6);
        assert!((uv3.height() - (4.0 / 3.0) / (16.0 / 9.0)).abs() < 0.01);
    }

    /// The balance split: when the lanes flanking the pause hold the
    /// same icon count, the innermost right-cluster slots park left
    /// so the band reads symmetric (`spill_from` is the present-icon
    /// ordinal where spilling begins).
    #[test]
    fn band_spill_balances_icons_around_pause() {
        // 2 left (list + viewport) vs 4 right (power/tun/sliders/
        // layout, setup hidden by the session): with left room for
        // one, the innermost spills -> 3 left / 3 right.
        assert_eq!(band_spill_from(2, 4, 3, 1), 3);
        // More left room does not spill extra icons past the balance.
        assert_eq!(band_spill_from(2, 4, 3, 2), 3);
        // No left room at all: nothing spills.
        assert_eq!(band_spill_from(2, 4, 3, 0), 4);
        // 8 icons, two free left lanes: 4 / 4.
        assert_eq!(band_spill_from(2, 6, 4, 2), 4);
        // Right side already the smaller one: untouched.
        assert_eq!(band_spill_from(3, 2, 5, 3), 2);
        // Right lane capped by the pause zone: the excess spills.
        assert_eq!(band_spill_from(1, 4, 2, 3), 2);
        // No left room -> the capped right lane just overflows-packed
        // (degenerate, same as before balancing existed).
        assert_eq!(band_spill_from(1, 4, 2, 0), 4);
    }

    /// Play routing: the running game un-dismisses the viewport, a
    /// different game while a session runs queues the pending
    /// launch + close, and with no session Play launches directly —
    /// a double-click during capture must never just re-show the
    /// running game's viewport when the target differs.
    #[test]
    fn play_routes_pending_launch_for_another_game() {
        assert_eq!(play_route(true, true), PlayRoute::UnDismiss);
        assert_eq!(play_route(true, false), PlayRoute::QueuePending);
        assert_eq!(play_route(false, false), PlayRoute::Launch);
    }

    /// The emulation band's cover-layout cycles its own persisted key —
    /// the shared CoverLayoutMode regression: cycling one view used to
    /// switch the other. Emulation.CoverLayoutMode and
    /// Carousel.LayoutMode must serialize and round-trip independently.
    #[test]
    fn cover_layout_modes_are_independent() {
        let mut s = settings::Settings::default();
        s.emulation.cover_layout_mode = 2;
        s.carousel.layout_mode = 1;
        let json = serde_json::to_string(&s).unwrap();
        let mut back: settings::Settings = serde_json::from_str(&json).unwrap();
        assert_eq!(back.emulation.cover_layout_mode, 2);
        assert_eq!(back.carousel.layout_mode, 1);
        // Cycling the emulation mode leaves the carousel's alone.
        back.emulation.cover_layout_mode = (back.emulation.cover_layout_mode + 1) % 3;
        assert_eq!(back.emulation.cover_layout_mode, 0);
        assert_eq!(back.carousel.layout_mode, 1);
    }

    /// Dismissing the capture viewport — the ⇄ switch's hide half,
    /// shared by the band button, Tab-to-cards during capture and
    /// Enter-opening another section mid-session — must drop
    /// game-fullscreen and the input tunnel: with no capture on
    /// screen both have nothing to drive.
    #[test]
    fn dismiss_viewport_drops_fullscreen_and_tunnel() {
        let mut emu = EmuView::new();
        emu.viewport_dismissed = false;
        emu.game_fs = true;
        emu.input_tun = true;
        emu.dismiss_viewport();
        assert!(emu.viewport_dismissed);
        assert!(!emu.game_fs);
        assert!(!emu.input_tun);
    }

    /// The ⇄ switch shared by the band button and Ctrl+S: hide
    /// clears fullscreen + tunnel, show just restores the capture.
    #[test]
    fn toggle_viewport_round_trips() {
        let mut emu = EmuView::new();
        emu.toggle_viewport();
        assert!(emu.viewport_dismissed);
        emu.toggle_viewport();
        assert!(!emu.viewport_dismissed);
        emu.game_fs = true;
        emu.input_tun = true;
        emu.toggle_viewport();
        assert!(emu.viewport_dismissed);
        assert!(!emu.game_fs);
        assert!(!emu.input_tun);
    }

    /// Capture fullscreen (double-click / context menu / Ctrl+E):
    /// entering while the list is showing jumps straight into the
    /// fullscreen capture — the flag alone does nothing while the
    /// viewport is dismissed. Exiting stays on the current surface.
    #[test]
    fn fullscreen_enter_unhides_viewport() {
        let mut emu = EmuView::new();
        emu.viewport_dismissed = true;
        emu.toggle_fullscreen();
        assert!(emu.game_fs);
        assert!(!emu.viewport_dismissed);
        emu.toggle_fullscreen();
        assert!(!emu.game_fs);
        assert!(!emu.viewport_dismissed);
    }

    /// The input tunnel (mouse emulation) — the band's pointer icon
    /// and Ctrl+M share this flip; the capture dismiss path (Esc
    /// aside) is what force-clears it.
    #[test]
    fn input_tunnel_toggles() {
        let mut emu = EmuView::new();
        emu.toggle_input_tunnel();
        assert!(emu.input_tun);
        emu.toggle_input_tunnel();
        assert!(!emu.input_tun);
    }

    /// The embedded PSX core has no window to tunnel into — its pad
    /// reads egui key state directly, so the tunnel flag must never
    /// engage for it. If it did, the INPUT→EMULATOR badge shows on
    /// every launch, the first Esc gets eaten as "release tunnel",
    /// and double-click fullscreen stops working.
    #[test]
    fn input_tunnel_noops_for_embedded_psx() {
        let mut emu = EmuView::new();
        emu.session = Some(Session::Psx(psx::Session::dummy(PathBuf::from("g.cue"))));
        emu.toggle_input_tunnel();
        assert!(!emu.input_tun);
        // A stale flag force-clears too, not toggles off-one-behind.
        emu.input_tun = true;
        emu.toggle_input_tunnel();
        assert!(!emu.input_tun);
    }

    /// Ctrl+Q / Esc's session branch: stopping with no session must be
    /// a clean no-op — the guard in `stop_session` is what keeps a
    /// stray keypress between teardown and relaunch from touching
    /// `pending_launch` or panicking on the absent session.
    /// A built-in core (AruanPSX) has no executable: its configured
    /// "path" is the PSX BIOS, which used to resolve as the setup exe
    /// (no icon; a click launched the BIOS file). It now never does —
    /// the tile shows the AES icon and opens AES's own settings.
    #[test]
    fn builtin_handler_uses_aes_icon_not_its_firmware() {
        assert!(is_builtin_handler(ARUANPSX_HANDLER));
        assert!(!is_builtin_handler(DUCKSTATION_HANDLER));
        let dir = std::env::temp_dir().join(format!("aes_builtin_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let bios = dir.join("SCPH1001.BIN");
        std::fs::write(&bios, b"bios").unwrap();
        let mut cfg = settings::Emulation::default();
        cfg.emulators.insert(ARUANPSX_HANDLER.into(), bios.to_string_lossy().into_owned());
        let mut emu = EmuView::new();
        emu.loaded_key = Some(PSX_SECTION.to_string());
        assert_eq!(emu.active_handler(&cfg).as_deref(), Some(ARUANPSX_HANDLER));
        assert_eq!(emu.setup_exe(&cfg), None, "the BIOS is not an executable");
        let [w, h] = aes_icon_size();
        assert!(w > 0 && h > 0 && aes_icon_rgba().len() == w * h * 4, "AES icon decodes");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// FBN defaults to the embedded AruanCPSX core when no handler
    /// is pinned. Unpinned, a launch arms the RetroArch fallback (the
    /// core only runs CPS-1 sets); pinned, it doesn't — the core's
    /// error is shown instead. Either way there's no exe to resolve.
    #[test]
    fn fbn_defaults_to_embedded_cps_with_retroarch_fallback() {
        assert!(is_builtin_handler(ARUANCPSX_HANDLER));
        assert_eq!(fallback_handler(FBN_SECTION), Some(ARUANCPSX_HANDLER));
        assert_eq!(embedded_handler(FBN_SECTION).map(|e| e.0), Some(ARUANCPSX_HANDLER));
        // ARCADE stays on RetroArch.
        assert_eq!(fallback_handler(ARCADE_SECTION), Some(RETROARCH_HANDLER));

        let dir = std::env::temp_dir().join(format!("aes_cps_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let game = dir.join("notcps.zip");
        std::fs::write(&game, b"not a zip").unwrap();
        let mut cfg = settings::Emulation::default();
        let mut emu = EmuView::new();
        emu.loaded_key = Some(FBN_SECTION.to_string());
        assert_eq!(emu.active_handler(&cfg).as_deref(), Some(ARUANCPSX_HANDLER));
        assert_eq!(emu.setup_exe(&cfg), None);

        emu.launch(&cfg, &game);
        assert_eq!(emu.embedded_fallback.as_deref(), Some(game.as_path()));
        let res = emu.launch_rx.take().expect("worker started").recv().unwrap();
        assert!(res.is_err(), "a non-CPS file must be refused (→ RetroArch)");

        cfg.default_handlers.insert(FBN_SECTION.into(), ARUANCPSX_HANDLER.into());
        emu.launch(&cfg, &game);
        assert_eq!(emu.embedded_fallback, None, "pinned: no silent handler switch");
        let _ = emu.launch_rx.take().unwrap().recv();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// NES defaults to the embedded AruanNEX core when no handler is
    /// pinned. Unpinned, a launch arms the RetroArch fallback (boards the
    /// core doesn't have, FDS images); pinned, the core's error shows.
    #[test]
    fn nes_defaults_to_embedded_nex_with_retroarch_fallback() {
        assert!(is_builtin_handler(ARUANNEX_HANDLER));
        assert_eq!(fallback_handler(NES_SECTION), Some(ARUANNEX_HANDLER));
        assert_eq!(embedded_handler(NES_SECTION).map(|e| e.0), Some(ARUANNEX_HANDLER));
        // The NES card hosts the embedded row above the RetroArch row.
        assert_eq!(card_body_h(NES_SECTION), 228.0 + 104.0);

        let dir = std::env::temp_dir().join(format!("aes_nes_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let game = dir.join("notnes.nes");
        std::fs::write(&game, b"not an image").unwrap();
        let mut cfg = settings::Emulation::default();
        let mut emu = EmuView::new();
        emu.loaded_key = Some(NES_SECTION.to_string());
        assert_eq!(emu.active_handler(&cfg).as_deref(), Some(ARUANNEX_HANDLER));
        assert_eq!(emu.setup_exe(&cfg), None);

        emu.launch(&cfg, &game);
        assert_eq!(emu.embedded_fallback.as_deref(), Some(game.as_path()));
        let res = emu.launch_rx.take().expect("worker started").recv().unwrap();
        assert!(res.is_err(), "a non-NES file must be refused (→ RetroArch)");

        cfg.default_handlers.insert(NES_SECTION.into(), ARUANNEX_HANDLER.into());
        emu.launch(&cfg, &game);
        assert_eq!(emu.embedded_fallback, None, "pinned: no silent handler switch");
        let _ = emu.launch_rx.take().unwrap().recv();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// SNES defaults to AruanNEX too (the section picks the SNES core);
    /// unpinned, a cart it can't run (coprocessor games) falls back to
    /// RetroArch.
    #[test]
    fn snes_defaults_to_embedded_nex_with_retroarch_fallback() {
        assert_eq!(fallback_handler(SNES_SECTION), Some(ARUANNEX_HANDLER));
        assert_eq!(embedded_handler(SNES_SECTION).map(|e| e.0), Some(ARUANNEX_HANDLER));
        assert_eq!(card_body_h(SNES_SECTION), 228.0 + 104.0);
        let dir = std::env::temp_dir().join(format!("aes_snes_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let game = dir.join("notsnes.sfc");
        std::fs::write(&game, b"not an image").unwrap();
        let cfg = settings::Emulation::default();
        let mut emu = EmuView::new();
        emu.loaded_key = Some(SNES_SECTION.to_string());
        assert_eq!(emu.active_handler(&cfg).as_deref(), Some(ARUANNEX_HANDLER));
        emu.launch(&cfg, &game);
        assert_eq!(emu.embedded_fallback.as_deref(), Some(game.as_path()));
        let res = emu.launch_rx.take().expect("worker started").recv().unwrap();
        assert!(res.is_err(), "a non-SNES file must be refused (→ RetroArch)");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Turning the stats overlay on in one section keeps it on in the
    /// next: it used to be stored per section, so every section switch
    /// loaded that section's "off".
    #[test]
    fn stats_overlay_stays_on_across_sections() {
        let mut cfg = settings::Emulation::default();
        let mut a = settings::RenderOpts::default();
        a.stats_overlay = true;
        a.frametime_graph = true;
        a.brightness = 1.5;
        cfg.render.insert("PSX".into(), a.clone());
        cfg.stats = Some(a.stats());
        // Another section with its own (older) values.
        let mut b = settings::RenderOpts::default();
        b.brightness = 0.8;
        cfg.render.insert("GBA".into(), b);
        let r = section_render(&cfg, "GBA");
        assert!(r.stats_overlay && r.frametime_graph, "overlay kept");
        assert_eq!(r.brightness, 0.8, "the section's own picture options stay");
        // A section never opened before gets it too.
        assert!(section_render(&cfg, "N64").stats_overlay);
    }

    /// Without a capture shader pipeline (no wgpu backend) the Shader
    /// submenu is left out and nothing changes.
    #[test]
    fn shader_menu_needs_the_shader_pipeline() {
        let ctx = egui::Context::default();
        let mut shader = "CRT_TV".to_string();
        let mut changed = true;
        let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
            changed = shader_menu(ui, None, &mut shader);
        });
        out.textures_delta.clear();
        assert!(!changed);
        assert_eq!(shader, "CRT_TV");
    }

    /// The arcade CPS section shows as "CPS1-3" with the CPS cabinet art,
    /// while its key stays FBN (folders, settings); every section's art
    /// stem is embedded.
    #[test]
    fn cps_section_title_and_every_section_has_art() {
        let fbn = CONSOLES.iter().find(|c| c.0 == "FBN").expect("FBN section");
        assert_eq!((fbn.1, fbn.2), ("CPS1-3", "CPS"));
        for (key, _, stem) in CONSOLES {
            if !stem.is_empty() {
                assert!(ART.iter().any(|(n, _)| n == stem), "{key}: no embedded art {stem}.png");
            }
        }
    }

    /// Tests extract the console art into a temp folder, never into the
    /// user's data root (every test building an EmuView extracts it).
    #[test]
    fn test_art_stays_out_of_the_user_data() {
        let dir = extract_art().expect("art dir");
        assert!(dir.starts_with(std::env::temp_dir()), "{}", dir.display());
        if let Some(root) = settings::data_root() {
            assert!(!dir.starts_with(root));
        }
        assert!(dir.join("32X.png").is_file() && dir.join("CPS.png").is_file());
    }

    /// The cover-layout icon shows (and clicks) only over the cover list,
    /// never over the game screen.
    #[test]
    fn cover_controls_hide_over_the_game_screen() {
        assert_eq!(cover_controls(0.0), (1.0, true), "cover list");
        assert_eq!(cover_controls(1.0), (0.0, false), "game screen");
        let (a, on) = cover_controls(0.75);
        assert!(a < 0.5 && !on, "fading in: dim and not clickable");
    }

    /// Stick up is circle pad up: the y axis was negated, so pushing the
    /// stick up walked Link down in A Link Between Worlds.
    #[test]
    fn stick_up_is_circle_pad_up() {
        assert_eq!(n3ds_circle([0.0, 1.0]), (0, 156));
        assert_eq!(n3ds_circle([0.0, -1.0]), (0, -156));
        assert_eq!(n3ds_circle([1.0, 0.0]), (156, 0));
        assert_eq!(n3ds_circle([-2.0, 0.0]), (-156, 0), "clamped");
    }

    /// The stats panel grows to its longest line: a fixed width let the
    /// source line spill past the panel's right edge.
    #[test]
    fn stats_panel_fits_its_longest_line() {
        let ctx = egui::Context::default();
        let mut out = ctx.run_ui(egui::RawInput::default(), |_| {});
        out.textures_delta.clear();
        let painter = egui::Painter::new(ctx.clone(), egui::LayerId::background(), Rect::EVERYTHING);
        let fid = FontId::monospace(15.0);
        let long = "WGC — CPU capture (a long interop failure message that goes on and on)".to_string();
        let measured = painter.layout_no_wrap(long.clone(), fid.clone(), Color32::WHITE).rect.width();
        let w = stats_panel_width(&painter, &["FPS: 60.0".into(), long], &fid, 330.0, 1.0);
        assert!(w >= measured + 20.0, "panel {w} narrower than line {measured} + padding");
        let short = stats_panel_width(&painter, &["FPS: 60.0".into()], &fid, 330.0, 1.0);
        assert_eq!(short, 350.0, "short lines keep the graph width");
    }

    /// The stats overlay names a built-in core instead of claiming a WGC
    /// capture (internal cores were all labelled "WGC — CPU capture");
    /// external emulators keep the capture wording.
    #[test]
    fn stats_overlay_labels_follow_the_frame_source() {
        let s = Session::Gba(gba::Session::dummy(PathBuf::from("g.gba")));
        assert_eq!(s.builtin_core(), Some(("AruanNEX", false)));
        let (fps, ft, src) = StatsSource::Builtin { core: "AruanNEX", gpu: false }.labels();
        assert_eq!((fps, ft, src.as_str()), ("FPS", "Frame time", "AruanNEX (CPU Renderer)"));
        let (_, _, src) = StatsSource::Builtin { core: "AruanPSX", gpu: true }.labels();
        assert_eq!(src, "AruanPSX (GPU Renderer)");
        let (fps, _, src) = StatsSource::Capture { gpu_live: false, gpu_err: Some("no adapter") }.labels();
        assert_eq!((fps, src.as_str()), ("Capture FPS", "WGC — CPU capture (no adapter)"));
        let (_, _, src) = StatsSource::Capture { gpu_live: true, gpu_err: None }.labels();
        assert_eq!(src, "WGC — DX12 interop");
    }

    /// The viewport maps the mouse into the drawn picture (its rect and
    /// uv) before the layout picks the bottom screen: Default puts it in
    /// the lower half, and a point outside the picture never touches.
    #[test]
    fn mouse_maps_to_the_3ds_touch_screen() {
        use retro_layout::Layout;
        let dest = Rect::from_min_size(Pos2::new(100.0, 0.0), Vec2::new(400.0, 480.0));
        let full = Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0));
        let m = (dest, full);
        // Bottom screen's centre in Default: picture (200, 360).
        assert_eq!(n3ds_touch_at((Layout::Default, false), m, Pos2::new(300.0, 360.0)), Some((160, 120)));
        assert_eq!(n3ds_touch_at((Layout::Default, false), m, Pos2::new(300.0, 100.0)), None);
        assert_eq!(n3ds_touch_at((Layout::Default, false), m, Pos2::new(50.0, 360.0)), None);
        // Picture drawn at twice the size: same pixel.
        let big = (Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 960.0)), full);
        assert_eq!(n3ds_touch_at((Layout::Default, false), big, Pos2::new(400.0, 720.0)), Some((160, 120)));
    }

    /// The 3DS Large layout (2.1:1) in a wide view snapped to fill and
    /// cropped the small screen off the right edge; composed screens fit.
    #[test]
    fn composed_3ds_screens_never_snap_to_fill() {
        let (pic, view) = (1520.0 / 720.0, 2.2);
        assert_eq!(fill_target(0, pic, view, false), 1.0, "other cores still snap");
        assert_eq!(fill_target(0, pic, view, true), 0.0);
        assert_eq!(fill_target(1, pic, view, true), 1.0, "an explicit fill still fills");
    }

    /// Sega 32X: its own section beside Genesis with its art, the built-in
    /// AruanGEN row above the RetroArch card with the core selector,
    /// AruanGEN as the default handler, its own core catalog.
    #[test]
    fn sega32x_section_runs_through_retroarch() {
        let i = CONSOLES.iter().position(|c| c.0 == SEGA32X_SECTION).expect("32X section");
        assert_eq!((CONSOLES[i].1, CONSOLES[i].2), ("Sega 32X", "32X"));
        assert_eq!(CONSOLES[i - 1].0, GENESIS_SECTION, "placed next to Genesis");
        assert!(ART.iter().any(|(n, _)| *n == "32X"));
        assert_eq!(fallback_handler(SEGA32X_SECTION), Some(ARUANGEN_HANDLER));
        assert_eq!(embedded_handler(SEGA32X_SECTION), Some((ARUANGEN_HANDLER, "AruanGEN")));
        let spec = handler_spec(SEGA32X_SECTION).expect("handler card");
        assert_eq!(spec.handler, RETROARCH_HANDLER);
        assert_eq!(card_body_h(SEGA32X_SECTION), 228.0 + 104.0, "built-in row + RetroArch row + core selector");
        let section = libretro::Section::from_key(SEGA32X_SECTION).expect("core section");
        let mut cfg = settings::Emulation::default();
        *selected_core(&mut cfg, section) = "picodrive_libretro".into();
        assert_eq!(cfg.selected_32x_core, "picodrive_libretro");
        assert_eq!(selected_core_id(&cfg, section), "picodrive_libretro");
        assert_eq!(cfg.selected_genesis_core, "", "Genesis keeps its own choice");
        // Plain .bin stays Genesis's; .32x and archives are 32X's.
        let pats = section_patterns(SEGA32X_SECTION);
        assert!(pats.contains(&"32x") && !pats.contains(&"bin"));
    }

    /// The 32X folder scan takes .32x files, archives, and a .bin only
    /// when its header is a 32X one ("SEGA 32X" system field, or the
    /// "MARS" security code for a cart whose field says Mega Drive);
    /// Mega Drive files stay out.
    #[test]
    fn sega32x_scan_picks_32x_files_and_32x_headers() {
        let base = std::env::temp_dir().join(format!("aes_scan_32x_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("sub")).unwrap();
        let image = |system: &[u8; 16], mars: bool| {
            let mut x = vec![0u8; 0x400];
            x[0x100..0x110].copy_from_slice(system);
            if mars {
                x[0x3C0..0x3D0].copy_from_slice(b"MARS CHECK MODE ");
            }
            x
        };
        std::fs::write(base.join("Chaotix (USA).32x"), image(b"SEGA 32X        ", true)).unwrap();
        std::fs::write(base.join("sub").join("Doom.bin"), image(b"SEGA 32X      JU", true)).unwrap();
        std::fs::write(base.join("FIFA 96.bin"), image(b"SEGA MEGA DRIVE ", true)).unwrap();
        std::fs::write(base.join("Sonic.bin"), image(b"SEGA MEGA DRIVE ", false)).unwrap();
        std::fs::write(base.join("Sonic.md"), image(b"SEGA MEGA DRIVE ", false)).unwrap();
        std::fs::write(base.join("Pack.zip"), b"x").unwrap();
        let found = scan_rom_folder(&base, SEGA32X_SECTION);
        let _ = std::fs::remove_dir_all(&base);
        let names: Vec<String> = found
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        for want in ["Chaotix (USA).32x", "Doom.bin", "FIFA 96.bin", "Pack.zip"] {
            assert!(names.iter().any(|n| n == want), "{want} missing from {names:?}");
        }
        for skip in ["Sonic.bin", "Sonic.md"] {
            assert!(!names.iter().any(|n| n == skip), "{skip} wrongly taken: {names:?}");
        }
    }

    /// A section the saved strip order doesn't know (added by a newer
    /// build) lands after its catalog predecessor, not at the end; saved
    /// positions are kept; no saved order = catalog order.
    #[test]
    fn new_sections_join_the_saved_order_beside_their_relatives() {
        let saved: Vec<String> = ["PSX", "GENESIS", "NES", "3DS"].iter().map(|s| s.to_string()).collect();
        let mut keys: Vec<&str> = vec!["3DS", "NES", "32X", "PSX", "GENESIS"];
        keys.sort_by_key(|k| section_sort_key(k, &saved));
        assert_eq!(keys, ["PSX", "GENESIS", "32X", "NES", "3DS"]);
        let mut all: Vec<&str> = CONSOLES.iter().rev().map(|c| c.0).collect();
        all.sort_by_key(|k| section_sort_key(k, &[]));
        assert_eq!(all, CONSOLES.iter().map(|c| c.0).collect::<Vec<_>>());
    }

    /// A built-in core is the default for its section until the user
    /// picks an external emulator — 3DS included now that AruanNEX runs
    /// its games; a pinned external handler still wins.
    #[test]
    fn built_in_cores_are_the_default_until_an_external_is_picked() {
        for key in [PSX_SECTION, FBN_SECTION, NES_SECTION, SNES_SECTION, N64_SECTION, GBA_SECTION, THREE_DS_SECTION, GENESIS_SECTION, SEGA32X_SECTION] {
            let (h, _) = embedded_handler(key).expect("has a built-in core");
            assert_eq!(fallback_handler(key), Some(h), "{key}");
        }
        let mut cfg = settings::Emulation::default();
        let mut emu = EmuView::new();
        emu.loaded_key = Some(THREE_DS_SECTION.to_string());
        assert_eq!(emu.active_handler(&cfg).as_deref(), Some(ARUANNEX_HANDLER));
        cfg.default_handlers.insert(THREE_DS_SECTION.to_string(), RETROARCH_HANDLER.to_string());
        assert_eq!(emu.active_handler(&cfg).as_deref(), Some(RETROARCH_HANDLER));
        assert_eq!(fallback_handler(GENESIS_SECTION), Some(ARUANGEN_HANDLER));
        emu.loaded_key = Some(GENESIS_SECTION.to_string());
        assert_eq!(emu.active_handler(&cfg).as_deref(), Some(ARUANGEN_HANDLER));
        cfg.default_handlers.insert(GENESIS_SECTION.to_string(), RETROARCH_HANDLER.to_string());
        assert_eq!(emu.active_handler(&cfg).as_deref(), Some(RETROARCH_HANDLER));
        emu.loaded_key = Some(SEGA32X_SECTION.to_string());
        assert_eq!(emu.active_handler(&cfg).as_deref(), Some(ARUANGEN_HANDLER), "32X: AruanGEN");
        cfg.default_handlers.insert(SEGA32X_SECTION.to_string(), RETROARCH_HANDLER.to_string());
        assert_eq!(emu.active_handler(&cfg).as_deref(), Some(RETROARCH_HANDLER));
        assert_eq!(fallback_handler(PSP_SECTION), Some(RETROARCH_HANDLER), "no built-in core");
    }

    /// "Section cache cleared — refetching…" leaves once the refetch is
    /// done; other notices (errors) are not touched.
    #[test]
    fn refetch_notice_clears_when_the_refetch_finishes() {
        let mut n = Some(REFETCH_NOTICE.to_string());
        clear_finished_refetch(&mut n, false);
        assert_eq!(n.as_deref(), Some(REFETCH_NOTICE), "still fetching");
        clear_finished_refetch(&mut n, true);
        assert_eq!(n, None);
        let mut e = Some("Folder scan failed.".to_string());
        clear_finished_refetch(&mut e, true);
        assert!(e.is_some());
    }

    /// Two buttons with the same label on one card (the built-in row's and
    /// the RetroArch row's "Set default") must stay separate widgets: with a
    /// label-only id the first never got clicks and the second fired both,
    /// so AruanNEX could not be made the 3DS default.
    #[test]
    fn same_label_buttons_click_independently() {
        let ctx = egui::Context::default();
        let a = Pos2::new(20.0, 20.0);
        let b = Pos2::new(20.0, 120.0);
        let run = |events: Vec<egui::Event>| {
            let mut raw = egui::RawInput::default();
            raw.screen_rect = Some(Rect::from_min_size(Pos2::ZERO, Vec2::splat(400.0)));
            raw.events = events;
            let mut hit = (false, false);
            let mut out = ctx.run_ui(raw, |ui| {
                let c = Color32::GRAY;
                hit.0 = crate::flat_button(ui, a, "Set default", 1.0, true, c, c, 1.0).0;
                hit.1 = crate::flat_button(ui, b, "Set default", 1.0, true, c, c, 1.0).0;
            });
            out.textures_delta.clear();
            hit
        };
        let p = a + Vec2::new(10.0, 10.0);
        let btn = |pressed| egui::Event::PointerButton {
            pos: p,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Default::default(),
        };
        run(vec![]);
        run(vec![egui::Event::PointerMoved(p)]);
        run(vec![btn(true)]);
        assert_eq!(run(vec![btn(false)]), (true, false));
    }

    /// GBA defaults to AruanNEX too (the section picks the GBA core, which
    /// needs no BIOS dump); unpinned, a file it refuses falls back to
    /// RetroArch.
    #[test]
    fn gba_defaults_to_embedded_nex_with_retroarch_fallback() {
        assert_eq!(fallback_handler(GBA_SECTION), Some(ARUANNEX_HANDLER));
        assert_eq!(embedded_handler(GBA_SECTION).map(|e| e.0), Some(ARUANNEX_HANDLER));
        assert_eq!(card_body_h(GBA_SECTION), 228.0 + 104.0);
        let dir = std::env::temp_dir().join(format!("aes_gba_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let game = dir.join("notgba.gba");
        std::fs::write(&game, b"not an image").unwrap();
        let cfg = settings::Emulation::default();
        let mut emu = EmuView::new();
        emu.loaded_key = Some(GBA_SECTION.to_string());
        assert_eq!(emu.active_handler(&cfg).as_deref(), Some(ARUANNEX_HANDLER));
        emu.launch(&cfg, &game);
        assert_eq!(emu.embedded_fallback.as_deref(), Some(game.as_path()));
        let res = emu.launch_rx.take().expect("worker started").recv().unwrap();
        assert!(res.is_err(), "a non-GBA file must be refused (→ RetroArch)");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// GENESIS defaults to the embedded AruanGEN core; unpinned, a file it
    /// refuses falls back to RetroArch, pinned the error shows. The card
    /// carries the built-in row above the RetroArch one.
    #[test]
    fn genesis_defaults_to_embedded_gen_with_retroarch_fallback() {
        assert!(is_builtin_handler(ARUANGEN_HANDLER));
        assert_eq!(embedded_handler(GENESIS_SECTION), Some((ARUANGEN_HANDLER, "AruanGEN")));
        assert_eq!(card_body_h(GENESIS_SECTION), 228.0 + 104.0);
        let dir = std::env::temp_dir().join(format!("aes_md_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let game = dir.join("notmd.md");
        std::fs::write(&game, b"not an image").unwrap();
        let mut cfg = settings::Emulation::default();
        let mut emu = EmuView::new();
        emu.loaded_key = Some(GENESIS_SECTION.to_string());
        emu.launch(&cfg, &game);
        assert_eq!(emu.embedded_fallback.as_deref(), Some(game.as_path()));
        assert_eq!(emu.notice.as_deref(), Some("Preparing AruanGEN…"));
        let res = emu.launch_rx.take().expect("worker started").recv().unwrap();
        assert!(res.is_err(), "a non-Genesis file must be refused (→ RetroArch)");
        // Pinned to the built-in core: no fallback, the error is shown.
        cfg.default_handlers.insert(GENESIS_SECTION.to_string(), ARUANGEN_HANDLER.to_string());
        emu.launch(&cfg, &game);
        assert_eq!(emu.embedded_fallback, None);
        let _ = emu.launch_rx.take().expect("worker started").recv().unwrap();
        // The stats overlay names the core.
        let s = Session::Md(genesis::Session::dummy(game.clone()));
        assert_eq!(s.builtin_core(), Some(("AruanGEN", false)));
        assert!(s.embedded() && s.states().is_some() && s.md().is_some());
        let (_, _, src) = StatsSource::Builtin { core: "AruanGEN", gpu: false }.labels();
        assert_eq!(src, "AruanGEN (CPU Renderer)");
        drop(s);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The 32X section launches AruanGEN's 32X: a 32X image starts (with
    /// the built-in boot by default, the real-BIOS choice falling back
    /// with a note when its files are missing); a file the 32X core
    /// refuses — a plain Mega Drive image included — goes to RetroArch
    /// unpinned and shows the error pinned.
    #[test]
    fn sega32x_defaults_to_embedded_gen_with_retroarch_fallback() {
        let dir = std::env::temp_dir().join(format!("aes_32x_launch_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let md = dir.join("sonic.bin");
        let mut img = vec![0u8; 0x4000];
        img[0x100..0x110].copy_from_slice(b"SEGA MEGA DRIVE ");
        std::fs::write(&md, &img).unwrap();
        let mut cfg = settings::Emulation::default();
        assert!(!cfg.sega32x_real_bios, "no BIOS by default");
        let mut emu = EmuView::new();
        emu.loaded_key = Some(SEGA32X_SECTION.to_string());
        emu.launch(&cfg, &md);
        assert_eq!(emu.embedded_fallback.as_deref(), Some(md.as_path()));
        assert_eq!(emu.notice.as_deref(), Some("Preparing AruanGEN…"));
        let res = emu.launch_rx.take().expect("worker started").recv().unwrap();
        assert!(res.is_err(), "a Mega Drive image is not the 32X core's (→ RetroArch)");
        // A 32X image runs on the 32X, even with the real BIOS asked for
        // but absent (the test BIOS folder is an empty temp one).
        let x = dir.join("game.32x");
        img[0x100..0x110].copy_from_slice(b"SEGA 32X        ");
        std::fs::write(&x, &img).unwrap();
        cfg.sega32x_real_bios = true;
        emu.launch(&cfg, &x);
        let s = emu.launch_rx.take().expect("worker started").recv().unwrap().expect("32X session");
        let ms = s.md().expect("AruanGEN session");
        assert!(ms.take_state_msg().is_some_and(|m| m.contains("built-in")));
        assert_eq!(s.builtin_core(), Some(("AruanGEN", false)));
        drop(s);
        // Pinned to the built-in core: no fallback, the error is shown.
        cfg.default_handlers.insert(SEGA32X_SECTION.to_string(), ARUANGEN_HANDLER.to_string());
        emu.launch(&cfg, &md);
        assert_eq!(emu.embedded_fallback, None);
        let _ = emu.launch_rx.take().expect("worker started").recv().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// N64 defaults to AruanNEX too (the section picks the N64 core);
    /// unpinned, a ROM it refuses falls back to RetroArch. The session
    /// comes back at once — the viewport opens while the worker reads
    /// the ROM — and the refusal arrives from the worker afterwards.
    #[test]
    fn n64_defaults_to_embedded_nex_with_retroarch_fallback() {
        assert_eq!(fallback_handler(N64_SECTION), Some(ARUANNEX_HANDLER));
        assert_eq!(embedded_handler(N64_SECTION).map(|e| e.0), Some(ARUANNEX_HANDLER));
        assert_eq!(card_body_h(N64_SECTION), 228.0 + 104.0);
        let dir = std::env::temp_dir().join(format!("aes_n64_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let game = dir.join("notn64.z64");
        std::fs::write(&game, b"not an image").unwrap();
        let cfg = settings::Emulation::default();
        let mut emu = EmuView::new();
        emu.loaded_key = Some(N64_SECTION.to_string());
        assert_eq!(emu.active_handler(&cfg).as_deref(), Some(ARUANNEX_HANDLER));
        emu.launch(&cfg, &game);
        assert_eq!(emu.embedded_fallback.as_deref(), Some(game.as_path()));
        assert_eq!(emu.notice, None, "no launch text over the carousel");
        let mut s = emu
            .launch_rx
            .take()
            .expect("worker started")
            .recv_timeout(std::time::Duration::from_secs(1))
            .unwrap()
            .expect("the session starts before the ROM is read");
        assert!(!s.game_loaded(), "the fallback stays armed while the worker loads");
        let t = std::time::Instant::now();
        while !s.finished() {
            assert!(t.elapsed() < std::time::Duration::from_secs(10));
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let e = s.load_error().expect("a non-N64 file must be refused (→ RetroArch)");
        // Resolve "no RetroArch installed" so the fallback can't spawn a
        // real one on a machine that has it.
        emu.setup_exe_key = format!("{RETROARCH_HANDLER}|");
        emu.setup_exe = None;
        emu.load_failed(&cfg, e);
        assert_eq!(emu.embedded_fallback, None, "the fallback fired");
        assert!(
            emu.notice.as_deref().is_some_and(|n| n.contains("RetroArch")),
            "the launch went on to RetroArch: {:?}",
            emu.notice
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The embedded N64 session is in-process like the other embedded
    /// cores: no input tunnel, savestate slots exposed.
    #[test]
    fn embedded_n64_session_is_in_process_with_states() {
        let mut emu = EmuView::new();
        emu.session = Some(Session::N64(n64::Session::dummy(PathBuf::from("sm64.z64"))));
        let s = emu.session.as_ref().unwrap();
        assert!(s.embedded());
        assert!(s.external().is_none());
        assert!(s.states().is_some());
        emu.toggle_input_tunnel();
        assert!(!emu.input_tun);
    }

    /// The embedded NES session behaves like the other embedded cores for
    /// the view: in-process, no input tunnel, savestate slots exposed.
    #[test]
    fn embedded_nes_session_is_in_process_with_states() {
        let mut emu = EmuView::new();
        emu.session = Some(Session::Nes(nes::Session::dummy(PathBuf::from("smb.nes"))));
        let s = emu.session.as_ref().unwrap();
        assert!(s.embedded());
        assert!(s.external().is_none());
        let st = s.states().expect("savestate slots");
        st.set_quick_slot(3);
        assert_eq!(st.quick_slot(), 3);
        emu.toggle_input_tunnel();
        assert!(!emu.input_tun);
    }

    /// The FBN card hosts BOTH the embedded row and the RetroArch row
    /// with its core selector — its body must grow by the embedded
    /// row or the bottom-pinned status text lands on the buttons.
    #[test]
    fn embedded_row_grows_retroarch_card() {
        // RetroArch card + the AruanNEX row.
        assert_eq!(card_body_h(THREE_DS_SECTION), 228.0 + 104.0);
        assert_eq!(card_body_h(FBN_SECTION), 228.0 + 104.0);
        assert_eq!(card_body_h(PSX_SECTION), 300.0);
        assert_eq!(card_body_h("NOPE"), 74.0);
    }

    /// A QSound set's first launch shows a progress card over the game
    /// viewport (the session exists at once; its worker recovers the
    /// sound key) — the card must fit any viewport, the bar must stay
    /// on the card, and the session must report its progress.
    #[test]
    fn preparing_card_fits_the_viewport() {
        for (w, h, s) in [(1920.0, 1080.0, 1.0), (320.0, 240.0, 1.0), (600.0, 400.0, 2.0)] {
            let rect = Rect::from_min_size(Pos2::new(10.0, 20.0), Vec2::new(w, h));
            let (card, track) = preparing_card_rects(rect, s);
            assert!(rect.contains_rect(card) || card.width() <= 120.0 * s, "{card:?} outside {rect:?}");
            assert!(card.contains_rect(track), "bar {track:?} off the card {card:?}");
            assert!((card.center() - rect.center()).length() < 0.5);
        }
        let session = cps::Session::dummy(PathBuf::from("wof.zip"));
        assert_eq!(session.preparing(), None);
        session.set_preparing(Some(0.4));
        assert_eq!(Session::Cps(session).cps().and_then(|c| c.preparing()), Some(0.4));
    }

    /// Embedded cores never auto-crop (their frames have no bars;
    /// dark scenes made the width pump) — a per-game locked crop still
    /// applies; captured emulators keep detection.
    #[test]
    fn embedded_sessions_skip_pillar_detection() {
        assert!(!pillar_detection_active(true, true, false));
        assert!(pillar_detection_active(true, true, true));
        assert!(pillar_detection_active(true, false, false));
        assert!(!pillar_detection_active(false, false, false));
    }

    /// The embedded CPS session behaves like the PSX one for the view:
    /// in-process, no input tunnel, savestate slots exposed.
    #[test]
    fn embedded_cps_session_is_in_process_with_states() {
        let mut emu = EmuView::new();
        emu.session = Some(Session::Cps(cps::Session::dummy(PathBuf::from("ffight.zip"))));
        let s = emu.session.as_ref().unwrap();
        assert!(s.embedded());
        assert!(s.external().is_none());
        let st = s.states().expect("savestate slots");
        st.set_quick_slot(42);
        assert_eq!(st.quick_slot(), psx::STATE_SLOTS);
        emu.toggle_input_tunnel();
        assert!(!emu.input_tun);
    }

    /// Section tiles carry a fan-able stack (the strip spreads it on
    /// hover like an album): top = first game's art or console art,
    /// up to 3 more distinct games beneath; discs of one game count
    /// once; bottom-first order.
    #[test]
    fn section_cover_stack_fans_distinct_games() {
        use library::CoverSrc;
        let tracks: Vec<PathBuf> = [
            "Galerians (USA) (Disc 1).cue",
            "Galerians (USA) (Disc 2).cue",
            "Galerians (USA) (Disc 3).cue",
            "Silent Hill.cue",
            "Tekken 3.cue",
            "Soul Blade.cue",
            "Tenchu.cue",
        ]
        .iter()
        .map(PathBuf::from)
        .collect();
        let cover = |p: &Path| Some(CoverSrc::File(p.with_extension("png")));
        let f = |n: &str| CoverSrc::File(PathBuf::from(n));
        let art = vec![f("art.png")];
        // First-item cover on: Galerians on top, next 3 distinct games
        // beneath (discs 2/3 skipped), bottom-first.
        assert_eq!(
            section_cover_stack(&tracks, true, art.clone(), &cover),
            vec![
                f("Soul Blade.png"),
                f("Tekken 3.png"),
                f("Silent Hill.png"),
                f("Galerians (USA) (Disc 1).png"),
            ]
        );
        // Off: console art on top, the first games peek beneath.
        assert_eq!(
            section_cover_stack(&tracks, false, art.clone(), &cover),
            vec![
                f("Tekken 3.png"),
                f("Silent Hill.png"),
                f("Galerians (USA) (Disc 1).png"),
                f("art.png"),
            ]
        );
        // Empty section: just the console art.
        assert_eq!(section_cover_stack(&[], true, art.clone(), &cover), art);
    }

    /// Opening a new game must show nothing of the previous one: the
    /// old frame texture, CPU frame buffer, queued hw frame and the
    /// embedded-PSX renderer (target + VRAM texture) are all dropped.
    #[test]
    fn new_session_drops_previous_game_frames() {
        let ctx = egui::Context::default();
        let mut emu = EmuView::new();
        emu.frame_tex = Some(ctx.load_texture(
            "old-game",
            egui::ColorImage::new([2, 2], vec![egui::Color32::RED; 4]),
            egui::TextureOptions::LINEAR,
        ));
        emu.frame_buf = vec![0xFF; 16];
        emu.frame_seq = 42;
        emu.psx_frame = Some(Arc::new(psx_gpu::HwFrame {
            ops: Vec::new(),
            vram: Arc::new(vec![0; 1024 * 512]),
            crop: (0, 0, 320, 240),
            seq: 7,
            display_on: true,
        }));
        emu.reset_session_frames();
        assert!(emu.frame_tex.is_none());
        assert!(emu.frame_buf.is_empty());
        assert!(emu.psx_frame.is_none());
        assert!(emu.psx_hw.is_none());
        assert_eq!(emu.frame_seq, 0);
    }

    #[test]
    fn stop_session_noops_without_session() {
        let mut emu = EmuView::new();
        emu.pending_launch = Some("rom.iso".into());
        emu.stop_session();
        assert!(emu.session.is_none());
        assert_eq!(
            emu.pending_launch.as_deref(),
            Some(std::path::Path::new("rom.iso"))
        );
    }

    /// The power button / "Close Emulator" menu item park a close
    /// request for the caller's confirm prompt — consumed exactly
    /// once so an answered request can't reopen the dialog.
    #[test]
    fn close_request_consumed_once() {
        let mut emu = EmuView::new();
        assert!(!emu.take_close_request());
        emu.request_close();
        assert!(emu.take_close_request());
        assert!(!emu.take_close_request());
    }

    /// The shared pillar bundle (now used by both capture draws): a
    /// locked crop enforces immediately — no debounce — and the
    /// tween glides `cur` to `tgt`; disabling the option resets the
    /// bars back to full-frame instead of snapping.
    #[test]
    fn capfx_locked_crop_enforces_and_tween_resets() {
        let ctx = egui::Context::default();
        let mut fx = CapFx::default();
        fx.pillar_lock = Some((10, 20, 100));
        let buf = vec![0u8; 200 * 50 * 4];
        fx_pillar_detect(&mut fx, &buf, 200, 50);
        let want = pillarbox::scale_locked(10, 20, 100, 200);
        assert_eq!(fx.pillar_tgt, want);
        // The tween runs `cur` toward the target and lands exactly.
        for _ in 0..10 {
            fx_pillar_tween(&mut fx, true, 0.1, &ctx);
        }
        assert_eq!(fx.pillar_prog, 1.0);
        assert_eq!(fx.pillar_cur, (want.0 as f32, want.1 as f32));
        // Off → the insets reset and `cur` glides back toward
        // full-frame (the off-reset re-arms the tween each call, so
        // it converges asymptotically instead of snapping to zero).
        for _ in 0..10 {
            fx_pillar_tween(&mut fx, false, 0.1, &ctx);
        }
        assert_eq!(fx.pillar_tgt, (0, 0));
        assert!(fx.pillar_cur.0.abs() < 0.5 && fx.pillar_cur.1.abs() < 0.5);
    }

    /// Unlocked detection debounces: one stable result doesn't
    /// retarget the crop — six consecutive identical reads do.
    #[test]
    fn capfx_detect_debounces_six_frames() {
        let mut fx = CapFx::default();
        // A frame with solid black side bars — detect resolves the
        // same insets every call.
        let (w, h) = (100usize, 50usize);
        let mut buf = vec![0u8; w * h * 4];
        for y in 0..h {
            for x in 20..80 {
                let i = (y * w + x) * 4;
                buf[i] = 200;
                buf[i + 1] = 200;
                buf[i + 2] = 200;
                buf[i + 3] = 255;
            }
        }
        for _ in 0..5 {
            fx_pillar_detect(&mut fx, &buf, w, h);
            assert_eq!(fx.pillar_tgt, (0, 0));
        }
        fx_pillar_detect(&mut fx, &buf, w, h);
        assert_eq!(fx.pillar_tgt, fx.pillar_last);
        assert_ne!(fx.pillar_tgt, (0, 0));
    }

    /// The gamepad hot-plug note holds at full opacity for HOLD
    /// seconds, fades linearly over FADE, then expires (caller drops
    /// the stored note).
    #[test]
    fn pad_note_holds_then_fades() {
        assert_eq!(pad_note_alpha(0.0), Some(1.0));
        assert_eq!(pad_note_alpha(3.99), Some(1.0));
        assert_eq!(pad_note_alpha(4.0), Some(1.0));
        let mid = pad_note_alpha(4.4).unwrap();
        assert!((0.4..0.6).contains(&mid), "mid-fade alpha {mid}");
        assert_eq!(pad_note_alpha(4.8), None);
        assert_eq!(pad_note_alpha(10.0), None);
    }

    /// The stats tick seeds on the first frame, then rolls capture
    /// fps + the frametime ring the overlay/graph read.
    #[test]
    fn capfx_stats_tick_rolls_frametimes() {
        let mut fx = CapFx::default();
        fx_stats_tick(&mut fx, 1);
        assert!(fx.frametimes.is_empty());
        std::thread::sleep(std::time::Duration::from_millis(2));
        fx_stats_tick(&mut fx, 1);
        assert_eq!(fx.frametimes.len(), 1);
        assert!(fx.stats_ft_ms > 0.0);
        assert!(fx.stats_fps > 0.0);
    }

    /// Regression — the overlay must report the producer's arrival
    /// rate, not the UI's repaint rate: a 120fps source delivers two
    /// frames per 60Hz UI tick, so `arrived` scales both the fps
    /// estimate and the frametime ring (each arrived frame gets an
    /// entry, divided dt).
    #[test]
    fn capfx_stats_tick_counts_seq_delta() {
        let mut fx = CapFx::default();
        fx_stats_tick(&mut fx, 1); // seed
        std::thread::sleep(std::time::Duration::from_millis(8));
        fx_stats_tick(&mut fx, 2);
        // 2 arrived frames → 2 ring entries; frametime is the
        // interval divided across them, fps the doubled rate.
        assert_eq!(fx.frametimes.len(), 2);
        let expected_ms = fx.frametimes[0];
        let expected_fps = 2.0 * 1000.0 / (expected_ms * 2.0);
        assert!((fx.stats_ft_ms - expected_ms).abs() < 0.01);
        assert!((fx.stats_fps - expected_fps).abs() < 0.5);
    }

    /// Regression ("FPS 66.9 / frame time 17.26 ms" for a 59.83 Hz 3DS):
    /// frames arriving unevenly on the UI's ticks (two ticks apart, then
    /// three, at 144 Hz) — the rate is frames over time, and frame rate
    /// and frame time agree.
    #[test]
    fn capfx_stats_rate_is_frames_over_time() {
        let mut fx = CapFx::default();
        // dt alternating 13.9 / 20.8 ms, one frame each: 17.35 ms mean,
        // 57.6 fps (the per-tick average of rates said 60.0).
        for i in 0..400 {
            stats_add(&mut fx, 1, if i % 2 == 0 { 13.9 } else { 20.8 });
        }
        assert!((fx.stats_fps * fx.stats_ft_ms - 1000.0).abs() < 0.5);
        // (The newest interval weighs most: 56.8-58.4 depending on which
        // came last; never the 60.0 of averaged rates.)
        assert!((56.5..58.6).contains(&fx.stats_fps), "{}", fx.stats_fps);
        // Through the real tick: the reading follows frames over time.
        let mut fx = CapFx::default();
        fx_stats_tick(&mut fx, 1);
        for _ in 0..6 {
            std::thread::sleep(std::time::Duration::from_millis(10));
            fx_stats_tick(&mut fx, 1);
        }
        assert!((fx.stats_fps * fx.stats_ft_ms - 1000.0).abs() < 1.0);
    }

    /// A stalled tick must not flood the ring — the arrival burst is
    /// capped so the graph still shows real frames, not a wall of
    /// interpolated points.
    #[test]
    fn capfx_stats_tick_caps_arrival_burst() {
        let mut fx = CapFx::default();
        fx_stats_tick(&mut fx, 1); // seed
        std::thread::sleep(std::time::Duration::from_millis(2));
        fx_stats_tick(&mut fx, 500);
        assert_eq!(fx.frametimes.len(), 8);
    }
}
