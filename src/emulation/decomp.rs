//! Re/Decompilation view — a catalog of decomp, recomp, source-port
//! and tool projects, rendered in the AES card-grid language.
//!
//! The catalog itself is rebuilt from the Recompendium dataset
//! (`catalog.rs`): one zipball fetch → normalized `catalog.json`
//! under `<data>/Decomps/` → entries + fresh per-repo stats
//! (`pushedAt`, release tag, stars) with zero extra API calls. The
//! built-in `PROJECTS` manifest below stays as the offline fallback.
//!
//! Installs live in `<data>/Decomps/<slug>`; `.oxide_pushed` (written
//! at download time) vs the catalog's `pushedAt` is the update badge.
//! Source is copied OVER the existing tree — never a wipe — so a
//! baserom or build outputs parked inside survive an update.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::time::Instant;

use eframe::egui::{
    self, Align2, Color32, CornerRadius, CursorIcon, FontId, Pos2, Rect, Sense, Stroke,
    StrokeKind, Vec2,
};

use crate::album_row::AlbumRow;
use crate::carousel::{self, Mode};
use crate::emulation::catalog::{self, Entry, Kind};
use crate::emulation::{cap_shader, xenia};
use crate::library::CoverSrc;
use crate::search_pill::SearchPill;
use crate::settings;

/// The install marker written next to the extracted source — holds
/// the remote `pushed_at` seen at download time.
const MARKER: &str = ".oxide_pushed";
const USER_AGENT: &str = "AES_Oxide-DecompCatalog/1.0";

/// One fallback-manifest entry — `repo` is `owner/repo` on GitHub.
pub struct Project {
    pub slug: &'static str,
    pub name: &'static str,
    pub repo: &'static str,
    pub console: &'static str,
    pub kind: Kind,
    pub blurb: &'static str,
    /// The box-art search phrase — the game's retail cover, not the
    /// repo's (which rarely has one).
    pub cover_q: &'static str,
}

/// Offline fallback — big-name, actively-maintained projects shown
/// while the upstream catalog is missing or unfetchable.
pub const PROJECTS: &[Project] = &[
    Project {
        slug: "sm64",
        name: "Super Mario 64",
        repo: "n64decomp/sm64",
        console: "N64",
        kind: Kind::Decomp,
        blurb: "The original N64 decomp — every PC port descends from it.",
        cover_q: "Super Mario 64 box art",
    },
    Project {
        slug: "oot",
        name: "Ocarina of Time",
        repo: "zeldaret/oot",
        console: "N64",
        kind: Kind::Decomp,
        blurb: "Matching decomp of The Legend of Zelda: Ocarina of Time.",
        cover_q: "Zelda Ocarina of Time box art",
    },
    Project {
        slug: "mm",
        name: "Majora's Mask",
        repo: "zeldaret/mm",
        console: "N64",
        kind: Kind::Decomp,
        blurb: "Matching decomp of Majora's Mask — feeds the N64 recomp.",
        cover_q: "Zelda Majora's Mask box art",
    },
    Project {
        slug: "tp",
        name: "Twilight Princess",
        repo: "zeldaret/tp",
        console: "GCN",
        kind: Kind::Decomp,
        blurb: "Matching decomp of Twilight Princess (GameCube).",
        cover_q: "Zelda Twilight Princess box art",
    },
    Project {
        slug: "banjo",
        name: "Banjo-Kazooie",
        repo: "n64decomp/banjo-kazooie",
        console: "N64",
        kind: Kind::Decomp,
        blurb: "Matching decomp of Banjo-Kazooie.",
        cover_q: "Banjo-Kazooie box art",
    },
    Project {
        slug: "perfect_dark",
        name: "Perfect Dark",
        repo: "n64decomp/perfect_dark",
        console: "N64",
        kind: Kind::Decomp,
        blurb: "Matching decomp of Rare's Perfect Dark.",
        cover_q: "Perfect Dark box art",
    },
    Project {
        slug: "papermario",
        name: "Paper Mario",
        repo: "pmret/papermario",
        console: "N64",
        kind: Kind::Decomp,
        blurb: "Matching decomp of Paper Mario.",
        cover_q: "Paper Mario box art",
    },
    Project {
        slug: "jak",
        name: "Jak and Daxter",
        repo: "open-goal/jak-project",
        console: "PS2",
        kind: Kind::Decomp,
        blurb: "GOAL decomp + native PC ports of the Jak trilogy.",
        cover_q: "Jak and Daxter box art",
    },
    Project {
        slug: "pokered",
        name: "Pokémon Red & Blue",
        repo: "pret/pokered",
        console: "GB",
        kind: Kind::Disasm,
        blurb: "The pret disassembly that started it all.",
        cover_q: "Pokemon Red box art",
    },
    Project {
        slug: "pokecrystal",
        name: "Pokémon Crystal",
        repo: "pret/pokecrystal",
        console: "GBC",
        kind: Kind::Disasm,
        blurb: "pret's disassembly of Pokémon Crystal.",
        cover_q: "Pokemon Crystal box art",
    },
    Project {
        slug: "sonic-cd",
        name: "Sonic CD (2011)",
        repo: "Rubberduckycooly/Sonic-CD-11-Decompilation",
        console: "Multi",
        kind: Kind::Decomp,
        blurb: "RSDK decomp of the Sonic CD remaster.",
        cover_q: "Sonic CD box art",
    },
    Project {
        slug: "sonic-1-2",
        name: "Sonic 1 & 2 (2013)",
        repo: "Rubberduckycooly/Sonic-1-2-2013-Decompilation",
        console: "Multi",
        kind: Kind::Decomp,
        blurb: "RSDK decomp of the Sonic 1 & 2 remasters.",
        cover_q: "Sonic the Hedgehog 2 box art",
    },
    Project {
        slug: "sonic-mania",
        name: "Sonic Mania",
        repo: "Rubberduckycooly/Sonic-Mania-Decompilation",
        console: "Multi",
        kind: Kind::Decomp,
        blurb: "RSDKv5 decomp of Sonic Mania.",
        cover_q: "Sonic Mania box art",
    },
    Project {
        slug: "devilution",
        name: "Diablo (devilution)",
        repo: "diasurgical/devilution",
        console: "PC",
        kind: Kind::Decomp,
        blurb: "The reconstructed Diablo source tree.",
        cover_q: "Diablo 1996 box art",
    },
    Project {
        slug: "devilutionx",
        name: "DevilutionX",
        repo: "diasurgical/devilutionX",
        console: "PC",
        kind: Kind::Port,
        blurb: "The playable port — ships actual binaries.",
        cover_q: "Diablo 1996 box art",
    },
    Project {
        slug: "fallout1-ce",
        name: "Fallout 1 CE",
        repo: "alexbatalov/fallout1-ce",
        console: "PC",
        kind: Kind::Decomp,
        blurb: "Community edition decomp of Fallout.",
        cover_q: "Fallout 1997 box art",
    },
    Project {
        slug: "fallout2-ce",
        name: "Fallout 2 CE",
        repo: "alexbatalov/fallout2-ce",
        console: "PC",
        kind: Kind::Decomp,
        blurb: "Community edition decomp of Fallout 2.",
        cover_q: "Fallout 2 box art",
    },
    Project {
        slug: "dethrace",
        name: "Carmageddon",
        repo: "dethrace-labs/dethrace",
        console: "PC",
        kind: Kind::Decomp,
        blurb: "Reverse-engineered Carmageddon — dethrace.",
        cover_q: "Carmageddon box art",
    },
    Project {
        slug: "z64recomp",
        name: "Majora's Mask Recompiled",
        repo: "Zelda64Recomp/Zelda64Recomp",
        console: "PC",
        kind: Kind::Recomp,
        blurb: "N64-to-native static recompilation of Majora's Mask.",
        cover_q: "Zelda Majora's Mask box art",
    },
];

/// The fallback manifest as catalog entries.
fn fallback_entries() -> Vec<Entry> {
    PROJECTS
        .iter()
        .map(|p| Entry {
            slug: p.slug.to_string(),
            name: p.name.to_string(),
            kind: p.kind,
            console: p.console.to_lowercase(),
            status: String::new(),
            repo: p.repo.to_string(),
            homepage: String::new(),
            developer: String::new(),
            toolchain: String::new(),
            fork_label: String::new(),
            fork_url: String::new(),
            description: p.blurb.to_string(),
            requirements: String::new(),
            tags: Vec::new(),
            featured: false,
            cover_q: p.cover_q.to_string(),
            stars: None,
            pushed_at: String::new(),
            version: String::new(),
            license: String::new(),
            language: String::new(),
            year: None,
            progress: None,
            abandoned: false,
            takedown: false,
            author: String::new(),
            game: String::new(),
            links: Vec::new(),
            cover_url: String::new(),
            ai: false,
            search_blob: String::new(),
        })
        .collect()
}

/// Lowercased haystack for `Entry::matches` — built once when the
/// catalog lands in the view (fetch, cache load, or fallback).
fn prepare_entries(entries: &mut [Entry]) {
    for e in entries.iter_mut() {
        if e.cover_q.is_empty() {
            e.cover_q = format!("{} box art", e.name);
        }
        e.search_blob = format!(
            "{} {} {} {} {} {} {} {} {} {}",
            e.name,
            e.repo,
            e.console,
            catalog::console_label(&e.console),
            e.developer,
            e.toolchain,
            e.author,
            e.game,
            if e.ai { "ai-assisted" } else { "" },
            e.tags.join(" ")
        )
        .to_lowercase();
    }
}

/// `<data>/Decomps/<slug>` — installed project trees live here.
pub fn decomps_root() -> Option<PathBuf> {
    crate::settings::data_root().map(|d| d.join("Decomps"))
}

fn install_dir(slug: &str) -> Option<PathBuf> {
    decomps_root().map(|d| d.join(slug))
}

/// The `pushed_at` the installed copy was downloaded at, if installed.
/// The marker's second line carries the release tag (or `source`) —
/// `installed_stamp` reads line 1 only so both stay independent.
fn installed_stamp(dir: &Path) -> Option<String> {
    std::fs::read_to_string(dir.join(MARKER))
        .ok()
        .and_then(|s| s.lines().next().map(|l| l.trim().to_string()))
        .filter(|s| !s.is_empty())
}

/// The release tag a binary install came from (`source` installs and
/// missing markers both return `None`).
fn installed_release(dir: &Path) -> Option<String> {
    std::fs::read_to_string(dir.join(MARKER))
        .ok()
        .and_then(|s| {
            let t = s.lines().nth(1)?.trim();
            (!t.is_empty() && t != "source").then(|| t.to_string())
        })
}

/// Remote facts the update check collects per project.
#[derive(Clone, Default)]
pub(crate) struct RemoteInfo {
    /// ISO-8601 UTC — lexically comparable for update checks.
    pushed_at: String,
    err: Option<String>,
}

/// What a card's action button does right now.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Action {
    /// Not installed — download the release/source.
    Install,
    /// Installed, remote is newer — re-download.
    Update,
    /// Installed and current — open the folder.
    Open,
}

/// The card's resolved action: installed marker + remote check in,
/// button label out. `pushed_at` strings are ISO-8601 so a lexical
/// compare is a real ordering. A failed check never dead-ends the
/// card — Install will surface its own error through the worker.
pub fn card_action(installed: Option<&str>, remote: Option<&RemoteInfo>) -> Action {
    match installed {
        None => Action::Install,
        Some(_) => match remote {
            Some(r) if r.err.is_none() && !r.pushed_at.is_empty() => {
                if r.pushed_at.as_str() > installed.unwrap_or("") {
                    Action::Update
                } else {
                    Action::Open
                }
            }
            // No remote data (unchecked or errored) — installed is
            // installed; offer the folder.
            _ => Action::Open,
        },
    }
}

/// Result of a catalog fetch/cache-load, delivered to the view.
type CatalogResult = Result<catalog::Catalog, String>;

/// Maturity chip rows in the filter drawer — the raw upstream
/// `status` strings each chip matches (`fully` and `stable` share
/// the "Complete" label). Label/color come from
/// `catalog::status_label`, ordered Experimental → Complete like a
/// progression.
const STATUS_OPTS: &[&[&str]] = &[
    &["experimental"],
    &["beta"],
    &["usable"],
    &["playable"],
    &["fully", "stable"],
];

/// List ordering — `Catalog` keeps the fetched dataset's order.
#[derive(Clone, Copy, PartialEq, Eq, Default)]
enum SortKey {
    #[default]
    Catalog,
    Stars,
    Name,
    Year,
    Updated,
}

const SORT_OPTS: &[(&str, SortKey)] = &[
    ("Catalog", SortKey::Catalog),
    ("Stars", SortKey::Stars),
    ("Name", SortKey::Name),
    ("Year", SortKey::Year),
    ("Updated", SortKey::Updated),
];

/// Chip order for the platform filter — grouped by maker like the
/// site's category row (Nintendo → Sony → Sega → Xbox → PC/misc);
/// ids not listed sort after, alphabetically.
const CONSOLE_ORDER: &[&str] = &[
    "nes", "snes", "n64", "gamecube", "wii", "wiiu", "switch", "switch2", "virtualboy", "gb", "gbc",
    "gba", "nds", "3ds", "ps1", "ps2", "ps3", "ps4", "ps5", "psp", "vita", "megadrive", "genesis",
    "segacd", "megacd", "32x", "sms", "gamegear", "saturn", "dreamcast", "xbox", "x360", "xboxone",
    "xsx", "dos", "pc", "mac", "pc98", "amiga", "c64", "msx", "mobile", "arcade", "neogeo", "other",
];

/// View state — the shared item list, the loaded catalog, the
/// kind/search filters, remote check results and in-flight
/// downloads keyed by slug. The list itself is the same
/// `carousel::Carousel` the music/emulation views drive: one widget
/// for the perspective carousel and both card grids, its spring
/// scrolling, scrollbar, marquee and menus.
pub struct DecompView {
    /// The shared item list — every item's `path` is its slug.
    pub cards: carousel::Carousel,
    /// Texture/decode pool the shared list draws covers through.
    row: AlbumRow,
    /// slug → `entries` index — card paths are slugs, so the info
    /// pane resolves the focused item through this.
    slug_idx: HashMap<String, usize>,
    /// slug → installed-stamp cache — refreshed on catalog load,
    /// download completion and a staleness timer (every frame would
    /// mean ~900 fs stats).
    installed: HashMap<String, Option<String>>,
    installed_at: Instant,
    /// Working catalog — the fallback manifest until the fetched or
    /// cached `catalog.json` lands.
    entries: Vec<Entry>,
    catalog: Option<catalog::Catalog>,
    catalog_rx: Option<mpsc::Receiver<CatalogResult>>,
    catalog_loading: bool,
    catalog_started: bool,
    /// slug → remote info. Filled from catalog stats in catalog mode;
    /// by the per-repo check worker in fallback mode.
    remote: HashMap<String, RemoteInfo>,
    check_rx: Option<mpsc::Receiver<(String, RemoteInfo)>>,
    check_running: bool,
    downloads: HashMap<String, crate::emulation::emu_dl::Shared>,
    notice: Option<String>,
    /// One-shot fallback check — armed only when no catalog arrives.
    checked: bool,
    /// Active tab — Favorites, All, or one kind.
    tab: DecompTab,
    /// The Favorites tab's slug set — hydrated from
    /// `cfg.decomp_favorites` once, written back per toggle.
    favorites: BTreeSet<String>,
    /// One-shot flag for hydrating `favorites`/`bins` from cfg —
    /// DecompView::new runs before cfg is in scope.
    persisted_loaded: bool,
    /// `favorites` changed — view() writes it into cfg.
    favorites_dirty: bool,
    /// Per-slug play/launcher exe choices — mirror of
    /// `cfg.decomp_bins` (same hydrate-once/write-through shape).
    bins: BTreeMap<String, settings::DecompBins>,
    bins_dirty: bool,
    /// Installed slugs → their exe candidates (absolute, sorted the
    /// find_exe way) — feeds the multi-exe picker, the "Choose
    /// executables" gate and Play's saved-choice lookup. Refreshed
    /// with the install-stamp cache.
    installed_exes: HashMap<String, Vec<PathBuf>>,
    /// The two-combobox exe picker — Some while the modal is up.
    exe_prompt: Option<ExePicker>,
    /// Uninstalls deleting on a worker (`remove_dir_all` on a big
    /// install tree must never run on the UI thread) — slugs in
    /// flight gate the menu/button, the rx reports completion.
    uninstalling: HashSet<String>,
    uninstall_rx: Option<mpsc::Receiver<(String, Result<(), String>)>>,
    /// A confirmed close asked the worker to stop the game — the
    /// capture keeps the last frame up with a "Closing…" status
    /// until teardown instead of freezing silently.
    stop_pending: bool,
    /// Filter drawer — open state plus the platform/status/sort
    /// options it owns (search stays in the top-right pill).
    pub filter_open: bool,
    /// Selected console ids (lowercased) — the empty set shows
    /// every platform (entries with no console only match when
    /// unfiltered).
    platforms: HashSet<String>,
    /// Index into `STATUS_OPTS` — `None` shows every maturity.
    status: Option<usize>,
    /// List ordering — `sync_items` rebuilds on change.
    sort: SortKey,
    /// The search pill's filter text lives in `search.text`.
    pub search: SearchPill,
    /// slugs whose cover fetch was already queued this session.
    cover_requested: HashSet<String>,
    cover_req_tx: mpsc::Sender<(String, String, String, Option<PathBuf>)>,
    cover_req_rx: Option<mpsc::Receiver<(String, String, String, Option<PathBuf>)>>,
    cover_res_rx: mpsc::Receiver<(String, bool)>,
    cover_res_tx: mpsc::Sender<(String, bool)>,
    /// The band's layout toggle wrote a persisted setting — the app
    /// consumes this and saves.
    pub settings_dirty: bool,

    // ---- Game capture session ------------------------------------
    // The same machinery the emulation view drives: a `xenia::Session`
    // with `Kind::Decomp` resolves the game's HWND (launcher-aware),
    // hides the real window and feeds WGC frames into the same
    // opaque presentation layer — list ⇄ capture switch, fullscreen,
    // pause/power controls.
    /// The running game session — WGC frames land in `frame_tex`
    /// (CPU mirror) or `gpu_cap` (zero-copy ring).
    pub session: Option<xenia::Session>,
    /// Install dir of the running/launching game — Play on the same
    /// card un-dismisses instead of relaunching.
    session_dir: Option<PathBuf>,
    /// Display name for the launch/status line.
    session_name: String,
    /// Spawn runs on a worker (CreateProcess + job setup) — the
    /// session lands here.
    launch_rx: Option<mpsc::Receiver<Result<xenia::Session, String>>>,
    /// Play on a different card while a session runs — queued until
    /// the running game closes (Lacrima's pending-launch shape).
    /// Carries the resolved exe so a picker choice survives the wait.
    pending_launch: Option<(PathBuf, String, PathBuf)>,
    /// ⇄ list/capture switch — the grid stays live while the
    /// capture runs underneath (Lacrima's dismissed viewport).
    pub viewport_dismissed: bool,
    /// Game-fullscreen — the capture covers the whole view (the app
    /// window itself goes fullscreen via the F12 path).
    pub game_fs: bool,
    /// Whether WE put the window into fullscreen for `game_fs` —
    /// leaving restores the previous windowed/maximized state.
    fs_drove: bool,
    fs_seen: bool,
    fs_prev_max: bool,
    /// OS cursor hidden while the game owns the screen.
    cursor_hidden: bool,
    /// Presentation-rect tween state — fullscreen transitions glide
    /// between `upper` and `content` over a fixed 0.45s cubic.
    pres_anim: Rect,
    pres_from: Rect,
    pres_t: f32,
    pres_fs: bool,
    /// The opaque capture layer's fade over the grid (0.3s like
    /// Lacrima's DoubleTransition).
    cap_t: f32,
    /// egui texture captured frames upload into (CPU mirror path).
    frame_tex: Option<egui::TextureHandle>,
    /// Last frame seq consumed — ring seq on the zero-copy path,
    /// slot seq on the CPU mirror.
    frame_seq: u64,
    slot_seq: u64,
    /// Persistent frame staging buffer — swapped with the capture
    /// slot so neither side allocates per frame.
    frame_buf: Vec<u8>,
    /// GPU capture pipelines — assigned at boot when the backend is
    /// wgpu (same `CaptureShader` the emulation view uses).
    pub cap_shader: Option<cap_shader::CaptureShader>,
    /// The imported zero-copy ring; `None` puts us on the CPU mirror.
    gpu_cap: Option<cap_shader::ImportedRing>,
    /// Generation whose import already failed — don't retry per frame.
    gpu_failed_gen: u64,
    gpu_err: Option<String>,
    /// Aspect-fill blend — 0 = Uniform (fit), 1 = cover crop; the
    /// tween glides instead of snapping near the fill threshold.
    crop_t: f32,
    crop_from: f32,
    crop_target: f32,
    crop_prog: f32,
    /// UI close request parked for the caller — it owns the confirm
    /// prompt that guards every session stop.
    close_req: bool,
    /// Live capture render options — the "DECOMP" slot in the
    /// shared `cfg.render` map; the settings panel edits this copy
    /// and view() writes it through per change (AutoSave shape).
    render: settings::RenderOpts,
    /// One-shot load flag — `render` hydrates from cfg on the first
    /// view() pass (DecompView::new runs before cfg is in scope).
    render_loaded: bool,
    /// Capture-settings panel open — the same RenderOptionsOverlay
    /// the emulation view shows.
    pub render_open: bool,
    /// Set when `render` changed so view() writes it into cfg.
    render_dirty: bool,
    /// Stats-overlay + pillarbox state — the same bundle the
    /// emulation capture draw uses.
    fx: crate::emulation::CapFx,
    /// Uninstall request parked for the caller's delete prompt —
    /// `(slug, name)` so the dialog can name the project.
    uninstall_req: Option<(String, String)>,
    /// Uninstall asked for the RUNNING game — armed behind the close
    /// prompt, re-fires as `uninstall_req` once the session (or its
    /// in-flight launch) is fully gone.
    pending_uninstall: Option<(String, String)>,
    /// Input tunnel — pointer/keys over the capture PostMessage into
    /// the hidden game window so its own UI (launcher menus, option
    /// dialogs) is reachable. Esc or the band button releases it.
    pub input_tun: bool,
    /// The live frame mapping the tunnel needs — `(dest, uv)` —
    /// refreshed every frame the capture draw computes it.
    tun_map: Option<(Rect, Rect)>,
    /// The client rect's sub-rect inside the captured frame (window
    /// chrome correction) — cached so the end-of-session fade keeps
    /// the same crop after the session drops.
    client_uv: Option<Rect>,
    /// Held mouse-button mask + tracked modifier state so tunneled
    /// events carry correct key flags.
    tun_buttons: u8,
    tun_mods: u8,
    /// Diagnostics — forwarded-event count + last post result, shown
    /// in the capture's bottom-right badge.
    pub tun_sent: u32,
    pub tun_dbg: Option<String>,
}

/// Where a card's Play goes (same shape as the emulation view's
/// PlayRoute): the running game only un-dismisses the capture
/// viewport; a different game queues behind a session close; no
/// session launches straight away.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DecompPlayRoute {
    UnDismiss,
    QueuePending,
    Launch,
}

/// The tab row's identity — "Favorites" leads, then All, then one
/// tab per kind present in the catalog.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DecompTab {
    Favorites,
    All,
    Kind(Kind),
}

/// What the exe picker's Save does with the selection — launch it,
/// queue behind the running game's close, or just persist it (the
/// "Choose executables…" menu path).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PickerMode {
    Launch,
    Queue,
    SaveOnly,
}

/// The multi-exe prompt's state — two comboboxes (play exe +
/// optional setup launcher) over the install's exe candidates.
struct ExePicker {
    slug: String,
    name: String,
    dir: PathBuf,
    mode: PickerMode,
    /// find_exes order — shallowest then largest, index 0 is the
    /// heuristic default the Play selection starts on.
    exes: Vec<PathBuf>,
    play_idx: usize,
    /// None = the "None" row — no launcher configured.
    launcher_idx: Option<usize>,
}

impl Default for DecompView {
    fn default() -> Self {
        let (req_tx, req_rx) = mpsc::channel();
        let (res_tx, res_rx) = mpsc::channel();
        let mut cards = carousel::Carousel::new();
        cards.decomp_menu = true;
        // The horizontal grid's two-row floor — same floor the compact
        // music view applies.
        cards.h_min_rows = 2;
        let mut row = AlbumRow::new();
        // ROM projects get the ROM-file placeholder — the music note
        // reads wrong for coverless decomp/recomp entries.
        row.use_rom_placeholder();
        Self {
            cards,
            row,
            slug_idx: HashMap::new(),
            installed: HashMap::new(),
            installed_at: Instant::now() - std::time::Duration::from_secs(60),
            entries: fallback_entries(),
            catalog: None,
            catalog_rx: None,
            catalog_loading: false,
            catalog_started: false,
            remote: HashMap::new(),
            check_rx: None,
            check_running: false,
            downloads: HashMap::new(),
            notice: None,
            checked: false,
            tab: DecompTab::All,
            favorites: BTreeSet::new(),
            persisted_loaded: false,
            favorites_dirty: false,
            bins: BTreeMap::new(),
            bins_dirty: false,
            installed_exes: HashMap::new(),
            exe_prompt: None,
            uninstalling: HashSet::new(),
            uninstall_rx: None,
            stop_pending: false,
            filter_open: false,
            platforms: HashSet::new(),
            status: None,
            sort: SortKey::Catalog,
            search: SearchPill::default(),
            cover_requested: HashSet::new(),
            cover_req_tx: req_tx,
            cover_req_rx: Some(req_rx),
            cover_res_rx: res_rx,
            cover_res_tx: res_tx,
            settings_dirty: false,
            session: None,
            session_dir: None,
            session_name: String::new(),
            launch_rx: None,
            pending_launch: None,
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
            cap_t: 0.0,
            frame_tex: None,
            frame_seq: 0,
            slot_seq: 0,
            frame_buf: Vec::new(),
            cap_shader: None,
            gpu_cap: None,
            gpu_failed_gen: 0,
            gpu_err: None,
            crop_t: 0.0,
            crop_from: 0.0,
            crop_target: 0.0,
            crop_prog: 1.0,
            close_req: false,
            uninstall_req: None,
            pending_uninstall: None,
            render: settings::RenderOpts::default(),
            render_loaded: false,
            render_open: false,
            render_dirty: false,
            fx: crate::emulation::CapFx::default(),
            input_tun: false,
            tun_map: None,
            client_uv: None,
            tun_buttons: 0,
            tun_mods: 0,
            tun_sent: 0,
            tun_dbg: None,
        }
    }
}

impl DecompView {
    pub fn new() -> Self {
        let mut v = Self::default();
        prepare_entries(&mut v.entries);
        v.rebuild_index();
        v.sync_items();
        v.apply_subset();
        v.refresh_installed();
        v
    }

    /// slug → entries index — rebuilt whenever `entries` is swapped.
    fn rebuild_index(&mut self) {
        self.slug_idx = self
            .entries
            .iter()
            .enumerate()
            .map(|(i, e)| (e.slug.clone(), i))
            .collect();
    }

    /// `entries` indices in the current sort — `sync_items` pushes
    /// them in this order so the list matches the drawer's Sort row.
    fn sort_order(&self) -> Vec<usize> {
        let mut v: Vec<usize> = (0..self.entries.len()).collect();
        let e = &self.entries;
        match self.sort {
            SortKey::Catalog => {}
            SortKey::Stars => v.sort_by(|&a, &b| {
                e[b]
                    .stars
                    .unwrap_or(0)
                    .cmp(&e[a].stars.unwrap_or(0))
                    .then_with(|| e[a].name.cmp(&e[b].name))
            }),
            SortKey::Name => {
                v.sort_by(|&a, &b| e[a].name.to_lowercase().cmp(&e[b].name.to_lowercase()))
            }
            SortKey::Year => v.sort_by(|&a, &b| {
                e[b]
                    .year
                    .unwrap_or(0)
                    .cmp(&e[a].year.unwrap_or(0))
                    .then_with(|| e[a].name.cmp(&e[b].name))
            }),
            SortKey::Updated => v.sort_by(|&a, &b| e[b].pushed_at.cmp(&e[a].pushed_at)),
        }
        v
    }

    /// Push `entries` into the shared list — each item's `path` is
    /// the slug (identity for selection, covers, actions), `keywords`
    /// carries the search haystack so `visible()`'s text filter keeps
    /// matching repo/dev/toolchain/tags, `artist`/`album` stay clean
    /// marquee lines.
    fn sync_items(&mut self) {
        let items = self
            .sort_order()
            .iter()
            .map(|&i| {
                let e = &self.entries[i];
                carousel::Item {
                    path: PathBuf::from(&e.slug),
                    cover: cover_cache(&e.slug)
                        .filter(|c| c.is_file())
                        .map(CoverSrc::File)
                        .unwrap_or_else(|| CoverSrc::Web(Vec::new())),
                    fallback: None,
                    title: e.name.clone(),
                    artist: if !e.developer.is_empty() {
                        e.developer.clone()
                    } else {
                        e.author.clone()
                    },
                    album: format!("{} · {}", catalog::console_label(&e.console), e.kind.label()),
                    keywords: e.search_blob.clone(),
                    duration: None,
                    marker: None,
                    progress: None,
                }
            })
            .collect();
        self.cards.open_items(items, "decomp".to_string());
    }

    /// `Carousel::set_subset` for every active filter at once —
    /// kind tab ∩ platform chips ∩ status chip; `None` when nothing
    /// is filtering so the whole list shows.
    fn apply_subset(&mut self) {
        let status = self.status;
        let tab = self.tab;
        let active = !matches!(tab, DecompTab::All)
            || !self.platforms.is_empty()
            || status.is_some();
        self.cards.set_subset(active.then(|| {
            self.entries
                .iter()
                .filter(|e| {
                    self.tab_matches(e)
                        && (self.platforms.is_empty()
                            || self.platforms.contains(&e.console.to_lowercase()))
                        && status.map_or(true, |i| {
                            STATUS_OPTS[i].contains(&e.status.as_str())
                        })
                })
                .map(|e| PathBuf::from(&e.slug))
                .collect()
        }));
    }

    /// The tab's share of the subset predicate — favorites gate on
    /// the slug set, kind tabs on `e.kind`, All matches everything.
    fn tab_matches(&self, e: &Entry) -> bool {
        match self.tab {
            DecompTab::Favorites => self.favorites.contains(&e.slug),
            DecompTab::All => true,
            DecompTab::Kind(k) => e.kind == k,
        }
    }

    /// Any drawer filter actually narrowing the list — lights the
    /// band's filter icon while the drawer is closed.
    fn filters_active(&self) -> bool {
        !self.platforms.is_empty() || self.status.is_some()
    }

    /// After a filter change: refresh the subset and re-anchor the
    /// focus on the selection (a filtered-out selection lands on the
    /// first shown) — the same contract the kind tabs follow.
    fn apply_filters(&mut self) {
        self.apply_subset();
        self.cards.focus(&self.search.text);
    }

    /// The platform chips — consoles present in the catalog,
    /// `(id, label)` pairs ordered by `CONSOLE_ORDER` then label.
    /// Entries with no console get no chip (they only show when no
    /// platform is selected). Ids are lowercased — the catalog uses
    /// "n64" but the fallback manifest writes "N64".
    fn platform_options(&self) -> Vec<(String, String)> {
        let mut seen = HashSet::new();
        for e in &self.entries {
            if !e.console.is_empty() {
                seen.insert(e.console.to_lowercase());
            }
        }
        let rank = |id: &str| {
            CONSOLE_ORDER
                .iter()
                .position(|c| *c == id)
                .unwrap_or(usize::MAX)
        };
        let mut v: Vec<(String, String)> = seen
            .into_iter()
            .map(|id| {
                let label = catalog::console_label(&id);
                (id, label)
            })
            .collect();
        v.sort_by(|a, b| rank(&a.0).cmp(&rank(&b.0)).then_with(|| a.1.cmp(&b.1)));
        v
    }

    /// Tab switch: restrict the subset and re-anchor the focus on the
    /// selection (a filtered-out selection lands on the first shown).
    fn set_tab(&mut self, t: DecompTab) {
        self.tab = t;
        self.apply_filters();
    }

    /// Context-menu "Add/Remove from Favorites" — flips the slug's
    /// membership and re-filters when the Favorites tab is showing
    /// so an unfavorited card drops out immediately.
    fn toggle_favorite(&mut self, slug: &str) {
        if !self.favorites.remove(slug) {
            self.favorites.insert(slug.to_string());
        }
        self.favorites_dirty = true;
        if matches!(self.tab, DecompTab::Favorites) {
            self.apply_subset();
        }
    }

    /// Sort row: rebuild the list in the new order (open_items resets
    /// the scroll/selection — explicit user reorder, that's fine).
    /// `subset` survives `open_items`, so filters stay applied.
    fn set_sort(&mut self, k: SortKey) {
        if self.sort != k {
            self.sort = k;
            self.sync_items();
        }
    }

    /// Re-stat every install marker — throttled so a frame never pays
    /// ~900 fs stats; called on catalog load, download completion and
    /// when the cache has gone stale.
    fn refresh_installed(&mut self) {
        self.installed = self
            .entries
            .iter()
            .map(|e| {
                (
                    e.slug.clone(),
                    install_dir(&e.slug).as_deref().and_then(installed_stamp),
                )
            })
            .collect();
        // Exe inventory for installed games — the multi-exe picker,
        // the menu's "Choose executables" gate and Play's saved
        // choice all read this instead of re-walking the disk.
        self.installed_exes = self
            .entries
            .iter()
            .filter(|e| {
                self.installed
                    .get(&e.slug)
                    .and_then(|s| s.as_ref())
                    .is_some()
            })
            .filter_map(|e| install_dir(&e.slug).map(|d| (e.slug.clone(), find_exes(&d))))
            .collect();
        self.installed_at = Instant::now();
    }

    /// Consume the layout-toggle's settings write.
    pub fn take_settings_dirty(&mut self) -> bool {
        std::mem::take(&mut self.settings_dirty)
    }

    /// Where a card's Play goes — same routing the emulation view
    /// uses: the running game only un-dismisses the capture
    /// viewport; a different game queues a pending launch behind a
    /// close; no session launches straight away.
    fn play_route(&self, dir: &Path) -> DecompPlayRoute {
        if self.session.is_some() || self.launch_rx.is_some() {
            if self.session_dir.as_deref() == Some(dir) {
                DecompPlayRoute::UnDismiss
            } else {
                DecompPlayRoute::QueuePending
            }
        } else {
            DecompPlayRoute::Launch
        }
    }

    /// Card/pane "Play": resolve the exe, then launch the installed
    /// game as a captured session (or route through the running
    /// one). A multi-exe install with no saved choice opens the
    /// two-combobox picker instead of guessing — the launch
    /// continues when it confirms.
    pub fn play_entry(&mut self, e: &Entry, dir: &Path) {
        let route = self.play_route(dir);
        // Same game running → just bring the viewport back; no exe
        // resolution needed at all.
        if route == DecompPlayRoute::UnDismiss {
            self.viewport_dismissed = false;
            return;
        }
        let name = e.name.clone();
        // A saved choice wins only while the file still exists — a
        // reinstall that dropped it re-opens the picker.
        let exe = match self.saved_bin(&e.slug, dir, |b| &b.play) {
            Some(p) => Some(p),
            None => {
                let exes = self
                    .installed_exes
                    .get(&e.slug)
                    .cloned()
                    .filter(|v| !v.is_empty())
                    .unwrap_or_else(|| find_exes(dir));
                if exes.len() > 1 {
                    self.open_exe_picker(
                        e,
                        dir,
                        exes,
                        if route == DecompPlayRoute::QueuePending {
                            PickerMode::Queue
                        } else {
                            PickerMode::Launch
                        },
                    );
                    return;
                }
                exes.into_iter().next()
            }
        };
        let Some(exe) = exe else {
            self.notice = Some("No executable found — opening the folder".into());
            open_in_file_manager(dir);
            return;
        };
        match route {
            DecompPlayRoute::QueuePending => {
                self.pending_launch = Some((dir.to_path_buf(), name, exe));
                self.request_close();
            }
            // UnDismiss returned above.
            DecompPlayRoute::Launch | DecompPlayRoute::UnDismiss => {
                self.launch(dir, name, exe)
            }
        }
    }

    /// The saved launcher exe — only while the file still exists.
    fn launcher_exe(&self, e: &Entry, dir: &Path) -> Option<PathBuf> {
        self.saved_bin(&e.slug, dir, |b| &b.launcher)
    }

    /// One side of `settings::DecompBins` resolved to a live file —
    /// `pick` selects the play or launcher rel path.
    fn saved_bin(
        &self,
        slug: &str,
        dir: &Path,
        pick: fn(&settings::DecompBins) -> &String,
    ) -> Option<PathBuf> {
        self.bins
            .get(slug)
            .map(|b| pick(b))
            .filter(|rel| !rel.is_empty())
            .map(|rel| dir.join(rel))
            .filter(|p| p.is_file())
    }

    /// Pane "Launcher" — the setup launcher is NOT a capture
    /// target: it spawns detached on the desktop, independent of
    /// any running session (capturing a config tool's window makes
    /// no sense — the game's own session is the capture one).
    fn launch_launcher(&mut self, e: &Entry, dir: &Path) {
        match self.launcher_exe(e, dir) {
            Some(exe) => {
                match std::process::Command::new(&exe).current_dir(dir).spawn() {
                    Ok(_) => {
                        self.notice = Some(format!("{} launcher started", e.name));
                    }
                    Err(err) => {
                        self.notice = Some(format!("Launcher failed to start: {err}"));
                    }
                }
            }
            None => {
                self.notice = Some("No launcher configured for this project".into());
            }
        }
    }

    /// The exe picker — over the game's candidates, preselected to
    /// the saved choices (or the find_exe heuristic for play).
    /// "Choose executables…" calls this with SaveOnly; Play with
    /// Launch/Queue.
    fn open_exe_picker(&mut self, e: &Entry, dir: &Path, exes: Vec<PathBuf>, mode: PickerMode) {
        let saved = self.bins.get(&e.slug);
        let rel = |p: &Path| rel_exe(dir, p);
        self.exe_prompt = Some(ExePicker {
            slug: e.slug.clone(),
            name: e.name.clone(),
            dir: dir.to_path_buf(),
            mode,
            play_idx: saved
                .and_then(|b| exes.iter().position(|p| rel(p) == b.play))
                .unwrap_or(0),
            launcher_idx: saved.and_then(|b| {
                if b.launcher.is_empty() {
                    None
                } else {
                    exes.iter().position(|p| rel(p) == b.launcher)
                }
            }),
            exes,
        });
    }

    /// Picker confirmed — persist the play/launcher choice (rel
    /// paths, keyed by slug) and dispatch per mode.
    fn picker_apply(&mut self, pk: ExePicker) {
        let play = pk.exes[pk.play_idx].clone();
        self.bins.insert(
            pk.slug.clone(),
            settings::DecompBins {
                play: rel_exe(&pk.dir, &play),
                launcher: pk
                    .launcher_idx
                    .map(|i| rel_exe(&pk.dir, &pk.exes[i]))
                    .unwrap_or_default(),
            },
        );
        self.bins_dirty = true;
        match pk.mode {
            PickerMode::Launch => self.launch(&pk.dir, pk.name, play),
            PickerMode::Queue => {
                self.pending_launch = Some((pk.dir.clone(), pk.name, play));
                self.request_close();
            }
            PickerMode::SaveOnly => {}
        }
    }

    /// Spawn the capture session on a worker — the process +
    /// resolve worker land via `launch_rx`. `exe` is already
    /// resolved (saved choice, picker result or heuristic).
    fn launch(&mut self, dir: &Path, name: String, exe: PathBuf) {
        self.notice = None;
        xenia::session_log(&format!(
            "decomp launch dir={} exe={}",
            dir.display(),
            exe.display()
        ));
        let root = dir.to_path_buf();
        let exe_s = exe.to_string_lossy().into_owned();
        let (tx, rx) = mpsc::channel();
        // LowLatencyCapture → the capture pool depth for the
        // session about to start (the panel has no row for
        // it; the DECOMP render slot carries the default).
        let low_latency = self.render.low_latency;
        std::thread::spawn(move || {
            let _ = tx.send(xenia::Session::start(
                &exe_s,
                &exe,
                low_latency,
                None,
                xenia::Kind::Decomp,
                None,
                Some(root),
            ));
        });
        self.launch_rx = Some(rx);
        self.session_dir = Some(dir.to_path_buf());
        self.session_name = name.clone();
        self.notice = Some(format!("Launching {name}…"));
    }

    /// Ask the running session to stop the game — or cancel a
    /// launch still in flight: dropping the receiver fails the
    /// spawn worker's send and the orphaned `Session` reaps the
    /// process it just started (Drop kills the child + job tree).
    pub fn stop_session(&mut self) {
        if let Some(s) = &self.session {
            s.stop();
            // Non-blocking — the worker posts WM_CLOSE; the flag
            // drives the "Closing…" status until teardown lands.
            self.stop_pending = true;
        } else if self.launch_rx.is_some() {
            self.launch_rx = None;
            self.session_dir = None;
        }
    }

    /// Flag a close request — the caller turns it into the
    /// Switch-style "Close game?" confirm instead of stopping
    /// directly.
    pub fn request_close(&mut self) {
        self.close_req = true;
    }

    /// Consume a parked close request — once, so a stale flag can't
    /// reopen the prompt after it's been answered.
    pub fn take_close_request(&mut self) -> bool {
        std::mem::replace(&mut self.close_req, false)
    }

    /// Card/pane "Uninstall" — parks a `(slug, name)` request the
    /// caller routes through the delete-confirm prompt (same shape
    /// as `request_close`). Uninstalling the RUNNING game goes
    /// through the close prompt first — its install dir can't be
    /// deleted mid-session — then re-arms once teardown lands.
    fn request_uninstall(&mut self, e: &Entry) {
        // Already deleting — a second request would just queue
        // another confirm for a tree that's already going away.
        if self.uninstalling.contains(&e.slug) {
            return;
        }
        let req = (e.slug.clone(), e.name.clone());
        if self.session_dir == install_dir(&e.slug) {
            self.pending_uninstall = Some(req);
            self.request_close();
        } else {
            self.uninstall_req = Some(req);
        }
    }

    /// Consume a parked uninstall request — once, same reason as
    /// `take_close_request`.
    pub fn take_uninstall_request(&mut self) -> Option<(String, String)> {
        self.uninstall_req.take()
    }

    /// The pending_uninstall → uninstall_req handoff once the dir
    /// frees (session torn down, launch canceled or failed). Called
    /// by view() right after each spot that clears `session_dir`.
    fn settle_uninstall(&mut self) {
        if self.session_dir.is_none() && self.launch_rx.is_none() {
            if let Some(req) = self.pending_uninstall.take() {
                self.uninstall_req = Some(req);
            }
        }
    }

    /// Confirmed uninstall — drop the install tree ON A WORKER
    /// (remove_dir_all on a big install would freeze the UI), drop
    /// a queued Play for it, and refresh the stamp cache when the
    /// rx reports back so cards and the pane flip back to Install.
    /// Refuses while the game still owns a session or in-flight
    /// launch (the running path re-arms after teardown instead, so
    /// this can't race the filesystem locks).
    pub fn uninstall(&mut self, slug: &str, ctx: &egui::Context) {
        let Some(dir) = install_dir(slug) else {
            return;
        };
        if self.session_dir.as_deref() == Some(dir.as_path()) {
            return;
        }
        if !self.uninstalling.insert(slug.to_string()) {
            return; // already deleting
        }
        if self
            .pending_launch
            .as_ref()
            .is_some_and(|(d, _, _)| d == &dir)
        {
            self.pending_launch = None;
        }
        self.notice = Some(format!("Uninstalling {slug}…"));
        let (tx, rx) = mpsc::channel();
        let slug_c = slug.to_string();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let res = std::fs::remove_dir_all(&dir).map_err(|e| e.to_string());
            let _ = tx.send((slug_c, res));
            ctx.request_repaint();
        });
        self.uninstall_rx = Some(rx);
    }

    /// The ⇄ switch — dismissing also drops game-fullscreen and the
    /// input tunnel so the app window comes back; un-dismiss is the
    /// toggle's other half.
    pub fn toggle_viewport(&mut self) {
        if self.viewport_dismissed {
            self.viewport_dismissed = false;
        } else {
            self.viewport_dismissed = true;
            self.game_fs = false;
            self.input_tun = false;
        }
    }

    /// The input-tunnel toggle — the band's pointer icon and Ctrl+M:
    /// while lit, clicks/keys over the capture PostMessage into the
    /// game's hidden window.
    pub fn toggle_input_tunnel(&mut self) {
        self.input_tun = !self.input_tun;
        if self.input_tun {
            if let Some(s) = &self.session {
                s.send_activation();
            }
        }
    }

    /// Entering also un-dismisses the viewport: `game_fs` alone is a
    /// request — the capture layer must be up for it to mean
    /// anything.
    pub fn toggle_fullscreen(&mut self) {
        self.game_fs = !self.game_fs;
        if self.game_fs {
            self.viewport_dismissed = false;
        }
    }

    /// Count of items the shared list currently shows (subset + text
    /// filter applied) — the band's "n of m shown".
    fn shown_count(&self) -> usize {
        self.cards.visible(&self.search.text).len()
    }

    /// Per-kind counts for the tabs.
    fn kind_counts(&self) -> HashMap<Kind, usize> {
        let mut m = HashMap::new();
        for e in &self.entries {
            *m.entry(e.kind).or_insert(0) += 1;
        }
        m
    }

    /// Kick the catalog worker: serve the disk cache first (instant
    /// entries), then fetch upstream when the cache is stale or
    /// missing — the fetched catalog arrives as a second message.
    /// `force` skips the freshness check (manual refresh).
    fn spawn_catalog(&mut self, force: bool, ctx: &egui::Context) {
        if self.catalog_loading {
            return;
        }
        self.catalog_loading = true;
        self.catalog_started = true;
        let (tx, rx) = mpsc::channel();
        self.catalog_rx = Some(rx);
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let cached = catalog::load_cached();
            let stale = cached.as_ref().map(catalog::is_stale).unwrap_or(true);
            if let Some(c) = &cached {
                if tx.send(Ok(c.clone())).is_err() {
                    return;
                }
                ctx.request_repaint();
            }
            if cached.is_some() && !stale && !force {
                return;
            }
            match catalog::fetch() {
                Ok(c) => {
                    let _ = tx.send(Ok(c));
                    ctx.request_repaint();
                }
                Err(e) => {
                    // A stale cache still beats the fallback manifest.
                    if cached.is_none() {
                        let _ = tx.send(Err(e));
                        ctx.request_repaint();
                    }
                }
            }
        });
    }

    /// Fallback-mode check: one `repos/{o}/{r}` GET per project,
    /// paced to stay under GitHub's secondary rate limit. In catalog
    /// mode `pushed_at` comes free with the data — this only runs
    /// when the catalog never arrived.
    pub fn check_updates(&mut self, ctx: &egui::Context) {
        if self.check_running {
            return;
        }
        if self.catalog.is_some() {
            // Catalog mode: refreshing means re-fetching the dataset.
            self.spawn_catalog(true, ctx);
            return;
        }
        self.check_running = true;
        let (tx, rx) = mpsc::channel();
        self.check_rx = Some(rx);
        let repos: Vec<(String, String)> = self
            .entries
            .iter()
            .filter(|e| !e.repo.is_empty())
            .map(|e| (e.slug.clone(), e.repo.clone()))
            .collect();
        std::thread::spawn(move || {
            let agent = crate::emulation::emu_dl::agent();
            for (i, (slug, repo)) in repos.iter().enumerate() {
                if i > 0 {
                    std::thread::sleep(std::time::Duration::from_millis(350));
                }
                let url = format!("https://api.github.com/repos/{repo}");
                let info = match agent
                    .get(&url)
                    .header("User-Agent", USER_AGENT)
                    .header("Accept", "application/vnd.github+json")
                    .call()
                {
                    Ok(mut resp) => match resp.body_mut().read_to_string() {
                        Ok(text) => RemoteInfo {
                            pushed_at: serde_json::from_str::<serde_json::Value>(&text)
                                .ok()
                                .and_then(|v| v.get("pushed_at")?.as_str().map(|s| s.to_string()))
                                .unwrap_or_default(),
                            err: None,
                        },
                        Err(e) => RemoteInfo {
                            err: Some(format!("{e}")),
                            ..Default::default()
                        },
                    },
                    Err(e) => RemoteInfo {
                        err: Some(format!("{e}")),
                        ..Default::default()
                    },
                };
                if tx.send((slug.clone(), info)).is_err() {
                    return;
                }
            }
        });
    }

    /// Arrow-key navigation — the shared list's directional walk:
    /// ±1 horizontally, ±columns vertically in the grids.
    pub fn move_selection(&mut self, dx: i32, dy: i32) {
        self.cards.arrow(&self.search.text, dx, dy);
    }

    /// Enter — runs the focused entry's action (Install/Update/
    /// Play/Open), same as its pane buttons.
    pub fn activate_selected(&mut self) {
        if let Some(p) = self.cards.focused_path(&self.search.text) {
            self.activate_slug(&p.to_string_lossy());
        }
    }

    /// The card's resolved action, run for `entry`.
    fn activate(&mut self, e: &Entry) {
        if e.repo.is_empty() {
            return;
        }
        match card_action(
            install_dir(&e.slug)
                .as_deref()
                .and_then(|d| installed_stamp(d))
                .as_deref(),
            self.remote.get(&e.slug),
        ) {
            Action::Install | Action::Update => self.download(e),
            Action::Open => {
                if let Some(dir) = install_dir(&e.slug) {
                    self.play_entry(e, &dir);
                }
            }
        }
    }

    fn activate_slug(&mut self, slug: &str) {
        if let Some(i) = self.entries.iter().position(|e| e.slug == slug) {
            let e = self.entries[i].clone();
            self.activate(&e);
        }
    }

    /// Release/zipball → extract → copy into `<data>/Decomps/<slug>`
    /// on a worker; `DlProgress` carries stage/frac for the card.
    fn download(&mut self, e: &Entry) {
        if self.downloads.contains_key(&e.slug) {
            return;
        }
        let dl: crate::emulation::emu_dl::Shared = std::sync::Arc::new(std::sync::Mutex::new(
            crate::emulation::emu_dl::DlProgress {
                stage: format!("Fetching {}…", e.name),
                ..Default::default()
            },
        ));
        let shared = dl.clone();
        let repo = e.repo.clone();
        let slug = e.slug.clone();
        std::thread::spawn(move || {
            let res = download_work(&shared, &repo, &slug);
            let mut g = shared.lock().unwrap_or_else(|e| e.into_inner());
            g.done = Some(res);
        });
        self.downloads.insert(e.slug.clone(), dl);
    }

    /// Adopt a fetched/cached catalog: entries, per-repo stats as the
    /// remote map, search blobs.
    fn adopt_catalog(&mut self, mut c: catalog::Catalog) {
        prepare_entries(&mut c.entries);
        self.remote = c
            .entries
            .iter()
            .map(|e| {
                (
                    e.slug.clone(),
                    RemoteInfo {
                        pushed_at: e.pushed_at.clone(),
                        err: None,
                    },
                )
            })
            .collect();
        self.entries = std::mem::take(&mut c.entries);
        self.notice = None;
        self.catalog = Some(c);
        self.rebuild_index();
        self.sync_items();
        self.apply_subset();
        self.refresh_installed();
    }

    /// Per-frame bookkeeping: kick the catalog + cover workers, drain
    /// all channels, retire finished downloads, keep repaints flowing.
    fn pump(&mut self, ctx: &egui::Context) {
        if !self.catalog_started {
            self.spawn_catalog(false, ctx);
        }
        if let Some(req_rx) = self.cover_req_rx.take() {
            let res_tx = self.cover_res_tx.clone();
            let c = ctx.clone();
            std::thread::spawn(move || cover_work(req_rx, res_tx, c));
        }
        let mut catalog_msgs = Vec::new();
        let mut catalog_dead = false;
        if let Some(rx) = &self.catalog_rx {
            loop {
                match rx.try_recv() {
                    Ok(r) => catalog_msgs.push(r),
                    Err(mpsc::TryRecvError::Empty) => break,
                    Err(mpsc::TryRecvError::Disconnected) => {
                        catalog_dead = true;
                        break;
                    }
                }
            }
        }
        for m in catalog_msgs {
            match m {
                Ok(c) => self.adopt_catalog(c),
                Err(e) => self.notice = Some(e),
            }
        }
        if catalog_dead {
            self.catalog_rx = None;
            self.catalog_loading = false;
        }
        // Fallback mode: no catalog after the worker finished → run
        // the old per-repo check once.
        if self.catalog_started
            && !self.catalog_loading
            && self.catalog.is_none()
            && !self.checked
        {
            self.checked = true;
            self.check_updates(ctx);
        }
        loop {
            match self.cover_res_rx.try_recv() {
                // The worker cached art to disk — swap the item's
                // cover source so the row's decode pool picks it up.
                Ok((slug, true)) => {
                    if let Some(c) = cover_cache(&slug).filter(|f| f.is_file()) {
                        self.cards
                            .set_cover(&PathBuf::from(&slug), CoverSrc::File(c));
                    }
                }
                Ok((_, false)) => {}
                Err(_) => break,
            }
        }
        if let Some(rx) = &self.check_rx {
            let mut dead = false;
            loop {
                match rx.try_recv() {
                    Ok((slug, info)) => {
                        self.remote.insert(slug, info);
                    }
                    Err(mpsc::TryRecvError::Empty) => break,
                    Err(mpsc::TryRecvError::Disconnected) => {
                        dead = true;
                        break;
                    }
                }
            }
            if dead {
                self.check_rx = None;
                self.check_running = false;
            }
        }
        let mut finished = Vec::new();
        for (slug, dl) in &self.downloads {
            let g = dl.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(res) = &g.done {
                finished.push((slug.clone(), res.clone()));
            }
        }
        for (slug, res) in finished {
            self.downloads.remove(&slug);
            match res {
                Ok(path) => {
                    self.notice = Some(format!("Installed to {path}"));
                    self.refresh_installed();
                }
                Err(e) => self.notice = Some(e),
            }
        }
        if self.check_running || self.catalog_loading || !self.downloads.is_empty() {
            ctx.request_repaint();
        }
    }
}

/// Best host-matching asset from a release `assets` array — the
/// current OS's build is required (explicit marker), foreign-OS
/// artifacts, symbols, checksums, source dumps and debug packages
/// are rejected up front, and `arch_ok` (the emu_dl gate) filters
/// the arm/riscv builds release listings mix into the same page.
/// The host's arch markers only *score* — a 32-bit x86 build still
/// wins when it's the only host candidate (WoW64 runs it), and
/// unmarked single archives keep working.
/// Which release-asset names belong to a host OS: a `need` marker
/// must appear in the (lowercased) name — explicit host build —
/// while any `foreign` marker rejects it outright.
struct OsMarks {
    foreign: &'static [&'static str],
    need: &'static [&'static str],
}

const WINDOWS_MARKS: OsMarks = OsMarks {
    foreign: &[
        "linux", "macos", "darwin", "osx", "android", "ios", "freebsd", "appimage", "flatpak",
        ".deb", ".rpm", ".dmg", ".pkg",
    ],
    need: &[
        "windows", "win64", "win32", "-win", "win-", "msvc", ".exe", ".msi", "-pc.",
    ],
};
const MACOS_MARKS: OsMarks = OsMarks {
    foreign: &[
        "windows", "win64", "win32", "-win", "win-", "msvc", ".exe", ".msi", "linux", "ubuntu",
        "debian", "fedora", "appimage", "flatpak", ".deb", ".rpm", "android", "ios", "freebsd",
    ],
    need: &["macos", "darwin", "osx", ".dmg", ".pkg", "apple", "universal"],
};
const LINUX_MARKS: OsMarks = OsMarks {
    foreign: &[
        "windows", "win64", "win32", "-win", "win-", "msvc", ".exe", ".msi", "macos", "darwin",
        "osx", ".dmg", ".pkg", "android", "ios",
    ],
    need: &["linux", "ubuntu", "debian", "fedora", "appimage", "flatpak", ".deb", ".rpm", ".tar"],
};

// Arch markers: a hit scores +2; `arch_compat` marks 32-bit intel
// builds that still run on x86_64 (WoW64/multilib) at +1 — below a
// native arch marker but above an unmarked sibling.
const X64_HIT: &[&str] = &["x64", "x86_64", "amd64"];
const X64_COMPAT: &[&str] = &["i386", "i686", "-x86.", "-x86-", "x86-32"];
const ARM64_HIT: &[&str] = &["arm64", "aarch64"];

// `cfg!` (not `#[cfg]`) keeps every table referenced on every host —
// a per-OS `#[cfg]` const would dead-code its siblings into warnings.
const HOST_MARKS: OsMarks = if cfg!(windows) {
    WINDOWS_MARKS
} else if cfg!(target_os = "macos") {
    MACOS_MARKS
} else {
    LINUX_MARKS
};

const ARCH_HIT: &[&str] = if cfg!(target_arch = "x86_64") {
    X64_HIT
} else if cfg!(target_arch = "aarch64") {
    ARM64_HIT
} else {
    &[]
};
const ARCH_COMPAT: &[&str] = if cfg!(target_arch = "x86_64") { X64_COMPAT } else { &[] };

fn pick_os_asset(assets: &[serde_json::Value]) -> Option<String> {
    pick_asset(assets, &HOST_MARKS, ARCH_HIT, ARCH_COMPAT)
}

/// The matcher behind `pick_os_asset`, with the host tables as
/// parameters so tests exercise every OS's picking on any host.
fn pick_asset(
    assets: &[serde_json::Value],
    marks: &OsMarks,
    arch_hit: &[&str],
    arch_compat: &[&str],
) -> Option<String> {
    // Junk + other-OS markers — rejected on every host.
    const JUNK: &[&str] = &[
        "symbols", ".sig", ".sha", "checksum", "source", "-src", "debug", ".pdb", ".txt",
        ".json",
    ];

    let mut best: Option<(i32, &str)> = None;
    for a in assets {
        let Some(n) = a.get("name").and_then(|v| v.as_str()).map(str::to_lowercase) else {
            continue;
        };
        let Some(url) = a.get("browser_download_url").and_then(|v| v.as_str()) else {
            continue;
        };
        if JUNK.iter().any(|m| n.contains(m)) || marks.foreign.iter().any(|m| n.contains(m)) {
            continue;
        }
        if !crate::emulation::emu_dl::arch_ok(&n) {
            continue;
        }
        // An explicit host-OS marker is required — a foreign x64
        // tarball otherwise scores just as well as our build.
        if !marks.need.iter().any(|m| n.contains(m)) {
            continue;
        }
        let mut score = 0;
        if arch_hit.iter().any(|m| n.contains(m)) {
            score += 2;
        }
        // 32-bit intel builds run on x86_64 too — below the x64
        // score but above an unmarked sibling.
        if arch_compat.iter().any(|m| n.contains(m)) {
            score += 1;
        }
        if n.ends_with(".zip") || n.ends_with(".7z") {
            score += 1;
        }
        if score > best.map(|(s, _)| s).unwrap_or(-1) {
            best = Some((score, url));
        }
    }
    best.map(|(_, u)| u.to_string())
}

/// The release to install from a `/releases` listing (newest
/// first): newest non-draft STABLE wins; only when no stable entry
/// exists does a prerelease qualify — prerelease-only repos like
/// recvx-enhanced-port 404 `releases/latest` but still list here.
/// Drafts are never install candidates.
fn pick_release(arr: &[serde_json::Value]) -> Option<&serde_json::Value> {
    let flag = |r: &serde_json::Value, key: &str| {
        r.get(key).and_then(|v| v.as_bool()).unwrap_or(false)
    };
    arr.iter()
        .find(|r| !flag(r, "draft") && !flag(r, "prerelease"))
        .or_else(|| arr.iter().find(|r| !flag(r, "draft")))
}

/// Whether a downloaded asset is an archive we can extract —
/// `extract_archive` covers zip/7z and the tar family; anything
/// else (a bare .exe, an AppImage-less binary) is copied as-is.
fn is_archive(name: &str) -> bool {
    let n = name.to_lowercase();
    [
        ".zip", ".7z", ".tar", ".tar.gz", ".tgz", ".tar.xz", ".txz", ".tar.zst",
    ]
    .iter()
    .any(|e| n.ends_with(e))
}

/// Card label for the action button click path — kept separate so the
/// click handler and Enter share `activate`'s decision.
fn download_work(
    dl: &crate::emulation::emu_dl::Shared,
    repo: &str,
    slug: &str,
) -> Result<String, String> {
    let root = decomps_root().ok_or("Could not resolve the data directory")?;
    // Per-slug staging — concurrent installs share nothing.
    let stage_dir = root.join("dl_tmp").join(slug);
    std::fs::create_dir_all(&stage_dir).map_err(|e| format!("Decomps dir not writable: {e}"))?;

    // Repo info first — the marker stores the pushed_at we fetched
    // at download time, so the next check compares honestly.
    crate::emulation::emu_dl::set(dl, "Checking remote…", 0.0);
    let agent = crate::emulation::emu_dl::agent();
    let info_url = format!("https://api.github.com/repos/{repo}");
    let pushed_at = agent
        .get(&info_url)
        .header("User-Agent", USER_AGENT)
        .call()
        .ok()
        .and_then(|mut r| r.body_mut().read_to_string().ok())
        .and_then(|text| {
            serde_json::from_str::<serde_json::Value>(&text)
                .ok()
                .and_then(|v| v.get("pushed_at")?.as_str().map(|s| s.to_string()))
        })
        .unwrap_or_default();

    let dest = install_dir(slug).ok_or("Could not resolve the install dir")?;
    // Releases first — a matching OS binary beats the source zipball
    // when the project publishes builds. Most decomps ship none, so
    // the source path stays the fallback.
    let mode = match try_release(dl, &agent, repo, &stage_dir, &dest) {
        Some(tag) => tag,
        None => {
            source_download(dl, repo, slug, &stage_dir, &dest)?;
            "source".to_string()
        }
    };
    let _ = std::fs::write(
        dest.join(MARKER),
        format!("{}\n{}", pushed_at.trim(), mode),
    );
    let _ = std::fs::remove_dir_all(&stage_dir);
    crate::emulation::emu_dl::set(dl, "Done", 1.0);
    Ok(dest.to_string_lossy().into_owned())
}

/// `releases/latest` → the best OS asset → download + unpack (or
/// copy, for bare binaries) into `dest`. Returns the release tag on
/// success; `None` on no-release, no-matching-asset, or any failure
/// — the caller falls back to the source zipball either way.
fn try_release(
    dl: &crate::emulation::emu_dl::Shared,
    agent: &ureq::Agent,
    repo: &str,
    stage_dir: &Path,
    dest: &Path,
) -> Option<String> {
    crate::emulation::emu_dl::set(dl, "Checking release…", 0.0);
    // `/releases/latest` only sees stable tags — repos that ship
    // prereleases only (recvx-enhanced-port) 404 and the old code
    // silently fell back to the source zipball. The list endpoint
    // covers both: newest non-draft STABLE wins, else newest
    // non-draft at all (a prerelease build still beats source).
    let url = format!("https://api.github.com/repos/{repo}/releases?per_page=10");
    let mut resp = agent
        .get(&url)
        .header("User-Agent", USER_AGENT)
        .header("Accept", "application/vnd.github+json")
        .call()
        .ok()?;
    let arr: Vec<serde_json::Value> =
        serde_json::from_str(&resp.body_mut().read_to_string().ok()?).ok()?;
    let v = pick_release(&arr)?;
    let tag = v.get("tag_name")?.as_str()?.to_string();
    let asset = pick_os_asset(v.get("assets")?.as_array()?)?;
    let fname = asset.rsplit('/').next().unwrap_or("asset.bin");
    let file = stage_dir.join(fname);
    crate::emulation::emu_dl::download(dl, &format!("Downloading {tag}…"), &asset, &file).ok()?;

    crate::emulation::emu_dl::set(dl, "Installing…", 0.0);
    std::fs::create_dir_all(dest).ok()?;
    let ok = if is_archive(fname) {
        let extracted = stage_dir.join("extracted");
        let _ = std::fs::remove_dir_all(&extracted);
        std::fs::create_dir_all(&extracted).is_ok()
            && crate::emulation::emu_dl::extract_archive(&file, &extracted).is_ok()
            && {
                let src = crate::emulation::emu_dl::normalize_root(&extracted);
                crate::emulation::emu_dl::copy_dir_contents(&src, dest, "").is_ok()
            }
    } else {
        std::fs::copy(&file, dest.join(fname)).is_ok()
    };
    ok.then_some(tag)
}

/// The source path: repo zipball → extract → copy over `dest`.
fn source_download(
    dl: &crate::emulation::emu_dl::Shared,
    repo: &str,
    slug: &str,
    stage_dir: &Path,
    dest: &Path,
) -> Result<(), String> {
    let zip = stage_dir.join(format!("{slug}.zip"));
    crate::emulation::emu_dl::download(
        dl,
        &format!("Downloading {slug} source…"),
        &format!("https://api.github.com/repos/{repo}/zipball"),
        &zip,
    )?;

    crate::emulation::emu_dl::set(dl, "Extracting…", 0.0);
    let extracted = stage_dir.join("extracted");
    let _ = std::fs::remove_dir_all(&extracted);
    std::fs::create_dir_all(&extracted).map_err(|e| format!("Extract failed: {e}"))?;
    crate::emulation::emu_dl::extract_archive(&zip, &extracted)?;
    let src = crate::emulation::emu_dl::normalize_root(&extracted);
    std::fs::create_dir_all(dest).map_err(|e| format!("Install failed: {e}"))?;
    // Copy OVER the tree — baseroms and build output survive updates.
    crate::emulation::emu_dl::copy_dir_contents(&src, dest, "")?;
    Ok(())
}

fn open_in_file_manager(dir: &Path) {
    let _ = if cfg!(windows) {
        std::process::Command::new("explorer").arg(dir).spawn()
    } else if cfg!(target_os = "macos") {
        std::process::Command::new("open").arg(dir).spawn()
    } else {
        std::process::Command::new("xdg-open").arg(dir).spawn()
    };
}

/// Cache path for a project's box art — `Decomps/covers/<slug>.png`.
fn cover_cache(slug: &str) -> Option<PathBuf> {
    decomps_root().map(|d| d.join("covers").join(format!("{slug}.png")))
}

/// The cover worker: requests arrive per visible card, disk cache
/// first. A decomps.net `cover_url` fetches the thumb directly
/// (decode-validated); `boxart_bytes` on the search phrase is the
/// fallback when there's no direct URL or it 404s. The row's decode
/// pool owns pixels — the worker only reports whether a cover file
/// now exists so the view can `set_cover` the item.
fn cover_work(
    rx: mpsc::Receiver<(String, String, String, Option<PathBuf>)>,
    tx: mpsc::Sender<(String, bool)>,
    ctx: egui::Context,
) {
    while let Ok((slug, url, query, cache)) = rx.recv() {
        let bytes = if cache.as_ref().is_some_and(|f| f.is_file()) {
            None
        } else {
            (!url.is_empty())
                .then(|| crate::emulation::emu_meta::fetch_image(&url))
                .flatten()
                .or_else(|| {
                    (!query.is_empty())
                        .then(|| crate::emulation::emu_meta::boxart_bytes(&query))
                        .flatten()
                })
        };
        let ok = cache.as_ref().is_some_and(|f| f.is_file())
            || bytes
                .map(|b| {
                    if let Some(f) = &cache {
                        if let Some(d) = f.parent() {
                            let _ = std::fs::create_dir_all(d);
                        }
                        let _ = std::fs::write(f, &b);
                    }
                    true
                })
                .unwrap_or(false);
        if tx.send((slug, ok)).is_err() {
            return;
        }
        ctx.request_repaint();
    }
}

/// Contain-fit `iw`×`ih` inside `slot` (letterboxed, centered) —
/// box art isn't a uniform aspect, so the slot never crops.
fn fit_rect(slot: Rect, iw: f32, ih: f32) -> Rect {
    if iw <= 0.0 || ih <= 0.0 {
        return slot;
    }
    let k = (slot.width() / iw).min(slot.height() / ih);
    Rect::from_center_size(slot.center(), Vec2::new(iw * k, ih * k))
}

/// Tab bar accent — the app's cyan, used for the active underline
/// and the count badges.
const TAB_ACCENT: Color32 = Color32::from_rgb(0x12, 0xC0, 0xF0);

/// One painted glyph per tab — same stroke-drawn style as the
/// transport icons: a `size`-sized box centered on `c`.
fn tab_icon(painter: &egui::Painter, c: Pos2, size: f32, t: DecompTab, col: Color32) {
    let h = size / 2.0;
    let stroke = Stroke::new((size * 0.09).max(1.2), col);
    match t {
        DecompTab::Favorites => {
            // Heart — two top circles + a diamond bottom.
            let r = size * 0.21;
            let cy = c.y - h * 0.3;
            painter.circle_filled(Pos2::new(c.x - r, cy), r, col);
            painter.circle_filled(Pos2::new(c.x + r, cy), r, col);
            painter.add(egui::Shape::convex_polygon(
                vec![
                    Pos2::new(c.x - 2.0 * r, cy + r * 0.3),
                    Pos2::new(c.x + 2.0 * r, cy + r * 0.3),
                    Pos2::new(c.x, c.y + h * 0.75),
                ],
                col,
                Stroke::NONE,
            ));
        }
        DecompTab::All => {
            // 2x2 rounded squares.
            let q = size * 0.30;
            let g = size * 0.10;
            for &(dx, dy) in &[(-1.0, -1.0), (1.0, -1.0), (-1.0, 1.0), (1.0, 1.0)] {
                painter.rect_filled(
                    Rect::from_center_size(
                        Pos2::new(c.x + dx * (q + g) / 2.0, c.y + dy * (q + g) / 2.0),
                        Vec2::splat(q),
                    ),
                    CornerRadius::same((size * 0.07).round() as u8),
                    col,
                );
            }
        }
        DecompTab::Kind(Kind::Decomp) => {
            // </> code brackets.
            for sx in [-1.0f32, 1.0] {
                painter.add(egui::Shape::line(
                    vec![
                        Pos2::new(c.x + sx * h * 0.15, c.y - h * 0.55),
                        Pos2::new(c.x + sx * h * 0.75, c.y),
                        Pos2::new(c.x + sx * h * 0.15, c.y + h * 0.55),
                    ],
                    stroke,
                ));
            }
            painter.add(egui::Shape::line(
                vec![
                    Pos2::new(c.x + h * 0.14, c.y - h * 0.75),
                    Pos2::new(c.x - h * 0.14, c.y + h * 0.75),
                ],
                stroke,
            ));
        }
        DecompTab::Kind(Kind::Recomp) => {
            // Circular arrow — 3/4 arc + arrowhead at its end.
            let r = h * 0.62;
            let a0 = -2.2f32;
            let sweep = 4.6f32;
            let pts: Vec<Pos2> = (0..=18)
                .map(|i| {
                    let a = a0 + i as f32 / 18.0 * sweep;
                    Pos2::new(c.x + r * a.cos(), c.y + r * a.sin())
                })
                .collect();
            painter.add(egui::Shape::line(pts, stroke));
            let ae = a0 + sweep;
            let tip = Pos2::new(c.x + r * ae.cos(), c.y + r * ae.sin());
            let tan = Vec2::new(-ae.sin(), ae.cos());
            let nrm = Vec2::new(ae.cos(), ae.sin());
            painter.add(egui::Shape::line(
                vec![
                    tip - tan * h * 0.36 + nrm * h * 0.26,
                    tip,
                    tip - tan * h * 0.36 - nrm * h * 0.26,
                ],
                stroke,
            ));
        }
        DecompTab::Kind(Kind::Disasm) => {
            // Listing rows — leading dash + bar, staggered.
            for i in 0..3 {
                let y = c.y - h * 0.5 + i as f32 * h * 0.5;
                let end = c.x + h * (0.7 - (i % 2) as f32 * 0.28);
                painter.line_segment(
                    [Pos2::new(c.x - h * 0.75, y), Pos2::new(c.x - h * 0.45, y)],
                    stroke,
                );
                painter.line_segment(
                    [Pos2::new(c.x - h * 0.15, y), Pos2::new(end, y)],
                    stroke,
                );
            }
        }
        DecompTab::Kind(Kind::Port) => {
            // ⇄ — two opposing arrows.
            painter.line_segment(
                [Pos2::new(c.x - h * 0.75, c.y - h * 0.32), Pos2::new(c.x + h * 0.6, c.y - h * 0.32)],
                stroke,
            );
            painter.add(egui::Shape::line(
                vec![
                    Pos2::new(c.x + h * 0.3, c.y - h * 0.6),
                    Pos2::new(c.x + h * 0.6, c.y - h * 0.32),
                    Pos2::new(c.x + h * 0.3, c.y - h * 0.04),
                ],
                stroke,
            ));
            painter.line_segment(
                [Pos2::new(c.x + h * 0.75, c.y + h * 0.32), Pos2::new(c.x - h * 0.6, c.y + h * 0.32)],
                stroke,
            );
            painter.add(egui::Shape::line(
                vec![
                    Pos2::new(c.x - h * 0.3, c.y + h * 0.04),
                    Pos2::new(c.x - h * 0.6, c.y + h * 0.32),
                    Pos2::new(c.x - h * 0.3, c.y + h * 0.6),
                ],
                stroke,
            ));
        }
        DecompTab::Kind(Kind::Reimpl) => {
            // Rebuilt engine — outer frame + filled inner block.
            painter.rect_stroke(
                Rect::from_center_size(c, Vec2::splat(h * 1.2)),
                CornerRadius::same((size * 0.08).round() as u8),
                stroke,
                StrokeKind::Inside,
            );
            painter.rect_filled(
                Rect::from_center_size(c, Vec2::splat(h * 0.55)),
                CornerRadius::same((size * 0.06).round() as u8),
                col,
            );
        }
        DecompTab::Kind(Kind::Mod) => {
            // Plus in a circle.
            painter.circle_stroke(c, h * 0.72, stroke);
            painter.line_segment(
                [Pos2::new(c.x - h * 0.38, c.y), Pos2::new(c.x + h * 0.38, c.y)],
                stroke,
            );
            painter.line_segment(
                [Pos2::new(c.x, c.y - h * 0.38), Pos2::new(c.x, c.y + h * 0.38)],
                stroke,
            );
        }
        DecompTab::Kind(Kind::Tool) => {
            // Gear — ring + 6 spokes + hub.
            painter.circle_stroke(c, h * 0.44, stroke);
            for i in 0..6 {
                let a = Vec2::angled(i as f32 * std::f32::consts::TAU / 6.0);
                painter.line_segment([c + a * h * 0.44, c + a * h * 0.72], stroke);
            }
            painter.circle_filled(c, h * 0.14, col);
        }
    }
}

/// Plural tab label per kind.
fn tab_label(kind: Kind) -> &'static str {
    match kind {
        Kind::Decomp => "Decomps",
        Kind::Recomp => "Recomps",
        Kind::Disasm => "Disassemblies",
        Kind::Port => "Ports",
        Kind::Reimpl => "Reimplementations",
        Kind::Mod => "Mods",
        Kind::Tool => "Tools",
    }
}

/// The Re/Decompilation view: kind tabs + the shared item list over
/// black with the AES bottom band — same geometry as the emulation
/// view, and the list itself IS the emulation/music `Carousel`.
pub fn view(
    ui: &mut egui::Ui,
    content: Rect,
    alpha: f32,
    interactive: bool,
    view: &mut DecompView,
    emu_cfg: &mut settings::Emulation,
    cfg: &settings::Carousel,
    s: f32,
) {
    view.pump(ui.ctx());

    let band_h = crate::TRANSPORT_BAND_H * s;
    let band = Rect::from_min_max(
        Pos2::new(content.min.x, content.max.y - band_h),
        content.max,
    );
    let upper = Rect::from_min_max(content.min, Pos2::new(content.max.x, band.min.y));
    let painter = ui.painter().clone();

    painter.rect_filled(upper, 0.0, crate::GRID_BG.gamma_multiply(alpha));

    // --- Capture session housekeeping (the emulation view's form) --
    // The spawn worker hands the session over; the game lands on the
    // capture layer — the presentation fades in over the grid.
    if let Some(rx) = &view.launch_rx {
        match rx.try_recv() {
            Ok(Ok(s)) => {
                // Fresh capture — the old ring/seqs belong to the
                // dead session.
                view.gpu_cap = None;
                view.gpu_failed_gen = 0;
                view.gpu_err = None;
                view.slot_seq = 0;
                view.frame_seq = 0;
                view.session = Some(s);
                view.launch_rx = None;
                view.notice = None;
                view.viewport_dismissed = false;
            }
            Ok(Err(e)) => {
                xenia::session_log(&format!("decomp launch failed: {e}"));
                view.notice = Some(e);
                view.launch_rx = None;
                view.session_dir = None;
            }
            Err(mpsc::TryRecvError::Empty) => ui.ctx().request_repaint(),
            Err(mpsc::TryRecvError::Disconnected) => {
                xenia::session_log("decomp launch worker died before producing a session");
                view.notice = Some("Launch failed (worker died — see session.log)".into());
                view.launch_rx = None;
                view.session_dir = None;
            }
        }
    }
    // Session teardown once the game reports exit — the last
    // captured frame stays mounted so the layer can fade out over
    // the grid instead of snapping away.
    if view.session.as_mut().is_some_and(|s| s.finished()) {
        // Reap off-UI — Session::drop kills+waits the child; a game
        // still finishing its own teardown would otherwise stall
        // this frame.
        if let Some(s) = view.session.take() {
            std::thread::spawn(move || drop(s));
        }
        view.session_dir = None;
        view.stop_pending = false;
        view.viewport_dismissed = false;
        view.game_fs = false;
        view.input_tun = false;
        // An uninstall requested for this game re-arms now that its
        // install dir is free — BEFORE a queued Play can re-park a
        // session on it for another stretch.
        view.settle_uninstall();
        // The queued Play fires only once the replaced session is
        // fully reaped (TryLaunchPendingEmulatorRequest).
        if let Some((dir, name, exe)) = view.pending_launch.take() {
            view.launch(&dir, name, exe);
        }
    }
    // A stopped/canceled/failed launch frees the install dir the
    // same way teardown does — the armed uninstall surfaces now.
    view.settle_uninstall();
    // Uninstall worker — completion refreshes the stamp cache and
    // surfaces the result as the status notice (UI never blocked:
    // remove_dir_all ran on the thread).
    if let Some(rx) = &view.uninstall_rx {
        match rx.try_recv() {
            Ok((slug, res)) => {
                view.uninstall_rx = None;
                view.uninstalling.remove(&slug);
                view.refresh_installed();
                view.notice = Some(match res {
                    Ok(()) => format!("Uninstalled {slug}"),
                    Err(e) => format!("Uninstall failed: {e}"),
                });
            }
            Err(mpsc::TryRecvError::Empty) => {}
            Err(mpsc::TryRecvError::Disconnected) => {
                view.uninstall_rx = None;
                view.uninstalling.clear();
            }
        }
    }
    // A confirmed close during an in-flight launch cleared the rx
    // (stop_session) — the queued game fires now that nothing is
    // running or starting. A canceled prompt leaves the session
    // (or its launch) alive, which blocks this arm.
    if view.session.is_none() && view.launch_rx.is_none() {
        if let Some((dir, name, exe)) = view.pending_launch.take() {
            view.launch(&dir, name, exe);
        }
    }

    // The view's render options — a fixed "DECOMP" slot in the same
    // per-section `cfg.render` map the emulation view uses (loaded
    // once; the settings panel edits the live copy afterwards).
    if !view.render_loaded {
        view.render_loaded = true;
        view.render = emu_cfg
            .render
            .get("DECOMP")
            .cloned()
            .unwrap_or_default();
    }
    // Favorites + per-slug exe choices hydrate once the same way —
    // DecompView::new runs before cfg is in scope, and the
    // view-owned copies are what every play/menu path reads.
    if !view.persisted_loaded {
        view.persisted_loaded = true;
        view.favorites = emu_cfg.decomp_favorites.iter().cloned().collect();
        view.bins = emu_cfg.decomp_bins.clone();
    }
    // Write-through — a favorite toggle or a picker save lands in
    // cfg and flags the save like the layout/render writes do.
    if view.favorites_dirty {
        view.favorites_dirty = false;
        emu_cfg.decomp_favorites = view.favorites.iter().cloned().collect();
        view.settings_dirty = true;
    }
    if view.bins_dirty {
        view.bins_dirty = false;
        emu_cfg.decomp_bins = view.bins.clone();
        view.settings_dirty = true;
    }
    // Live render options → the capture thread's swizzle reads these
    // atomics each frame, so panel edits land on the very next
    // captured frame (same push the emulation view does).
    if let Some(session) = &view.session {
        use std::sync::atomic::Ordering::Relaxed;
        let r = session.render();
        r.brightness.store(view.render.brightness.to_bits(), Relaxed);
        r.saturation.store(view.render.saturation.to_bits(), Relaxed);
        let [tr, tg, tb] = view.render.tint;
        r.tint
            .store((tr as u32) << 16 | (tg as u32) << 8 | tb as u32, Relaxed);
    }
    // Write-through — the DECOMP slot persists like the per-section
    // SectionSettings do.
    if view.render_dirty {
        view.render_dirty = false;
        emu_cfg.render.insert("DECOMP".into(), view.render.clone());
        emu_cfg.stats = Some(view.render.stats());
        view.settings_dirty = true;
    } else if let Some(st) = emu_cfg.stats {
        // Changed in the emulation view: the overlay options are app-wide.
        view.render.apply_stats(&st);
    }
    // DisableVSync — the presentation is repaint-driven, so the
    // equivalent is a continuous repaint while the capture shows:
    // frames present at display rate regardless of arrival timing.
    if view.render.disable_vsync && view.session.is_some() && !view.viewport_dismissed {
        ui.ctx().request_repaint();
    }

    // SelectedCaptureAspectRatio is display-side only — the saved
    // aspect_key folds into frame_dest_uv's dest/crop each draw; the
    // game window is never resized (same hidden-renderer-dies
    // failure as the emulation view's old resize path).
    // The opaque capture layer fades in/out over the grid — 0.3s,
    // same duration as the emulation view.
    let cap_target = view.session.is_some() && !view.viewport_dismissed;
    let dt = ui.ctx().input(|i| i.stable_dt).min(0.1);
    let before = view.cap_t;
    view.cap_t = (view.cap_t + if cap_target { dt / 0.3 } else { -dt / 0.3 }).clamp(0.0, 1.0);
    let cap_a = crate::ease_in_out_cubic(view.cap_t);
    if view.cap_t > 0.0 || view.cap_t != before {
        ui.ctx().request_repaint();
    } else if view.session.is_some() {
        // Hidden session — only poll occasionally for exit.
        ui.ctx()
            .request_repaint_after(std::time::Duration::from_millis(250));
    }
    if view.session.is_none() && view.cap_t <= 0.0 {
        view.frame_tex = None;
        view.gpu_cap = None;
        view.frame_seq = 0;
        view.slot_seq = 0;
        view.frame_buf = Vec::new();
    }

    // Game-fullscreen rides on the app's real fullscreen window mode
    // (same contract as the emulation view): entering sends
    // Fullscreen(true), leaving restores the previous
    // windowed/maximized state — but only when we drove it.
    let (win_fs, win_max) = ui.ctx().input(|i| {
        (
            i.viewport().fullscreen.unwrap_or(false),
            i.viewport().maximized.unwrap_or(false),
        )
    });
    if view.game_fs && !win_fs && !view.fs_drove {
        view.fs_drove = true;
        view.fs_seen = false;
        view.fs_prev_max = win_max;
        // set_fullscreen pairs Fullscreen with Decorations(false) —
        // the bare command leaves winit's 1px shadow inset.
        crate::set_fullscreen(ui.ctx(), true);
    }
    if view.fs_drove && win_fs {
        view.fs_seen = true;
    }
    if view.fs_drove && view.fs_seen && !win_fs {
        view.fs_drove = false;
        view.fs_seen = false;
        view.game_fs = false;
    }
    if !view.game_fs && view.fs_drove && win_fs {
        view.fs_drove = false;
        view.fs_seen = false;
        crate::set_fullscreen(ui.ctx(), false);
        ui.ctx()
            .send_viewport_cmd(egui::ViewportCommand::Maximized(view.fs_prev_max));
    }
    let fs = view.game_fs && win_fs && view.session.is_some() && !view.viewport_dismissed;
    let pres_target = if fs { content } else { upper };
    // Presentation motion: the rect follows its target 1:1; a
    // fullscreen flip engages a fixed 0.45s cubic tween (same
    // profile the emulation view uses).
    {
        if !view.pres_anim.is_finite() {
            view.pres_anim = pres_target;
            view.pres_fs = fs;
            view.pres_t = 1.0;
        }
        if fs != view.pres_fs {
            view.pres_fs = fs;
            view.pres_from = view.pres_anim;
            view.pres_t = 0.0;
        }
        if view.pres_t < 1.0 {
            view.pres_t = (view.pres_t + dt / 0.45).min(1.0);
            let e = crate::ease_in_out_cubic(view.pres_t);
            view.pres_anim = if view.pres_t < 1.0 {
                crate::emulation::lerp_rect(view.pres_from, pres_target, e)
            } else {
                pres_target
            };
            ui.ctx().request_repaint();
        } else {
            view.pres_anim = pres_target;
        }
    }
    let pres_rect = view.pres_anim;
    // Hide the OS cursor while the game owns the screen — except
    // while the input tunnel needs a pointer to aim with.
    let want_hidden = fs && !view.input_tun;
    if want_hidden != view.cursor_hidden {
        view.cursor_hidden = want_hidden;
        ui.ctx()
            .send_viewport_cmd(egui::ViewportCommand::CursorVisible(!want_hidden));
    }
    // The grid/pane stay mounted under the capture layer — painted
    // only while the layer is translucent, interactive only once
    // it's mostly faded out.
    let covered = cap_a >= 0.999;
    let content_interactive = interactive && cap_a < 0.5;
    // In game-fullscreen the chrome (band, search, tabs) is not
    // painted at all.
    let chrome_hidden = fs && cap_a > 0.5;
    // A pill left open when Play fired would keep eating keys under
    // the capture layer — close it as the layer takes over.
    if covered && view.search.is_open() {
        view.search.close(ui.ctx());
    }

    // --- Kind tabs — icon pill bar ---------------------------------
    // iOS-style: a floating rounded bar of icon slots, the active tab
    // raised with an accent underline, counts as notification badges
    // on each icon. Labels ride as tooltips.
    let counts = view.kind_counts();
    let mut set_tab: Option<DecompTab> = None;
    // "Favorites" leads the row — its count is catalog entries the
    // slug set covers (stale slugs don't pad it).
    let fav_n = view
        .entries
        .iter()
        .filter(|e| view.favorites.contains(&e.slug))
        .count();
    let tabs: Vec<(DecompTab, String, usize)> = [
        (DecompTab::Favorites, "Favorites".to_string(), fav_n),
        (DecompTab::All, "All".to_string(), view.entries.len()),
    ]
    .into_iter()
    .chain(Kind::CHIPS.iter().filter_map(|k| {
        counts
            .get(k)
            .map(|&n| (DecompTab::Kind(*k), tab_label(*k).to_string(), n))
    }))
    .collect();
    // The interact id needs a stable per-tab key — the kind label
    // for kind tabs, a fixed tag for the two fixed tabs.
    let tab_id = |t: DecompTab| match t {
        DecompTab::Favorites => "favorites".to_string(),
        DecompTab::All => "all".to_string(),
        DecompTab::Kind(k) => k.label().to_string(),
    };
    let pill_h = 56.0 * s;
    let slot_w = 64.0 * s;
    let pill_w = tabs.len() as f32 * slot_w + 16.0 * s;
    // Left-anchored pill, clear of the view's own padding.
    let pill = Rect::from_min_size(
        Pos2::new(upper.min.x + 20.0 * s, upper.min.y + 24.0 * s),
        Vec2::new(pill_w, pill_h),
    );
    let tabs_bottom = pill.max.y;
    if !covered {
        painter.rect(
            pill,
            CornerRadius::same((pill_h / 2.0).round() as u8),
            Color32::from_black_alpha(0x55).gamma_multiply(alpha),
            Stroke::new(1.0, Color32::from_white_alpha(0x10).gamma_multiply(alpha)),
            egui::StrokeKind::Inside,
        );
        for (i, (this, label, n)) in tabs.iter().enumerate() {
            let slot = Rect::from_min_size(
                Pos2::new(pill.min.x + 8.0 * s + i as f32 * slot_w, pill.min.y),
                Vec2::new(slot_w, pill_h),
            );
            let resp = if content_interactive {
                ui.interact(slot, ui.scope_id().with(("decomp-tab", tab_id(*this))), Sense::click())
            } else {
                ui.interact(slot, ui.scope_id().with(("decomp-tab", tab_id(*this))), Sense::hover())
            };
            let active = view.tab == *this;
            if active {
                // Raised rounded square behind the icon + accent bar
                // under it — the image's selected-tab treatment.
                let sq = Rect::from_center_size(
                    Pos2::new(slot.center().x, slot.center().y - 2.0 * s),
                    Vec2::splat(42.0 * s),
                );
                painter.rect_filled(
                    sq,
                    CornerRadius::same((12.0 * s).round() as u8),
                    Color32::from_white_alpha(0x14).gamma_multiply(alpha),
                );
                painter.rect_filled(
                    Rect::from_center_size(
                        Pos2::new(slot.center().x, pill.max.y - 8.0 * s),
                        Vec2::new(24.0 * s, 4.0 * s),
                    ),
                    CornerRadius::same((2.0 * s).round() as u8),
                    TAB_ACCENT.gamma_multiply(alpha),
                );
            }
            let col = if active {
                Color32::WHITE
            } else if resp.hovered() {
                Color32::from_gray(210)
            } else {
                Color32::from_gray(150)
            };
            tab_icon(
                &painter,
                Pos2::new(slot.center().x, slot.center().y - 2.0 * s),
                28.0 * s,
                *this,
                col.gamma_multiply(alpha),
            );
            if resp.hovered() {
                ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
            }
            if resp.clicked() {
                set_tab = Some(*this);
            }
            let _ = resp.on_hover_text(format!("{label} ({n})"));
        }
        if let Some(t) = set_tab {
            view.set_tab(t);
        }
    } else {
        // Chrome hidden (fullscreen capture) — the list reclaims the top.
    }

    // --- The shared item list ---------------------------------------
    // The exact widget the music and emulation views drive — the
    // perspective carousel and both card grids with their scroll
    // physics, scrollbar, marquee and context menus. The info pane
    // docks below and follows the focused card.
    let pane_h = 360.0 * s;
    let pane = Rect::from_min_max(
        Pos2::new(upper.min.x, upper.max.y - pane_h),
        upper.max,
    );
    let grid = Rect::from_min_max(
        Pos2::new(upper.min.x, tabs_bottom + 10.0 * s),
        Pos2::new(upper.max.x, pane.min.y - 4.0 * s),
    );

    // --- Filter drawer (EQ-style damped reveal) -------------------
    // The shelf is anchored at the footer separator — its top edge
    // lifts up over the info pane, which keeps its layout behind
    // the drawer, same as the audio view's EQ drawer.
    let filter_t = {
        let id = ui.scope_id().with("decomp-filter-drawer");
        let mut t = ui
            .ctx()
            .data_mut(|d| d.get_temp::<f32>(id))
            .unwrap_or(0.0);
        let target = if view.filter_open { 1.0 } else { 0.0 };
        let dt = ui.ctx().input(|i| i.stable_dt).min(0.1);
        t += (target - t) * (1.0 - (-dt * 8.0).exp());
        if (target - t).abs() < 0.0015 {
            t = target;
        }
        ui.ctx().data_mut(|d| d.insert_temp(id, t));
        if t != target {
            ui.ctx().request_repaint();
        }
        t
    };
    // Never smaller than the pane — the open drawer covers the whole
    // selected-entry area, extending over the list only when the
    // options need more room.
    let drawer_full = filter_drawer_height(&painter, view, upper.width(), upper.height(), s)
        .max(pane.height())
        .min(upper.height());
    let drawer = Rect::from_min_max(
        Pos2::new(upper.min.x, upper.max.y - drawer_full * filter_t),
        upper.max,
    );

    // Lazy cover fetches — the list reports which items are on
    // screen; the worker caches bytes to disk and `set_cover` swaps
    // the source into the row's decode pool when one lands.
    for p in view.cards.onscreen_paths(&view.search.text) {
        let slug = p.to_string_lossy().into_owned();
        if cover_cache(&slug).is_some_and(|c| c.is_file())
            || !view.cover_requested.insert(slug.clone())
        {
            continue;
        }
        if let Some(&ei) = view.slug_idx.get(&slug) {
            let e = &view.entries[ei];
            let _ = view
                .cover_req_tx
                .send((slug, e.cover_url.clone(), e.cover_q.clone(), cover_cache(&e.slug)));
        }
    }
    // Card status markers — the widget paints the dot + the download
    // strip: green installed, amber update, blue while downloading.
    {
        let installed = &view.installed;
        let remote = &view.remote;
        let dls = &view.downloads;
        view.cards.update_markers(&move |p| {
            let slug = p.to_string_lossy();
            if let Some(dl) = dls.get(slug.as_ref()) {
                let g = dl.lock().unwrap_or_else(|e| e.into_inner());
                return (
                    Some(Color32::from_rgb(70, 130, 200)),
                    Some(g.frac.clamp(0.0, 1.0)),
                );
            }
            let stamp = installed.get(slug.as_ref()).and_then(|s| s.as_deref());
            match card_action(stamp, remote.get(slug.as_ref())) {
                Action::Update => (Some(Color32::from_rgb(255, 190, 90)), None),
                Action::Open => (Some(Color32::from_rgb(120, 220, 120)), None),
                Action::Install => (None, None),
            }
        });
    }

    let mode = match emu_cfg.decomp_layout_mode.min(2) {
        1 => Mode::VerticalGrid,
        2 => Mode::HorizontalGrid,
        _ => Mode::Carousel,
    };
    // The focused card wears the pulsing selection ring and feeds
    // the info pane — the same item the overlay labels describe.
    let focused = view.cards.focused_path(&view.search.text);
    // The card menu's "Uninstall" shows only on installed slugs —
    // the stamp cache is already fresh enough for menu state.
    view.cards.decomp_installed = view
        .installed
        .iter()
        .filter(|(_, s)| s.is_some())
        .map(|(slug, _)| PathBuf::from(slug))
        .collect();
    // "Remove from Favorites" vs "Add to" + the "Choose executables"
    // gate ride the same per-frame menu-state refresh.
    view.cards.decomp_favorites = view
        .favorites
        .iter()
        .map(PathBuf::from)
        .collect();
    view.cards.decomp_multiexe = view
        .installed_exes
        .iter()
        .filter(|(_, exes)| exes.len() > 1)
        .map(|(slug, _)| PathBuf::from(slug))
        .collect();
    // An opaque capture layer owns `upper` — skip the list draw and
    // its input entirely (it still runs underneath via `cap_t`'s
    // fade, same as the emulation view).
    let action = if !covered {
        view.cards.ui(
            ui,
            grid,
            grid,
            &mut view.row,
            focused.as_deref(),
            false,
            &view.search.text,
            cfg,
            mode,
            alpha,
            content_interactive,
            false,
            s,
        )
    } else {
        carousel::Action::None
    };
    match action {
        // Double-click / "Play" and "Install / Update" both resolve
        // to the entry's card action — Install→download, Update→
        // download, Open→launch.
        carousel::Action::Play(p) | carousel::Action::Download(p) => {
            view.activate_slug(&p.to_string_lossy());
        }
        carousel::Action::OpenFolder(p) => {
            if let Some(dir) = install_dir(&p.to_string_lossy()) {
                open_in_file_manager(&dir);
            }
        }
        carousel::Action::Uninstall(p) => {
            let slug = p.to_string_lossy().into_owned();
            if let Some(&i) = view.slug_idx.get(&slug) {
                let e = view.entries[i].clone();
                view.request_uninstall(&e);
            }
        }
        carousel::Action::Favorite(p) => {
            view.toggle_favorite(&p.to_string_lossy());
        }
        carousel::Action::ChooseExe(p) => {
            let slug = p.to_string_lossy().into_owned();
            if let Some(&i) = view.slug_idx.get(&slug) {
                let e = view.entries[i].clone();
                if let Some(dir) = install_dir(&slug) {
                    let exes = view
                        .installed_exes
                        .get(&slug)
                        .cloned()
                        .filter(|v| !v.is_empty())
                        .unwrap_or_else(|| find_exes(&dir));
                    if !exes.is_empty() {
                        view.open_exe_picker(&e, &dir, exes, PickerMode::SaveOnly);
                    }
                }
            }
        }
        // The catalog menu's "Refresh catalog" reuses the ROM menu's
        // "Scan Folder" slot.
        carousel::Action::ScanFolder => view.check_updates(ui.ctx()),
        _ => {}
    }
    if view.catalog_loading && view.entries.is_empty() {
        painter.text(
            grid.center(),
            Align2::CENTER_CENTER,
            "Loading catalog…",
            FontId::proportional(15.0 * s),
            Color32::from_gray(180).gamma_multiply(alpha),
        );
    }

    // --- Selected-entry info pane (always docked at the bottom) ------
    if !covered {
        let sel_idx = focused
            .as_deref()
            .and_then(|p| view.slug_idx.get(&*p.to_string_lossy()).copied());
        info_pane(ui, pane, view, sel_idx, alpha, content_interactive, s);

        // The drawer paints last, over the pane — it slides up from the
        // footer separator and covers whatever sits behind it.
        if filter_t > 0.001 {
            painter.rect_filled(drawer, 0.0, Color32::BLACK.gamma_multiply(alpha));
            painter.hline(
                drawer.min.x..=drawer.max.x,
                drawer.min.y,
                Stroke::new(
                    s.max(1.0),
                    Color32::from_white_alpha((51.0 * alpha) as u8),
                ),
            );
            filter_drawer(ui, &painter, drawer, drawer_full, view, alpha, content_interactive, s);
        }

        // The item search pill — docked in the top-right corner with a
        // small top/right margin so the cards never slide under it.
        // Same top margin as the tab bar — the two align on one row.
        if !chrome_hidden {
            view.search.ui(
                ui,
                content.max.x - 18.0 * s,
                upper.min.y + 24.0 * s,
                "Search",
                true,
                false,
                alpha,
                content_interactive,
                s,
            );
        }
    }

    // --- Capture layer ---------------------------------------------
    // The same presentation the emulation view uses: an opaque black
    // backing fading in over the grid, the newest WGC frame inside
    // (aspect-fit with the near-fill crop glide), a centered status
    // line until the first frame lands. In game-fullscreen the rect
    // glides from `upper` to `content`.
    if view.cap_t > 0.0 {
        draw_capture(ui, &painter, pres_rect, pres_target, view, alpha * cap_a, s);
    }
    // The input tunnel — while it owns the session, pointer/key
    // events inside the frame rect PostMessage to the hidden game
    // window so its own UI is reachable. Esc releases it (the global
    // chain runs after — the forward loop never sends Escape).
    crate::emulation::tunnel_input(
        ui,
        view.session.as_ref(),
        crate::emulation::TunIo {
            on: &mut view.input_tun,
            map: view.tun_map,
            frame: view
                .frame_tex
                .as_ref()
                .map(|t| (t.size()[0] as f64, t.size()[1] as f64)),
            buttons: &mut view.tun_buttons,
            mods: &mut view.tun_mods,
            sent: &mut view.tun_sent,
            dbg: &mut view.tun_dbg,
        },
        interactive && cap_a > 0.5,
    );
    // Click/double-click/context gestures ride the capture rect — a
    // double-click toggles game-fullscreen, the right-click menu
    // mirrors the band's session controls (same shape as the
    // emulation view's capture gestures).
    if view.session.is_some() && cap_a > 0.5 {
        let cap =
            ui.interact(pres_rect, ui.scope_id().with("decomp-capture"), Sense::click());
        if cap.double_clicked() && !view.input_tun {
            view.toggle_fullscreen();
        }
        let mut close_game = false;
        cap.context_menu(|ui| {
            if ui
                .button(if view.game_fs {
                    "Exit Fullscreen"
                } else {
                    "Fullscreen"
                })
                .clicked()
            {
                view.toggle_fullscreen();
                ui.close();
            }
            // SetCaptureAspectRatio — resizes the game window so the
            // capture's native aspect changes; saved to the DECOMP
            // render slot like the per-section emu one.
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
                        .selectable_label(view.render.aspect_key == key, label)
                        .clicked()
                    {
                        if view.render.aspect_key != key {
                            view.render.aspect_key = key.to_string();
                            view.render_dirty = true;
                        }
                        ui.close();
                    }
                }
            });
            // The capture shader, switchable while playing (saved to
            // the DECOMP render slot like the panel's Shader list).
            if crate::emulation::shader_menu(ui, view.cap_shader.as_ref(), &mut view.render.shader) {
                view.render_dirty = true;
            }
            if ui.button("Close Game").clicked() {
                close_game = true;
                ui.close();
            }
        });
        if close_game {
            view.request_close();
        }
    }

    // --- Capture render-options panel (the settings overlay) ------
    // Same RenderOptionsOverlay the emulation view shows — slides in
    // from the right over the item area; band + pane chrome stay.
    if !chrome_hidden {
        let item_area = Rect::from_min_max(content.min, Pos2::new(content.max.x, band.min.y));
        if crate::emulation::render_panel(
            ui,
            &mut view.render_open,
            &mut view.render,
            view.session.is_some(),
            view.cap_shader.as_ref(),
            false,
            item_area,
            alpha,
            interactive,
            s,
        ) {
            view.render_dirty = true;
        }
    }

    // --- Bottom band -----------------------------------------------
    if !chrome_hidden {
    painter.rect_filled(
        band,
        0.0,
        Color32::from_black_alpha((230.0 * alpha) as u8),
    );
    painter.rect_filled(
        band,
        0.0,
        Color32::from_black_alpha((230.0 * alpha) as u8),
    );
    let line = Stroke::new(s.max(1.0), Color32::from_white_alpha((51.0 * alpha) as u8));
    painter.hline(content.min.x..=content.max.x, band.min.y, line);
    let cy = band.center().y;
    painter.text(
        Pos2::new(band.min.x + 40.0 * s, cy - 12.0 * s),
        Align2::LEFT_CENTER,
        "RE/DECOMPILATION",
        FontId::proportional(16.0 * s),
        Color32::WHITE.gamma_multiply(alpha),
    );
    let installed = view.installed.values().flatten().count();
    let updates = view
        .entries
        .iter()
        .filter(|e| {
            card_action(
                view.installed.get(&e.slug).and_then(|s| s.as_deref()),
                view.remote.get(&e.slug),
            ) == Action::Update
        })
        .count();
    let sub = view
        .notice
        .clone()
        .unwrap_or_else(|| {
            format!(
                "{} of {} projects · {} installed{}{}",
                view.shown_count(),
                view.entries.len(),
                installed,
                if updates > 0 {
                    format!(" · {updates} update{}", if updates == 1 { "" } else { "s" })
                } else {
                    String::new()
                },
                if view.catalog_loading {
                    " · fetching catalog…"
                } else if view.check_running {
                    " · checking…"
                } else {
                    ""
                },
            )
        });
    painter.text(
        Pos2::new(band.min.x + 40.0 * s, cy + 14.0 * s),
        Align2::LEFT_CENTER,
        crate::ellipsize(&painter, &sub, &FontId::proportional(12.0 * s), band.width() * 0.6),
        FontId::proportional(12.0 * s),
        Color32::from_gray(150).gamma_multiply(alpha),
    );

    // Right cluster: the filter-drawer toggle left of the layout
    // icon — a funnel, lit while the drawer is open or a platform/
    // status filter is narrowing the list.
    let frect = Rect::from_center_size(
        Pos2::new(band.max.x - 110.0 * s, cy),
        Vec2::splat(60.0 * s),
    );
    // List controls — dead while the capture owns the screen (the
    // session controls stay live; they're the escape hatch).
    let fr = if content_interactive {
        ui.interact(frect, ui.scope_id().with("decomp-filter"), Sense::click())
    } else {
        ui.interact(frect, ui.scope_id().with("decomp-filter"), Sense::hover())
    }
    .on_hover_text("Filters — platform, status, sort");
    if fr.hovered() {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }
    crate::transport::icon_filter(
        &painter,
        frect.shrink(10.0 * s),
        view.filter_open || view.filters_active(),
        alpha,
    );
    if fr.clicked() {
        view.filter_open = !view.filter_open;
    }

    // Right cluster: the card-layout toggle — the same 60px icon
    // slot and glyph the music band uses for its view modes. It
    // persists Emulation.DecompLayoutMode — independent of the
    // emulation view's own CoverLayoutMode.
    let trect = Rect::from_center_size(Pos2::new(band.max.x - 50.0 * s, cy), Vec2::splat(60.0 * s));
    let tr = if content_interactive {
        ui.interact(trect, ui.scope_id().with("decomp-layout"), Sense::click())
    } else {
        ui.interact(trect, ui.scope_id().with("decomp-layout"), Sense::hover())
    }
    .on_hover_text(match emu_cfg.decomp_layout_mode.min(2) {
        0 => "Carousel — click for the vertical card grid",
        1 => "Vertical cards — click for horizontal rows",
        _ => "Horizontal cards — click for the carousel strip",
    });
    if tr.hovered() {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }
    crate::transport::icon_layout(
        &painter,
        trect.shrink(10.0 * s),
        emu_cfg.decomp_layout_mode.min(2),
        alpha,
    );
    if tr.clicked() {
        emu_cfg.decomp_layout_mode = (emu_cfg.decomp_layout_mode.min(2) + 1) % 3;
        view.settings_dirty = true;
    }

    // Session controls — Lacrima's IsEmulatorRunning set, same form
    // as the emulation band's center cluster: the ⇄ list/capture
    // switch left of the pause zone, pause/play (process suspend/
    // resume) dead-center, the input tunnel right — 110px pitch with
    // the 80px pause slot. The power glyph stays in the right
    // cluster next to the filter icon (close-confirm via the
    // caller's prompt).
    let mut toggle_viewport = false;
    let mut toggle_pause = false;
    let mut toggle_tun = false;
    let mut close_game = false;
    if let Some(session) = &view.session {
        let pc = band.center();

        let vp = Rect::from_center_size(
            Pos2::new(pc.x - 110.0 * s, cy),
            Vec2::splat(60.0 * s),
        );
        let r = if interactive {
            ui.interact(vp, ui.scope_id().with("decomp-viewport"), Sense::click())
        } else {
            ui.interact(vp, ui.scope_id().with("decomp-viewport"), Sense::hover())
        }
        .on_hover_text(if view.viewport_dismissed {
            "Back to Game"
        } else {
            "Switch to List"
        });
        toggle_viewport = r.clicked();
        if r.hovered() {
            ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
        }
        crate::transport::icon_viewport(&painter, vp, !view.viewport_dismissed, alpha);

        let pp = Rect::from_center_size(pc, Vec2::splat(80.0 * s));
        let r = if interactive {
            ui.interact(pp, ui.scope_id().with("decomp-pause"), Sense::click())
        } else {
            ui.interact(pp, ui.scope_id().with("decomp-pause"), Sense::hover())
        }
        .on_hover_text(if session.is_paused() {
            "Resume Game"
        } else {
            "Pause Game"
        });
        toggle_pause = r.clicked();
        if r.hovered() {
            ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
        }
        crate::transport::icon_play(&painter, pp, !session.is_paused(), alpha);

        // Input tunnel — while lit, clicks/keys inside the frame
        // reach the game's hidden window so its own dialogs are
        // usable in the captured stream. On Linux the same applies
        // when the session runs embedded in the nested compositor —
        // an external-window fallback owns its input itself.
        let tun_ok = if cfg!(windows) {
            true
        } else {
            session.embedded()
        };
        if tun_ok {
            let tb = Rect::from_center_size(
                Pos2::new(pc.x + 110.0 * s, cy),
                Vec2::splat(60.0 * s),
            );
            let r = if interactive {
                ui.interact(tb, ui.scope_id().with("decomp-tun"), Sense::click())
            } else {
                ui.interact(tb, ui.scope_id().with("decomp-tun"), Sense::hover())
            }
            .on_hover_text(if view.input_tun {
                "Stop Controlling Game (Esc)"
            } else {
                "Control Game — clicks and keys reach the game"
            });
            toggle_tun = r.clicked();
            if r.hovered() {
                ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
            }
            crate::transport::icon_pointer(&painter, tb, view.input_tun, alpha);
        }

        let pw = Rect::from_center_size(
            Pos2::new(band.max.x - 230.0 * s, cy),
            Vec2::splat(60.0 * s),
        );
        let r = if interactive {
            ui.interact(pw, ui.scope_id().with("decomp-close"), Sense::click())
        } else {
            ui.interact(pw, ui.scope_id().with("decomp-close"), Sense::hover())
        }
        .on_hover_text("Close Game");
        close_game = r.clicked();
        if r.hovered() {
            ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
        }
        // Same 10px inset the filter/layout glyphs get — the power
        // arc fills its canvas edge-to-edge, so an unshrunk box
        // reads oversized next to them.
        crate::transport::icon_power(&painter, pw.shrink(10.0 * s), alpha);

        // Capture-settings toggle (Lacrima's ToggleRenderOptions) —
        // the sliders glyph between close and the filter icon,
        // same cluster order as the emulation band.
        let rb = Rect::from_center_size(
            Pos2::new(band.max.x - 170.0 * s, cy),
            Vec2::splat(60.0 * s),
        );
        let r = if interactive {
            ui.interact(rb, ui.scope_id().with("decomp-render"), Sense::click())
        } else {
            ui.interact(rb, ui.scope_id().with("decomp-render"), Sense::hover())
        }
        .on_hover_text("Capture Settings");
        if r.clicked() {
            view.render_open = !view.render_open;
        }
        if r.hovered() {
            ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
        }
        crate::transport::icon_sliders(
            &painter,
            rb.shrink(10.0 * s),
            view.render_open,
            alpha,
        );
    }
    if toggle_viewport {
        view.toggle_viewport();
    }
    if toggle_pause {
        if let Some(session) = &view.session {
            session.set_paused(!session.is_paused());
        }
    }
    if toggle_tun {
        view.toggle_input_tunnel();
    }
    if close_game {
        view.request_close();
    }
    }

    // --- Executable picker (multi-exe installs) --------------------
    // The two-combobox prompt: play exe + optional setup launcher.
    // Save writes the slug's DecompBins and proceeds per mode —
    // launch now, queue behind the running game, or just persist.
    let mut picker_out = 0u8; // 0 keep · 1 save · 2 cancel
    if let Some(pk) = view.exe_prompt.as_mut() {
        // Click-catch scrim so the list/capture underneath can't
        // take input while the modal's up.
        painter.rect_filled(content, CornerRadius::ZERO, Color32::from_black_alpha(150));
        let _ = ui.interact(content, ui.scope_id().with("decomp-pick-scrim"), Sense::click());
        let panel = Rect::from_center_size(
            content.center(),
            Vec2::new(620.0 * s, 300.0 * s),
        );
        painter.rect_filled(
            panel,
            CornerRadius::same((10.0 * s) as u8),
            Color32::from_gray(20).gamma_multiply(alpha),
        );
        painter.rect_stroke(
            panel,
            CornerRadius::same((10.0 * s) as u8),
            Stroke::new(s.max(1.0), Color32::from_gray(70).gamma_multiply(alpha)),
            StrokeKind::Inside,
        );
        painter.text(
            panel.min + Vec2::new(24.0 * s, 18.0 * s),
            Align2::LEFT_TOP,
            format!("{} — choose executables", pk.name),
            FontId::proportional(20.0 * s),
            Color32::WHITE.gamma_multiply(alpha),
        );
        // The egui widgets live in a child ui — labels, comboboxes
        // and the two buttons lay out vertically in panel order.
        let inner_rect = Rect::from_min_max(
            panel.min + Vec2::new(24.0 * s, 56.0 * s),
            panel.max - Vec2::new(24.0 * s, 20.0 * s),
        );
        let mut inner = ui.new_child(
            egui::UiBuilder::new().max_rect(inner_rect),
        );
        inner.spacing_mut().item_spacing.y = 8.0 * s;
        let rel = |p: &Path| rel_exe(&pk.dir, p);
        inner.label(
            egui::RichText::new("Play executable")
                .size(14.0 * s)
                .color(Color32::from_gray(200).gamma_multiply(alpha)),
        );
        egui::ComboBox::from_id_salt("decomp-pick-play")
            .selected_text(rel(&pk.exes[pk.play_idx]))
            .width(inner_rect.width() - 8.0 * s)
            .show_ui(&mut inner, |ui| {
                for (i, p) in pk.exes.iter().enumerate() {
                    ui.selectable_value(&mut pk.play_idx, i, rel(p));
                }
            });
        inner.add_space(6.0 * s);
        inner.label(
            egui::RichText::new("Launcher executable (optional)")
                .size(14.0 * s)
                .color(Color32::from_gray(200).gamma_multiply(alpha)),
        );
        egui::ComboBox::from_id_salt("decomp-pick-launcher")
            .selected_text(
                pk.launcher_idx
                    .map(|i| rel(&pk.exes[i]))
                    .unwrap_or_else(|| "None".to_string()),
            )
            .width(inner_rect.width() - 8.0 * s)
            .show_ui(&mut inner, |ui| {
                ui.selectable_value(&mut pk.launcher_idx, None, "None");
                for (i, p) in pk.exes.iter().enumerate() {
                    ui.selectable_value(&mut pk.launcher_idx, Some(i), rel(p));
                }
            });
        inner.add_space(12.0 * s);
        inner.horizontal(|ui| {
            if ui
                .add(egui::Button::new(
                    egui::RichText::new("Save").size(15.0 * s),
                ))
                .clicked()
            {
                picker_out = 1;
            }
            if ui
                .add(egui::Button::new(
                    egui::RichText::new("Cancel").size(15.0 * s),
                ))
                .clicked()
            {
                picker_out = 2;
            }
        });
    }
    match picker_out {
        1 => {
            if let Some(pk) = view.exe_prompt.take() {
                view.picker_apply(pk);
            }
        }
        2 => view.exe_prompt = None,
        _ => {}
    }
}


// ---- Capture presentation --------------------------------------------------

/// The capture presentation layer — the same form the emulation
/// view's `draw_session` uses: an opaque black backing (never a
/// compositor hole), the newest WGC frame aspect-fit with the
/// near-fill crop glide, and a centered status line while the game
/// window resolves. No letterbox art, pillar crop, stretch setting
/// or tunnel — decomp games render at the window's own aspect.
fn draw_capture(
    ui: &mut egui::Ui,
    painter: &egui::Painter,
    rect: Rect,
    target: Rect,
    view: &mut DecompView,
    alpha: f32,
    s: f32,
) {
    painter.rect_filled(rect, 0.0, Color32::BLACK.gamma_multiply(alpha));

    let Some(session) = &view.session else {
        view.tun_map = None;
        // Session ended — the last frame (if any) still fades out.
        // The imported GPU ring stays alive (its wgpu textures hold
        // the shared allocation) so the zero-copy path fades too.
        let (fw, fh) = if let Some(g) = &view.gpu_cap {
            (g.size[0] as usize, g.size[1] as usize)
        } else if let Some(t) = &view.frame_tex {
            (t.size()[0], t.size()[1])
        } else {
            return;
        };
        // Session gone — keep the last client crop so the fade doesn't
        // flash window chrome back for a few frames.
        let (cw, ch, cu) = view
            .client_uv
            .map(|r| {
                (
                    ((r.width() * fw as f32).max(1.0)) as usize,
                    ((r.height() * fh as f32).max(1.0)) as usize,
                    Some(r),
                )
            })
            .unwrap_or((fw, fh, None));
        let (dest, uv0) = crate::emulation::frame_dest_uv(
            rect,
            cw,
            ch,
            view.crop_t,
            view.render.stretch,
            view.fx.pillar_cur,
            crate::emulation::aspect_ratio_of(&view.render.aspect_key),
            0.0,
        );
        let uv = cu.map(|sub| crate::emulation::uv_in_frame(sub, uv0)).unwrap_or(uv0);
        let seq = view.frame_seq;
        let adjust = crate::emulation::render_adjust(&view.render);
        let cb = view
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
                view.cap_shader.as_mut().and_then(|cs| {
                    cs.callback_gpu(
                        &view.render.shader,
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
                if let Some(tex) = &view.frame_tex {
                    painter.image(tex.id(), dest, uv, Color32::WHITE.gamma_multiply(alpha));
                }
            }
        }
        return;
    };
    let status = session.status();
    let game_name = view.session_name.clone();
    // Remove-side-pillars gates the frame's bar detection (no
    // letterbox-art fill here — decomp entries have no .meta art).
    let pillar_active = view.render.remove_pillars;

    // Zero-copy import — the capture publishes a new ring generation
    // on every size change; a failed import pins the session to the
    // CPU mirror until a new generation appears. The capture side's
    // own failure (no ring at all) surfaces the same way.
    if view.gpu_err.is_none() {
        if let Some(e) = session
            .gpu_state()
            .err
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
        {
            view.gpu_err = Some(e);
        }
    }
    if view.cap_shader.is_some() {
        let share = session
            .gpu_state()
            .share
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        if let Some(share) = share {
            if view.gpu_cap.as_ref().map(|g| g.generation) != Some(share.generation)
                && view.gpu_failed_gen != share.generation
            {
                match view.cap_shader.as_mut().map(|cs| cs.import_share(&share)) {
                    Some(Ok(r)) => {
                        view.gpu_cap = Some(r);
                        view.gpu_failed_gen = 0;
                        view.gpu_err = None;
                    }
                    Some(Err(e)) => {
                        view.gpu_failed_gen = share.generation;
                        view.gpu_err = Some(e);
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
        .store(pillar_active || view.gpu_cap.is_none(), Ordering::Relaxed);

    // Pull the newest captured frame — on the zero-copy path only
    // the ring seq matters (stats + shader FrameCount); on the CPU
    // mirror the slot's pixels are swapped in and uploaded. Skipped
    // while the layer is fully faded out so a dismissed capture
    // doesn't burn uploads.
    if alpha > 0.02 {
        let gpu_live = view.gpu_cap.is_some();
        let mut new_seq: Option<u64> = None;
        // The CPU slot is consumed when the display needs its pixels
        // (mirror path) or pillarbox detection does.
        if !gpu_live || pillar_active {
            // Swap the frame into `frame_buf` — the slot gets the old
            // buffer back so the capture thread's scratch<->slot
            // ping-pong stays allocation-free.
            let mut slot = session.frames().lock().unwrap_or_else(|p| p.into_inner());
            if slot.seq != view.slot_seq
                && slot.w > 0
                && slot.h > 0
                && slot.rgba.len() == slot.w * slot.h * 4
            {
                let (w, h) = (slot.w, slot.h);
                std::mem::swap(&mut slot.rgba, &mut view.frame_buf);
                let seq = slot.seq;
                drop(slot);
                view.slot_seq = seq;
                if !gpu_live {
                    let img = egui::ColorImage {
                        size: [w, h],
                        source_size: Vec2::new(w as f32, h as f32),
                        // Opaque frames — premult == unmult.
                        pixels: bytemuck::cast_slice::<u8, egui::Color32>(&view.frame_buf)
                            .to_vec(),
                    };
                    match &mut view.frame_tex {
                        Some(tex) if tex.size() == [w, h] => {
                            tex.set(img, egui::TextureOptions::LINEAR)
                        }
                        _ => {
                            view.frame_tex = Some(crate::shared_tex::load_tex(
                                ui.ctx(),
                                "decomp-capture",
                                img,
                                egui::TextureOptions::LINEAR,
                            ));
                        }
                    }
                    // The GPU shader path samples its own texture —
                    // upload the same frame straight from the staging
                    // buffer (dedup'd by seq inside).
                    if !view.render.shader.is_empty() {
                        if let Some(cs) = &mut view.cap_shader {
                            cs.upload_frame(seq, &view.frame_buf, w as u32, h as u32);
                        }
                    }
                    new_seq = Some(seq);
                }
                // Remove-side-pillars: bar detection on the mirrored
                // pixels + the 6-stable-frame debounce (no locked
                // per-ROM crop — decomp entries have no .meta).
                if pillar_active {
                    crate::emulation::fx_pillar_detect(&mut view.fx, &view.frame_buf, w, h);
                }
            }
        }
        // Zero-copy path — the ring's signaled seq IS the frame
        // counter (and the fence value to wait on before sampling).
        if gpu_live {
            let seq = session.gpu_state().seq.load(Ordering::Acquire);
            if seq != view.frame_seq {
                new_seq = Some(seq);
            }
        }
        if let Some(seq) = new_seq {
            // Stats-overlay bookkeeping — capture fps + the rolling
            // frametime ring. The fps delta is measured on the
            // producer's `arrived` counter, which also counts frames
            // the drain skipped for a newer one.
            let a = session.gpu_state().arrived.load(Ordering::Acquire);
            let arrived = a.saturating_sub(view.fx.stats_seq).clamp(1, 64);
            view.fx.stats_seq = a;
            view.frame_seq = seq;
            crate::emulation::fx_stats_tick(&mut view.fx, arrived);
        }
    }

    // Ease the aspect-fill blend — the crop/letterbox glides instead
    // of snapping when the destination aspect crosses the ~12% fill
    // threshold (band resizes, fullscreen transitions).
    let frame_dims = if let Some(g) = &view.gpu_cap {
        Some((g.size[0] as usize, g.size[1] as usize))
    } else {
        view.frame_tex.as_ref().map(|t| (t.size()[0], t.size()[1]))
    };
    if let Some((fw, fh)) = frame_dims {
        // The pillar crop replaces the frame's aspect with the
        // measured content's — the fill decision uses the debounced
        // TARGET insets so it can't flip mid-tween (crop_t bounce).
        let eff =
            ((fw as f32 - view.fx.pillar_tgt.0 as f32 - view.fx.pillar_tgt.1 as f32).max(1.0))
                / fh as f32;
        // `want` uses the TARGET aspect, not the animating rect's —
        // otherwise it flips as the easing aspect sweeps through the
        // fill band mid-transition and crop_t reverses.
        let dst = target.width() / target.height();
        let want = match view.render.stretch {
            1 | 2 => 1.0, // UniformToFill / Fill always cover
            _ => ((eff / dst - 1.0).abs() < 0.12) as u8 as f32,
        };
        let dt = ui.ctx().input(|i| i.stable_dt).min(0.1);
        // Tween the pillar insets toward the debounced target — off
        // tweens back to (0,0) so the bars slide back in.
        crate::emulation::fx_pillar_tween(&mut view.fx, pillar_active, dt, ui.ctx());
        if want != view.crop_target {
            view.crop_from = view.crop_t;
            view.crop_target = want;
            view.crop_prog = 0.0;
        }
        if view.crop_prog < 1.0 {
            view.crop_prog = (view.crop_prog + dt / 0.55).min(1.0);
            let e = crate::ease_in_out_cubic(view.crop_prog);
            view.crop_t = view.crop_from + (view.crop_target - view.crop_from) * e;
            if view.crop_prog < 1.0 {
                ui.ctx().request_repaint();
            } else {
                view.crop_t = view.crop_target;
            }
        }
        let (cw, ch, pillar, cu) = crate::emulation::client_frame_fit(
            view.session.as_ref(),
            fw,
            fh,
            view.fx.pillar_cur,
        );
        let (dest, uv0) = crate::emulation::frame_dest_uv(
            rect,
            cw,
            ch,
            view.crop_t,
            view.render.stretch,
            pillar,
            crate::emulation::aspect_ratio_of(&view.render.aspect_key),
            0.0,
        );
        let uv = cu.map(|sub| crate::emulation::uv_in_frame(sub, uv0)).unwrap_or(uv0);
        view.client_uv = cu;
        // The tunnel maps screen → frame → client through this same
        // transform — refresh it wherever the draw moved to.
        view.tun_map = Some((dest, uv));
        // The zero-copy ring drives the draw when imported — the
        // newest signaled slot is sampled in place after the D3D12
        // queue waits on the cross-API fence. Otherwise the CPU
        // mirror path: named shader via PaintCallback or plain blit.
        let seq = view.frame_seq;
        let adjust = crate::emulation::render_adjust(&view.render);
        let cb = match view.gpu_cap.as_ref().map(|gc| {
            (
                gc.bgs[(seq % 3) as usize].clone(),
                gc.fence.clone(),
                gc.size,
            )
        }) {
            Some((bg, fence, size)) => view.cap_shader.as_mut().and_then(|cs| {
                cs.callback_gpu(
                    &view.render.shader,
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
            }),
            _ => view.cap_shader.as_mut().and_then(|cs| {
                cs.callback(
                    &view.render.shader,
                    dest,
                    uv,
                    alpha,
                    [fw as u32, fh as u32],
                    view.frame_seq as f32,
                    ui.ctx().pixels_per_point(),
                )
            }),
        };
        match cb {
            Some(cb) => {
                // Must be the egui_wgpu::Callback wrapper — the
                // renderer downcasts the Arc to that exact type.
                painter.add(eframe::egui_wgpu::Callback::new_paint_callback(dest, cb));
            }
            None => {
                if let Some(tex) = &view.frame_tex {
                    painter.image(tex.id(), dest, uv, Color32::WHITE.gamma_multiply(alpha));
                } else if view.gpu_cap.is_some() {
                    // The interop path is live but its pipeline failed
                    // — surface it instead of a silent black frame.
                    view.gpu_err = Some("capture pipeline build failed".to_string());
                }
            }
        }
    }

    // Centered status — the launch gate while resolving, failure/
    // exit notices; nothing overlays a live capture. A confirmed
    // close shows progress instead of freezing on the last frame
    // while the worker tears the game down.
    let msg = if view.stop_pending {
        Some(format!("Closing {game_name}…"))
    } else {
        match &status {
            xenia::Status::Resolving => Some(format!("Launching {game_name}…")),
            xenia::Status::Failed(e) => Some(format!("Capture failed: {e}")),
            xenia::Status::Exited => Some("Game exited".into()),
            xenia::Status::Capturing => {
                (view.frame_seq == 0).then(|| format!("Waiting for frames — {game_name}"))
            }
        }
    };
    if let Some(msg) = msg {
        painter.text(
            rect.center(),
            Align2::CENTER_CENTER,
            msg,
            FontId::proportional(24.0 * s),
            Color32::from_gray(160).gamma_multiply(alpha),
        );
    }

    // Statistics overlay (Lacrima's PortalCaptureStatsOverlay) —
    // the same bottom-left panel the emulation capture draws.
    if view.render.stats_overlay && matches!(&status, xenia::Status::Capturing) {
        let source = crate::emulation::StatsSource::Capture {
            gpu_live: view.gpu_cap.is_some(),
            gpu_err: view.gpu_err.as_deref(),
        };
        crate::emulation::draw_stats_overlay(painter, rect, &mut view.fx, &view.render, source, alpha, s);
    }

    // Input-tunnel state badge — bottom-right, doubles as the
    // diagnostic (the counter must rise on input; if it doesn't, our
    // side is dead; if it does, the game side ignores them).
    if view.input_tun {
        let label = match &view.tun_dbg {
            Some(e) => format!("INPUT → GAME — {e}"),
            None => format!("INPUT → GAME — {} msgs", view.tun_sent),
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
}

/// `painter.layout_job` equivalent — the card painter doesn't carry
/// a Ui, so lay the title job out through the painter's context.
fn ui_fonts_job(painter: &egui::Painter, job: egui::text::LayoutJob) -> std::sync::Arc<egui::Galley> {
    painter.ctx().fonts_mut(|f| f.layout_job(job))
}

// ---- Selected-entry info pane ---------------------------------------------

/// The docked pane below the cards — the focused entry's cover,
/// catalog metadata, setup notes and the Install/Update/Play/Open
/// actions, all live as the focus moves.
fn info_pane(
    ui: &mut egui::Ui,
    pane: Rect,
    view: &mut DecompView,
    e_idx: Option<usize>,
    alpha: f32,
    interactive: bool,
    s: f32,
) {
    let painter = ui.painter().clone();
    // The selected-item area stays black — the grid above now shares
    // the audio view's GRID_BG, so the pane gets its own fill.
    painter.rect_filled(pane, 0.0, Color32::BLACK.gamma_multiply(alpha));
    painter.line_segment(
        [pane.left_top(), pane.right_top()],
        Stroke::new(
            s.max(1.0),
            Color32::from_white_alpha((40.0 * alpha) as u8),
        ),
    );

    let e = e_idx.map(|i| view.entries[i].clone());
    let Some(e) = e else {
        painter.text(
            pane.center(),
            Align2::CENTER_CENTER,
            "Select a project — its details and actions show here",
            FontId::proportional(13.0 * s),
            Color32::from_gray(140).gamma_multiply(alpha),
        );
        return;
    };

    // The pane needs the cover even when the card itself scrolled
    // out of view.
    if !cover_cache(&e.slug).is_some_and(|c| c.is_file())
        && view.cover_requested.insert(e.slug.clone())
    {
        let _ = view.cover_req_tx.send((
            e.slug.clone(),
            e.cover_url.clone(),
            e.cover_q.clone(),
            cover_cache(&e.slug),
        ));
    }

    let pad_x = 40.0 * s;
    let dir = install_dir(&e.slug);
    let stamp = dir.as_deref().and_then(installed_stamp);
    let disp = dir
        .as_deref()
        .and_then(installed_release)
        .or_else(|| stamp.clone());
    let act = card_action(stamp.as_deref(), view.remote.get(&e.slug));
    let dl = view.downloads.get(&e.slug).cloned();
    let installed = stamp.is_some();
    let (status_txt, status_c) = if let Some(dl) = &dl {
        (
            dl.lock().unwrap_or_else(|e| e.into_inner()).stage.clone(),
            Color32::from_rgb(120, 180, 255),
        )
    } else {
        match (disp.as_deref(), act) {
            (Some(st), Action::Update) => (
                format!("Installed · {st} — update available"),
                Color32::from_rgb(255, 190, 90),
            ),
            (Some(st), _) => (
                format!("Installed · {st}"),
                Color32::from_rgb(120, 200, 120),
            ),
            (None, _) if e.repo.is_empty() => (
                "Listed — no repository yet".to_string(),
                Color32::from_gray(150),
            ),
            (None, _) => (String::new(), Color32::from_gray(150)),
        }
    };

    // --- Left column: the cover, full pane height ------------------
    let slot_h = pane.height() - 28.0 * s;
    let slot = Rect::from_min_size(
        Pos2::new(pane.min.x + pad_x, pane.min.y + 14.0 * s),
        Vec2::new(slot_h * 0.74, slot_h),
    );
    painter.rect_filled(
        slot,
        CornerRadius::same((8.0 * s).round() as u8),
        Color32::from_white_alpha((6.0 * alpha) as u8),
    );
    let pane_tex = cover_cache(&e.slug)
        .filter(|c| c.is_file())
        .and_then(|c| view.row.cover_tex(ui.ctx(), &CoverSrc::File(c)));
    if let Some(tex) = &pane_tex {
        let dest = fit_rect(
            slot.shrink(1.0),
            tex.size()[0] as f32,
            tex.size()[1] as f32,
        );
        painter.image(
            tex.id(),
            dest,
            Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
            Color32::WHITE.gamma_multiply(alpha),
        );
    }
    painter.rect_stroke(
        slot,
        CornerRadius::same((8.0 * s).round() as u8),
        Stroke::new(
            s.max(1.0),
            Color32::from_white_alpha((30.0 * alpha) as u8),
        ),
        StrokeKind::Inside,
    );

    // --- Info column (fills the rest of the pane) -------------------
    let tx = slot.max.x + 18.0 * s;
    let tw = (pane.max.x - pad_x - tx).max(60.0 * s);
    // The action row sits under the info text, pinned to the pane's
    // bottom edge — the status line rides right above it.
    let bh = 36.0 * s;
    let gap = 10.0 * s;
    let row_top = pane.max.y - 14.0 * s - bh;
    let mut ty = pane.min.y + 24.0 * s;
    let lh = 26.0 * s;

    let title = if e.featured {
        format!("★ {}", e.name)
    } else {
        e.name.clone()
    };
    painter.text(
        Pos2::new(tx, ty),
        Align2::LEFT_CENTER,
        crate::ellipsize(&painter, &title, &FontId::proportional(22.0 * s), tw),
        FontId::proportional(22.0 * s),
        Color32::WHITE.gamma_multiply(alpha),
    );
    ty += lh + 3.0 * s;

    // Badges — decomps.net-style pills (console, kind, AI flag),
    // then the version and a colored status flag as trailing text.
    let flag = if e.takedown {
        Some(("Takedown", Color32::from_rgb(255, 110, 110)))
    } else if e.abandoned {
        Some(("Abandoned", Color32::from_rgb(255, 160, 110)))
    } else {
        catalog::status_label(&e.status)
    };
    let pill_font = FontId::proportional(14.0 * s);
    let mut bx = tx;
    let con = catalog::console_label(&e.console);
    if !con.is_empty() {
        bx += info_pill(&painter, bx, ty, &con, console_pill(&e.console), &pill_font, s, alpha)
            + 8.0 * s;
    }
    bx += info_pill(&painter, bx, ty, e.kind.label(), kind_pill(e.kind), &pill_font, s, alpha)
        + 8.0 * s;
    if e.ai {
        bx += info_pill(&painter, bx, ty, "AI-assisted", PILL_YELLOW, &pill_font, s, alpha)
            + 8.0 * s;
    }
    if !e.version.is_empty() {
        let vt = crate::ellipsize(
            &painter,
            &e.version,
            &FontId::proportional(14.0 * s),
            (pane.max.x - pad_x - bx).max(0.0),
        );
        let vw = painter
            .layout_no_wrap(vt.clone(), FontId::proportional(14.0 * s), Color32::WHITE)
            .size()
            .x;
        painter.text(
            Pos2::new(bx, ty),
            Align2::LEFT_CENTER,
            vt,
            FontId::proportional(14.0 * s),
            Color32::from_gray(170).gamma_multiply(alpha),
        );
        bx += vw + 10.0 * s;
    }
    if let Some((ft, fc)) = flag {
        painter.text(
            Pos2::new(bx, ty),
            Align2::LEFT_CENTER,
            ft,
            FontId::proportional(14.0 * s),
            fc.gamma_multiply(alpha),
        );
    }
    ty += lh;

    // Repo + homepage — small clickable links.
    let mut link_clicks: Vec<String> = Vec::new();
    if !e.repo.is_empty() {
        let g = painter.layout_no_wrap(
            e.repo.clone(),
            FontId::monospace(14.0 * s),
            Color32::from_rgb(120, 180, 255),
        );
        let rr = Rect::from_min_size(Pos2::new(tx, ty - g.size().y * 0.5), g.size());
        let resp = if interactive {
            ui.interact(rr, ui.scope_id().with("decomp-pane-repo"), Sense::click())
        } else {
            ui.interact(rr, ui.scope_id().with("decomp-pane-repo"), Sense::hover())
        };
        let col = if resp.hovered() {
            ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
            Color32::from_rgb(170, 210, 255)
        } else {
            Color32::from_rgb(120, 180, 255)
        };
        painter.galley(rr.min, g, col.gamma_multiply(alpha));
        if resp.clicked() {
            link_clicks.push(format!("https://github.com/{}", e.repo));
        }
        let mut lx = rr.max.x + 14.0 * s;
        if !e.homepage.is_empty() {
            let hg = painter.layout_no_wrap(
                "homepage".to_string(),
                FontId::proportional(13.0 * s),
                Color32::from_rgb(120, 180, 255),
            );
            let hr = Rect::from_min_size(Pos2::new(lx, ty - hg.size().y * 0.5), hg.size());
            let resp = if interactive {
                ui.interact(hr, ui.scope_id().with("decomp-pane-home"), Sense::click())
            } else {
                ui.interact(hr, ui.scope_id().with("decomp-pane-home"), Sense::hover())
            };
            let col = if resp.hovered() {
                ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
                Color32::from_rgb(170, 210, 255)
            } else {
                Color32::from_rgb(120, 180, 255)
            };
            painter.galley(hr.min, hg, col.gamma_multiply(alpha));
            if resp.clicked() {
                link_clicks.push(e.homepage.clone());
            }
            lx = hr.max.x + 14.0 * s;
        }
        // First couple of curated links ride the same row.
        for (label, url) in e.links.iter().take(2) {
            let lg = painter.layout_no_wrap(
                label.clone(),
                FontId::proportional(13.0 * s),
                Color32::from_rgb(120, 180, 255),
            );
            if lx + lg.size().x > tx + tw {
                break;
            }
            let lr = Rect::from_min_size(Pos2::new(lx, ty - lg.size().y * 0.5), lg.size());
            let resp = if interactive {
                ui.interact(lr, ui.scope_id().with(("decomp-pane-link", url)), Sense::click())
            } else {
                ui.interact(lr, ui.scope_id().with(("decomp-pane-link", url)), Sense::hover())
            };
            let col = if resp.hovered() {
                ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
                Color32::from_rgb(170, 210, 255)
            } else {
                Color32::from_rgb(120, 180, 255)
            };
            painter.galley(lr.min, lg, col.gamma_multiply(alpha));
            if resp.clicked() {
                link_clicks.push(url.clone());
            }
            lx = lr.max.x + 14.0 * s;
        }
    }
    ty += lh;

    // Meta — year · dev · author · toolchain · progress, one line.
    let mut meta: Vec<String> = Vec::new();
    if let Some(yr) = e.year {
        meta.push(yr.to_string());
    }
    if !e.developer.is_empty() {
        meta.push(e.developer.clone());
    }
    if !e.author.is_empty() && e.author != e.developer {
        meta.push(e.author.clone());
    }
    if !e.toolchain.is_empty() {
        meta.push(e.toolchain.clone());
    }
    if let Some(p) = e.progress {
        meta.push(format!("{p}%"));
    }
    if let Some(st) = e.stars {
        meta.push(format!("★ {st}"));
    }
    if !e.language.is_empty() {
        meta.push(e.language.clone());
    }
    if !meta.is_empty() {
        painter.text(
            Pos2::new(tx, ty),
            Align2::LEFT_CENTER,
            crate::ellipsize(
                &painter,
                &meta.join("  ·  "),
                &FontId::proportional(13.5 * s),
                tw,
            ),
            FontId::proportional(13.5 * s),
            Color32::from_gray(150).gamma_multiply(alpha),
        );
        ty += lh;
    }

    // Description — wrapped, up to two lines with ellipsis.
    if !e.description.is_empty() {
        let mut job = egui::text::LayoutJob::default();
        job.wrap = egui::text::TextWrapping {
            max_width: tw,
            max_rows: 3,
            break_anywhere: false,
            overflow_character: Some('…'),
        };
        job.append(
            &e.description,
            0.0,
            egui::text::TextFormat::simple(
                FontId::proportional(14.0 * s),
                Color32::PLACEHOLDER,
            ),
        );
        let g = ui_fonts_job(&painter, job);
        painter.galley(
            Pos2::new(tx, ty - 8.0 * s),
            g.clone(),
            Color32::from_gray(205).gamma_multiply(alpha),
        );
        ty += g.size().y + 5.0 * s;
    }

    // Setup requirements — amber, what the user needs to supply.
    if !e.requirements.is_empty() && ty + lh < row_top - 18.0 * s {
        painter.text(
            Pos2::new(tx, ty),
            Align2::LEFT_CENTER,
            crate::ellipsize(
                &painter,
                &format!("Setup: {}", e.requirements),
                &FontId::proportional(13.5 * s),
                tw,
            ),
            FontId::proportional(13.5 * s),
            Color32::from_rgb(235, 190, 120).gamma_multiply(alpha),
        );
        ty += lh;
    }

    // Tags ride the last line when there's room.
    if !e.tags.is_empty() && ty + lh < row_top - 18.0 * s {
        painter.text(
            Pos2::new(tx, ty),
            Align2::LEFT_CENTER,
            crate::ellipsize(
                &painter,
                &e.tags.join("  ·  "),
                &FontId::proportional(12.5 * s),
                tw,
            ),
            FontId::proportional(12.5 * s),
            Color32::from_gray(120).gamma_multiply(alpha),
        );
    }

    // --- Action row (bottom of the info column) -------------------
    // Install status line right above the row.
    if !status_txt.is_empty() {
        painter.text(
            Pos2::new(tx, row_top - 6.0 * s),
            Align2::LEFT_BOTTOM,
            crate::ellipsize(
                &painter,
                &status_txt,
                &FontId::proportional(12.0 * s),
                tw,
            ),
            FontId::proportional(12.0 * s),
            status_c.gamma_multiply(alpha),
        );
    }
    let mut bx = tx;
    if let Some(dl) = &dl {
        let g = dl.lock().unwrap_or_else(|e| e.into_inner());
        let btn = Rect::from_min_size(Pos2::new(bx, row_top), Vec2::new(170.0 * s, bh));
        painter.rect_filled(
            btn,
            CornerRadius::same((bh * 0.5).round() as u8),
            Color32::from_white_alpha((10.0 * alpha) as u8),
        );
        let fill_w = (btn.width() * g.frac.clamp(0.0, 1.0)).max(0.0);
        if fill_w > 1.0 {
            let mut fr = btn;
            fr.max.x = fr.min.x + fill_w;
            painter.rect_filled(
                fr,
                CornerRadius::same((bh * 0.5).round() as u8),
                Color32::from_rgb(70, 130, 200).gamma_multiply(0.8 * alpha),
            );
        }
        painter.text(
            btn.center(),
            Align2::CENTER_CENTER,
            crate::ellipsize(
                &painter,
                &g.stage,
                &FontId::proportional(13.0 * s),
                btn.width() - 12.0 * s,
            ),
            FontId::proportional(13.0 * s),
            Color32::from_gray(220).gamma_multiply(alpha),
        );
        ui.ctx().request_repaint();
    } else {
        let mut ops: Vec<(&str, PaneOp, bool)> = Vec::new();
        if e.repo.is_empty() {
            ops.push(("No repository", PaneOp::Download, false));
        } else {
            ops.push(match act {
                Action::Install => ("Install", PaneOp::Download, true),
                _ => ("Play", PaneOp::Play, true),
            });
            // A configured setup launcher gets its own button next
            // to Play — chosen via the exe picker on multi-exe
            // installs.
            if installed
                && view
                    .bins
                    .get(&e.slug)
                    .is_some_and(|b| !b.launcher.is_empty())
            {
                ops.push(("Launcher", PaneOp::Launcher, true));
            }
            if installed {
                ops.push(("Open folder", PaneOp::OpenFolder, true));
                // The worker-delete sets this — the button dims to
                // "Uninstalling…" so a second click can't queue a
                // confirm for a tree already going away.
                ops.push(if view.uninstalling.contains(&e.slug) {
                    ("Uninstalling…", PaneOp::Uninstall, false)
                } else {
                    ("Uninstall", PaneOp::Uninstall, true)
                });
            }
            if act == Action::Update {
                ops.push(("Update", PaneOp::Download, true));
            }
        }
        for (label, op, enabled) in ops {
            let btn =
                Rect::from_min_size(Pos2::new(bx, row_top), Vec2::new(170.0 * s, bh));
            if pane_button(
                ui, &painter, btn, label, label, enabled, interactive, alpha, s,
            ) {
                run_pane_op(view, &e, &dir, op);
            }
            bx += 170.0 * s + gap;
        }
    }
    // CC BY-SA attribution for the upstream dataset docks to the
    // pane's bottom-right corner, clear of the action row.
    painter.text(
        Pos2::new(pane.max.x - 10.0 * s, pane.max.y - 8.0 * s),
        Align2::RIGHT_BOTTOM,
        "Catalog data: recompendium.com · CC BY-SA 4.0",
        FontId::proportional(11.0 * s),
        Color32::from_gray(100).gamma_multiply(alpha),
    );
    for url in link_clicks {
        ui.ctx().open_url(egui::OpenUrl::new_tab(url));
    }
}

/// What the pane's buttons do — kept separate from `Action` since
/// Play is pane-only.
#[derive(Clone, Copy, PartialEq)]
enum PaneOp {
    Download,
    Play,
    Launcher,
    OpenFolder,
    Uninstall,
}

// ---- Filter drawer -------------------------------------------------------

/// The drawer's full (unclipped) content height — the STATUS and
/// SORT rows plus however many rows the uniform platform grid
/// needs, capped at just over half the area so the list never
/// disappears entirely.
fn filter_drawer_height(
    painter: &egui::Painter,
    view: &DecompView,
    width: f32,
    area_h: f32,
    s: f32,
) -> f32 {
    let chip_h = 34.0 * s;
    let gap = 10.0 * s;
    let font = FontId::proportional(16.0 * s);
    let avail = width - 2.0 * 40.0 * s - 120.0 * s;
    let plats = view.platform_options();
    let cw = plats
        .iter()
        .map(|(_, l)| painter.layout_no_wrap(l.clone(), font.clone(), Color32::WHITE).size().x)
        .fold(0.0, f32::max)
        + 26.0 * s;
    let per_row = ((avail + gap) / (cw + gap)).floor().max(1.0) as usize;
    let rows = plats.len().div_ceil(per_row).max(1) as f32;
    let need = 18.0 * s
        + chip_h
        + 12.0 * s
        + chip_h
        + 14.0 * s
        + rows * (chip_h + 8.0 * s)
        - 8.0 * s
        + 14.0 * s;
    need.min((area_h * 0.65).max(200.0 * s))
}

/// One filter chip — a small `pane_button`-style pill; `active`
/// brightens the fill and (for the maturity chips) tints the edge
/// and label with the status color.
#[allow(clippy::too_many_arguments)]
fn filter_chip(
    ui: &mut egui::Ui,
    painter: &egui::Painter,
    rect: Rect,
    id: &str,
    label: &str,
    active: bool,
    tint: Option<Color32>,
    interactive: bool,
    alpha: f32,
    s: f32,
) -> bool {
    let resp = if interactive {
        ui.interact(rect, ui.scope_id().with(("decomp-chip", id)), Sense::click())
    } else {
        ui.interact(rect, ui.scope_id().with(("decomp-chip", id)), Sense::hover())
    };
    let hot = interactive && resp.hovered();
    let down = hot && resp.is_pointer_button_down_on();
    let (fill, edge) = if active {
        (36.0, 175.0)
    } else if down {
        (28.0, 140.0)
    } else if hot {
        (20.0, 110.0)
    } else {
        (9.0, 60.0)
    };
    let rad = CornerRadius::same((rect.height() * 0.5).round() as u8);
    painter.rect_filled(rect, rad, Color32::from_white_alpha((fill * alpha) as u8));
    painter.rect_stroke(
        rect,
        rad,
        Stroke::new(
            s.max(1.0),
            if active {
                tint.unwrap_or(Color32::WHITE)
            } else {
                Color32::WHITE
            }
            .gamma_multiply(edge / 255.0 * alpha),
        ),
        StrokeKind::Inside,
    );
    let tc = if active {
        tint.unwrap_or(Color32::WHITE)
    } else {
        Color32::from_gray(200)
    };
    let font = FontId::proportional(16.0 * s);
    painter.text(
        rect.center(),
        Align2::CENTER_CENTER,
        crate::ellipsize(painter, label, &font, rect.width() - 14.0 * s),
        font,
        tc.gamma_multiply(alpha),
    );
    if hot {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }
    resp.clicked() && interactive
}

/// decomps.net badge palettes (dark theme) — the fg doubles as the
/// border color, like the site's `border-color: currentColor`.
const PILL_TEAL: (Color32, Color32) = (
    Color32::from_rgb(0x93, 0xDD, 0xEB),
    Color32::from_rgb(0x0F, 0x1D, 0x21),
);
const PILL_BLUE: (Color32, Color32) = (
    Color32::from_rgb(0xA9, 0xC3, 0xFF),
    Color32::from_rgb(0x12, 0x1A, 0x2B),
);
const PILL_ORANGE: (Color32, Color32) = (
    Color32::from_rgb(0xF5, 0xB9, 0x8A),
    Color32::from_rgb(0x22, 0x19, 0x11),
);
const PILL_PURPLE: (Color32, Color32) = (
    Color32::from_rgb(0xC9, 0xB5, 0xFF),
    Color32::from_rgb(0x1A, 0x16, 0x28),
);
const PILL_GREEN: (Color32, Color32) = (
    Color32::from_rgb(0x9E, 0xDD, 0xB8),
    Color32::from_rgb(0x11, 0x1E, 0x18),
);
const PILL_PINK: (Color32, Color32) = (
    Color32::from_rgb(0xF5, 0xA9, 0xC4),
    Color32::from_rgb(0x22, 0x13, 0x19),
);
const PILL_YELLOW: (Color32, Color32) = (
    Color32::from_rgb(0xF0, 0xD5, 0x8A),
    Color32::from_rgb(0x20, 0x1C, 0x10),
);
const PILL_GRAY: (Color32, Color32) = (Color32::from_gray(170), Color32::from_gray(24));

/// The site's per-kind chip color (its `k-*` classes).
fn kind_pill(k: Kind) -> (Color32, Color32) {
    match k {
        Kind::Decomp => PILL_BLUE,
        Kind::Disasm => PILL_PURPLE,
        Kind::Recomp => PILL_GREEN,
        Kind::Port => PILL_ORANGE,
        Kind::Reimpl => PILL_TEAL,
        Kind::Mod => PILL_YELLOW,
        Kind::Tool => PILL_GRAY,
    }
}

/// The site's per-platform chip color (its `pc0..pc6` classes).
/// Unknown consoles get the neutral pill.
fn console_pill(id: &str) -> (Color32, Color32) {
    match id {
        "c64" | "gba" | "nes" | "saturn" | "wiiu" => PILL_TEAL,
        "dos" | "gbc" | "pc" | "segacd" | "xbox" => PILL_BLUE,
        "32x" | "dreamcast" | "genesis" | "megadrive" | "ps1" | "snes" | "x360" => PILL_ORANGE,
        "3ds" | "nds" | "sms" | "ps2" | "switch" => PILL_PURPLE,
        "amiga" | "msx" | "ps3" => PILL_GREEN,
        "arcade" | "gamecube" | "gc" | "n64" | "ps4" => PILL_PINK,
        "gb" | "neogeo" | "psp" | "wii" => PILL_YELLOW,
        _ => PILL_GRAY,
    }
}

/// One info pill — tinted fill, colored 1px border + text; returns
/// the drawn width so callers can pack pills left to right.
fn info_pill(
    painter: &egui::Painter,
    x: f32,
    y_center: f32,
    label: &str,
    (fg, bg): (Color32, Color32),
    font: &FontId,
    s: f32,
    alpha: f32,
) -> f32 {
    let g = painter.layout_no_wrap(label.to_string(), font.clone(), fg);
    let w = g.size().x + 14.0 * s;
    let h = g.size().y + 8.0 * s;
    let r = Rect::from_min_size(Pos2::new(x, y_center - h * 0.5), Vec2::new(w, h));
    let rad = CornerRadius::same(5);
    painter.rect_filled(r, rad, bg.gamma_multiply(alpha));
    painter.rect_stroke(
        r,
        rad,
        Stroke::new(s.max(1.0), fg.gamma_multiply(alpha)),
        StrokeKind::Inside,
    );
    painter.text(
        r.center(),
        Align2::CENTER_CENTER,
        label,
        font.clone(),
        fg.gamma_multiply(alpha),
    );
    w
}

/// The drawer's content — laid out in the full shelf height and
/// clipped by the animated rect so it reveals from the pane's edge
/// upward like the EQ drawer. Chips compose through the same
/// `apply_filters`/`set_sort` path the kind tabs use.
fn filter_drawer(
    ui: &mut egui::Ui,
    painter: &egui::Painter,
    rect: Rect,
    full_h: f32,
    view: &mut DecompView,
    alpha: f32,
    interactive: bool,
    s: f32,
) {
    let content = Rect::from_min_max(Pos2::new(rect.min.x, rect.max.y - full_h), rect.max);
    let clip = painter.with_clip_rect(rect);
    let font = FontId::proportional(16.0 * s);
    let cap_font = FontId::proportional(13.0 * s);
    let chip_h = 34.0 * s;
    let gap = 10.0 * s;
    let pad_x = 40.0 * s;
    let cap_w = 120.0 * s;
    let x0 = content.min.x + pad_x;
    let chip_x = x0 + cap_w;
    let avail_w = (content.max.x - pad_x - chip_x).max(0.0);
    let cap_col = Color32::from_gray(130).gamma_multiply(alpha);
    let mut y = content.min.y + 18.0 * s;
    let uniform_w = |labels: &[String]| {
        labels
            .iter()
            .map(|l| painter.layout_no_wrap(l.clone(), font.clone(), Color32::WHITE).size().x)
            .fold(0.0, f32::max)
            + 26.0 * s
    };
    let caption = |text: &str, cy: f32| {
        clip.text(
            Pos2::new(x0, cy),
            Align2::LEFT_CENTER,
            text,
            cap_font.clone(),
            cap_col,
        );
    };

    // ---- STATUS — one maturity at a time, off = all ------------
    caption("STATUS", y + chip_h * 0.5);
    let labels: Vec<String> = STATUS_OPTS
        .iter()
        .map(|set| {
            catalog::status_label(set[0])
                .map(|(l, _)| l.to_string())
                .unwrap_or_else(|| set[0].to_uppercase())
        })
        .collect();
    let cw = uniform_w(&labels);
    let mut x = chip_x;
    for (i, set) in STATUS_OPTS.iter().enumerate() {
        let r = Rect::from_min_size(Pos2::new(x, y), Vec2::new(cw, chip_h));
        let tint = catalog::status_label(set[0]).map(|(_, c)| c);
        if filter_chip(
            ui,
            &clip,
            r,
            &format!("decomp-status-{i}"),
            &labels[i],
            view.status == Some(i),
            tint,
            interactive,
            alpha,
            s,
        ) {
            view.status = if view.status == Some(i) {
                None
            } else {
                Some(i)
            };
            view.apply_filters();
        }
        x += cw + gap;
    }
    if view.filters_active() {
        let label = "Clear filters";
        let w = painter
            .layout_no_wrap(label.to_string(), font.clone(), Color32::WHITE)
            .size()
            .x
            + 26.0 * s;
        let r = Rect::from_min_size(
            Pos2::new(content.max.x - pad_x - w, y),
            Vec2::new(w, chip_h),
        );
        if filter_chip(
            ui, &clip, r, "decomp-clear", label, false, None, interactive, alpha, s,
        ) {
            view.platforms.clear();
            view.status = None;
            view.apply_filters();
        }
    }
    y += chip_h + 12.0 * s;

    // ---- SORT — single-select, one always active ---------------
    caption("SORT", y + chip_h * 0.5);
    let sort_labels: Vec<String> = SORT_OPTS.iter().map(|(l, _)| l.to_string()).collect();
    let cw = uniform_w(&sort_labels);
    let mut x = chip_x;
    for (i, (label, key)) in SORT_OPTS.iter().enumerate() {
        let r = Rect::from_min_size(Pos2::new(x, y), Vec2::new(cw, chip_h));
        if filter_chip(
            ui,
            &clip,
            r,
            &format!("decomp-sort-{i}"),
            label,
            view.sort == *key,
            None,
            interactive,
            alpha,
            s,
        ) {
            view.set_sort(*key);
        }
        x += cw + gap;
    }
    y += chip_h + 14.0 * s;

    // ---- PLATFORMS — uniform-width grid -------------------------
    // Every cell gets the widest label's width, so the grid reads
    // as a tidy matrix instead of the site's ragged chips. When the
    // capped drawer can't fit every row the grid wheel-scrolls.
    caption("PLATFORMS", y + chip_h * 0.5);
    let plats = view.platform_options();
    if plats.is_empty() {
        return;
    }
    let plat_labels: Vec<String> = plats.iter().map(|(_, l)| l.clone()).collect();
    let cw = uniform_w(&plat_labels);
    let per_row = ((avail_w + gap) / (cw + gap)).floor().max(1.0) as usize;
    let rows = plats.len().div_ceil(per_row);
    let row_step = chip_h + 8.0 * s;
    let grid_h = rows as f32 * row_step - 8.0 * s;
    let grid_area = Rect::from_min_max(
        Pos2::new(chip_x, y),
        Pos2::new(content.max.x - pad_x, content.max.y - 12.0 * s),
    );
    let overflow = (grid_h - grid_area.height()).max(0.0);
    let scroll = if overflow > 0.5 {
        let id = ui.scope_id().with("decomp-plat-scroll");
        let mut off = ui
            .ctx()
            .data_mut(|d| d.get_temp::<f32>(id))
            .unwrap_or(0.0);
        if ui
            .interact(rect, ui.scope_id().with("decomp-plat-hit"), Sense::hover())
            .hovered()
        {
            off -= ui.ctx().input(|i| i.smooth_scroll_delta.y);
        }
        let off = off.clamp(0.0, overflow);
        ui.ctx().data_mut(|d| d.insert_temp(id, off));
        off
    } else {
        0.0
    };
    let gclip = clip.with_clip_rect(grid_area);
    for (i, (id, label)) in plats.iter().enumerate() {
        let (row, col) = (i / per_row, i % per_row);
        let r = Rect::from_min_size(
            Pos2::new(
                chip_x + col as f32 * (cw + gap),
                y - scroll + row as f32 * row_step,
            ),
            Vec2::new(cw, chip_h),
        );
        let active = view.platforms.contains(id);
        if filter_chip(
            ui,
            &gclip,
            r,
            &format!("decomp-plat-{id}"),
            label,
            active,
            None,
            interactive,
            alpha,
            s,
        ) {
            if active {
                view.platforms.remove(id);
            } else {
                view.platforms.insert(id.clone());
            }
            view.apply_filters();
        }
    }
}

/// One pane pill button — white-alpha fill/edge like the settings
/// buttons, three states (idle/hover/pressed) plus a disabled dim.
/// Returns true on click.
#[allow(clippy::too_many_arguments)]
fn pane_button(
    ui: &mut egui::Ui,
    painter: &egui::Painter,
    rect: Rect,
    id: &str,
    label: &str,
    enabled: bool,
    interactive: bool,
    alpha: f32,
    s: f32,
) -> bool {
    let resp = if interactive && enabled {
        ui.interact(rect, ui.scope_id().with(("decomp-pane-btn", id)), Sense::click())
    } else {
        ui.interact(rect, ui.scope_id().with(("decomp-pane-btn", id)), Sense::hover())
    };
    let hot = enabled && resp.hovered();
    let down = hot && resp.is_pointer_button_down_on();
    let (fill, edge) = if !enabled {
        (4.0, 30.0)
    } else if down {
        (30.0, 160.0)
    } else if hot {
        (22.0, 120.0)
    } else {
        (10.0, 70.0)
    };
    painter.rect_filled(
        rect,
        CornerRadius::same((rect.height() * 0.5).round() as u8),
        Color32::from_white_alpha((fill * alpha) as u8),
    );
    painter.rect_stroke(
        rect,
        CornerRadius::same((rect.height() * 0.5).round() as u8),
        Stroke::new(
            s.max(1.0),
            Color32::from_white_alpha((edge * alpha) as u8),
        ),
        StrokeKind::Inside,
    );
    painter.text(
        rect.center(),
        Align2::CENTER_CENTER,
        label,
        FontId::proportional(15.0 * s),
        (if enabled {
            Color32::from_gray(235)
        } else {
            Color32::from_gray(130)
        })
        .gamma_multiply(alpha),
    );
    if hot {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }
    resp.clicked() && enabled
}

/// What a pane button click does — Download reuses the card's
/// resolved action; Play launches the installed exe (folder fallback
/// when no binary is found); OpenFolder opens the install dir.
fn run_pane_op(view: &mut DecompView, e: &Entry, dir: &Option<PathBuf>, op: PaneOp) {
    match op {
        PaneOp::Download => view.activate(e),
        PaneOp::Play => {
            if let Some(d) = dir {
                view.play_entry(e, d);
            }
        }
        PaneOp::Launcher => {
            if let Some(d) = dir {
                view.launch_launcher(e, d);
            }
        }
        PaneOp::OpenFolder => {
            if let Some(d) = dir {
                open_in_file_manager(d);
            }
        }
        PaneOp::Uninstall => view.request_uninstall(e),
    }
}

/// A candidate's path relative to the install dir (the form
/// `settings::DecompBins` persists — a moved tree still resolves).
fn rel_exe(dir: &Path, exe: &Path) -> String {
    exe.strip_prefix(dir)
        .unwrap_or(exe)
        .to_string_lossy()
        .into_owned()
}

/// The exe candidates `Play`/the picker rank: shallow scan for
/// `.exe` files, install root first, skipping uninstallers; the
/// largest file wins — the built binary tends to outweigh launchers
/// and tools, so index 0 is the heuristic Play default.
fn find_exes(dir: &Path) -> Vec<PathBuf> {
    let mut found: Vec<(u8, u64, PathBuf)> = Vec::new();
    let mut stack = vec![(dir.to_path_buf(), 0u8)];
    while let Some((d, depth)) = stack.pop() {
        if depth > 2 {
            continue;
        }
        let Ok(rd) = std::fs::read_dir(&d) else {
            continue;
        };
        for ent in rd.flatten() {
            let p = ent.path();
            if p.is_dir() {
                stack.push((p, depth + 1));
            } else if p
                .extension()
                .is_some_and(|x| x.eq_ignore_ascii_case("exe"))
            {
                let stem = p
                    .file_stem()
                    .and_then(|n| n.to_str())
                    .unwrap_or_default()
                    .to_lowercase();
                if stem.contains("uninstall") || stem.starts_with("unins") {
                    continue;
                }
                let size = ent.metadata().map(|m| m.len()).unwrap_or(0);
                found.push((depth, size, p));
            }
        }
    }
    // Shallower first, larger second.
    found.sort_by(|a, b| a.0.cmp(&b.0).then(b.1.cmp(&a.1)));
    found.into_iter().map(|(_, _, p)| p).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The card's action from marker + remote: missing install →
    /// Install, newer remote stamp → Update, same stamp → Open, a
    /// failed check never blocks Open on an installed copy.
    #[test]
    fn card_action_resolves_state() {
        // Nothing installed.
        assert_eq!(card_action(None, None), Action::Install);
        // Installed, no remote data yet → Open (not Update).
        assert_eq!(card_action(Some("2024-01-01T00:00:00Z"), None), Action::Open);
        // Remote newer → Update.
        let remote = RemoteInfo {
            pushed_at: "2024-06-01T00:00:00Z".into(),
            err: None,
        };
        assert_eq!(
            card_action(Some("2024-01-01T00:00:00Z"), Some(&remote)),
            Action::Update
        );
        // Same stamp → Open.
        assert_eq!(
            card_action(Some("2024-06-01T00:00:00Z"), Some(&remote)),
            Action::Open
        );
        // Check failed — installed stays Openable; uninstalled still
        // offers Install (a dead button hides the real error; the
        // download worker surfaces it instead).
        let bad = RemoteInfo {
            pushed_at: String::new(),
            err: Some("403".into()),
        };
        assert_eq!(
            card_action(Some("2024-01-01T00:00:00Z"), Some(&bad)),
            Action::Open
        );
        assert_eq!(card_action(None, Some(&bad)), Action::Install);
    }

    /// Keyboard nav clamps at the edges — `nav_geo` only exists
    /// after a painted frame, so dy steps +/-1 like dx here.
    #[test]
    fn move_selection_walks_grid() {
        let mut v = DecompView::new();
        let sel = |v: &DecompView| {
            v.cards
                .primary_path()
                .map(|p| p.to_string_lossy().into_owned())
        };
        v.move_selection(1, 0);
        assert_eq!(sel(&v).as_deref(), Some("oot"));
        v.move_selection(0, 1);
        assert_eq!(sel(&v).as_deref(), Some("mm"));
        v.move_selection(-1, 0);
        assert_eq!(sel(&v).as_deref(), Some("oot"));
        v.move_selection(0, -10);
        assert_eq!(sel(&v).as_deref(), Some("sm64"));
        v.move_selection(0, 99);
        assert_eq!(sel(&v).as_deref(), PROJECTS.last().map(|p| p.slug));
    }

    /// The kind tab narrows the shown set (the list's subset);
    /// search text narrows it further -- name/repo/console/tags all
    /// match via the item keywords.
    #[test]
    fn filters_narrow_visible() {
        let mut v = DecompView::new();
        let shown = |v: &DecompView| v.cards.visible(&v.search.text).len();
        assert_eq!(shown(&v), PROJECTS.len());
        v.set_tab(DecompTab::Kind(Kind::Decomp));
        let decomps = shown(&v);
        assert!(decomps < PROJECTS.len() && decomps > 0);
        v.set_tab(DecompTab::All);
        v.search.text = "zelda".into();
        // Repo names match too -- the three zeldaret decomps plus
        // Zelda64Recomp.
        assert_eq!(shown(&v), 4);
        v.search.text = "ocarina".into();
        assert_eq!(shown(&v), 1);
        v.search.text.clear();
        v.search.text = "n64decomp".into();
        assert_eq!(shown(&v), 3);
    }

    /// Two slugs colliding would alias install dirs AND cover cache
    /// files; "covers" as a slug would trash the art cache dir. All
    /// entries also need an art query — an empty one silently never
    /// fetches.
    #[test]
    fn slugs_are_unique_and_reserved() {
        let mut seen = std::collections::HashSet::new();
        for p in PROJECTS {
            assert!(seen.insert(p.slug), "duplicate slug {}", p.slug);
            assert_ne!(p.slug, "covers");
            assert!(!p.cover_q.is_empty(), "{} has no art query", p.slug);
            assert!(p.repo.contains('/'));
        }
    }

    /// Box art must letterbox inside the slot — a landscape scan
    /// shrinks to the slot's width, a tall box to its height, and
    /// the fit is always centered and contained.
    #[test]
    fn fit_rect_letterboxes_inside_slot() {
        let slot = Rect::from_min_size(Pos2::new(10.0, 20.0), Vec2::new(96.0, 134.0));
        // Landscape image: fits to width, centered vertically.
        let r = fit_rect(slot, 200.0, 100.0);
        assert_eq!(r.width(), 96.0);
        assert_eq!(r.height(), 48.0);
        assert_eq!(r.center(), slot.center());
        assert!(slot.contains_rect(r));
        // Portrait box: fits to height.
        let r = fit_rect(slot, 100.0, 200.0);
        assert_eq!(r.height(), 134.0);
        assert_eq!(r.center(), slot.center());
        assert!(slot.contains_rect(r));
        // Degenerate dims keep the slot rather than NaN-ing.
        assert_eq!(fit_rect(slot, 0.0, 100.0), slot);
    }

    /// Release asset picking: the windows build must win over the
    /// linux/macos siblings and the junk (checksums, symbols, source
    /// dumps); an arm64 windows build must NOT beat the x64 one.
    #[test]
    fn pick_os_asset_prefers_windows_x64() {
        let a = |name: &str| {
            serde_json::json!({
                "name": name,
                "browser_download_url": format!("https://x/{name}"),
            })
        };
        let assets = vec![
            a("port-linux-x64.tar.gz"),
            a("port-macos-universal.dmg"),
            a("port-windows-arm64.zip"),
            a("port-windows-x64.zip"),
            a("port-windows-x64.zip.sha256"),
            a("port-windows-x64-symbols.zip"),
        ];
        assert_eq!(
            pick_asset(&assets, &WINDOWS_MARKS, X64_HIT, X64_COMPAT).as_deref(),
            Some("https://x/port-windows-x64.zip")
        );
        // The same listing on a linux host picks the linux tarball,
        // on macOS the universal dmg.
        assert_eq!(
            pick_asset(&assets, &LINUX_MARKS, X64_HIT, X64_COMPAT).as_deref(),
            Some("https://x/port-linux-x64.tar.gz")
        );
        assert_eq!(
            pick_asset(&assets, &MACOS_MARKS, ARM64_HIT, &[]).as_deref(),
            Some("https://x/port-macos-universal.dmg")
        );
        // No windows asset at all → the caller falls back to source.
        let none = vec![a("port-linux-x64.tar.gz"), a("port-windows.dmg")];
        assert_eq!(pick_asset(&none, &WINDOWS_MARKS, X64_HIT, X64_COMPAT), None);
        // A single unmarked-arch windows build still wins.
        let single = vec![a("port-linux.tar.gz"), a("port-windows.zip")];
        assert_eq!(
            pick_asset(&single, &WINDOWS_MARKS, X64_HIT, X64_COMPAT).as_deref(),
            Some("https://x/port-windows.zip")
        );
    }

    /// recvx-enhanced-port's actual listing — the only Windows
    /// builds are 32-bit (x86, runs on x64 via WoW64); the debug
    /// twin, the linux pair and the checksums file must not win.
    #[test]
    fn pick_os_asset_accepts_x86_only_windows() {
        let a = |name: &str| {
            serde_json::json!({
                "name": name,
                "browser_download_url": format!("https://x/{name}"),
            })
        };
        let assets = vec![
            a("recvx-enhanced-port-0.6.8-linux-i686-debug.tar.gz"),
            a("recvx-enhanced-port-0.6.8-linux-i686.tar.gz"),
            a("recvx-enhanced-port-0.6.8-windows-x86-debug.zip"),
            a("recvx-enhanced-port-0.6.8-windows-x86.zip"),
            a("recvx-server-0.6.8-linux-x86_64.tar.gz"),
            a("SHA256SUMS"),
        ];
        assert_eq!(
            pick_asset(&assets, &WINDOWS_MARKS, X64_HIT, X64_COMPAT).as_deref(),
            Some("https://x/recvx-enhanced-port-0.6.8-windows-x86.zip")
        );
        // On linux the same listing yields the x86_64 server tarball —
        // the i686 builds only score through the compat marker.
        assert_eq!(
            pick_asset(&assets, &LINUX_MARKS, X64_HIT, X64_COMPAT).as_deref(),
            Some("https://x/recvx-server-0.6.8-linux-x86_64.tar.gz")
        );
        // x64 still outranks x86 when a repo ships both.
        let both = vec![
            a("port-windows-x86.zip"),
            a("port-windows-x64.zip"),
        ];
        assert_eq!(
            pick_asset(&both, &WINDOWS_MARKS, X64_HIT, X64_COMPAT).as_deref(),
            Some("https://x/port-windows-x64.zip")
        );
    }

    /// Release picking: a stable tag beats an older AND a newer
    /// prerelease; prerelease-only listings still resolve (the
    /// recvx case — `releases/latest` 404'd and the caller fell
    /// back to the source zipball); drafts never qualify.
    #[test]
    fn pick_release_prefers_stable_allows_prerelease() {
        let r = |tag: &str, pre: bool, draft: bool| {
            serde_json::json!({"tag_name": tag, "prerelease": pre, "draft": draft})
        };
        // Listing order is newest-first.
        let mixed = vec![r("v0.6.8", true, false), r("v0.5.0", false, false)];
        assert_eq!(
            pick_release(&mixed).and_then(|v| v.get("tag_name")).and_then(|t| t.as_str()),
            Some("v0.5.0")
        );
        let pre_only = vec![r("v0.6.8", true, false), r("v0.6.7", true, false)];
        assert_eq!(
            pick_release(&pre_only).and_then(|v| v.get("tag_name")).and_then(|t| t.as_str()),
            Some("v0.6.8")
        );
        let drafts_only = vec![r("v1.0", true, true), r("v0.9", false, true)];
        assert!(pick_release(&drafts_only).is_none());
    }

    /// Play routing mirrors the emulation view: no session launches
    /// straight away, the running game's own card only un-dismisses
    /// the capture viewport, a different card queues behind a close
    /// request (the caller's confirm prompt).
    #[test]
    fn play_route_launch_undismiss_queue() {
        let mut v = DecompView::default();
        let dir_a = Path::new("C:/Decomps/a");
        let dir_b = Path::new("C:/Decomps/b");
        assert_eq!(v.play_route(dir_a), DecompPlayRoute::Launch);
        // A launch already in flight (rx parked) counts as live —
        // same dir un-dismisses, a different dir queues.
        let (_tx, rx) = mpsc::channel();
        v.launch_rx = Some(rx);
        v.session_dir = Some(dir_a.to_path_buf());
        v.viewport_dismissed = true;
        assert_eq!(v.play_route(dir_a), DecompPlayRoute::UnDismiss);
        assert_eq!(v.play_route(dir_b), DecompPlayRoute::QueuePending);
        let e = v.entries[0].clone();
        v.play_entry(&e, dir_a);
        assert!(!v.viewport_dismissed);
        // The queued game carries the resolved exe — seed the
        // inventory so dir_b has a binary to bind.
        v.installed_exes
            .insert(e.slug.clone(), vec![dir_b.join("game.exe")]);
        v.play_entry(&e, dir_b);
        assert_eq!(
            v.pending_launch.as_ref().map(|(d, _, exe)| (d.as_path(), exe.as_path())),
            Some((dir_b, dir_b.join("game.exe").as_path()))
        );
        // The close request is parked for the caller's confirm —
        // consumed exactly once.
        assert!(v.take_close_request());
        assert!(!v.take_close_request());
    }

    /// The ⇄ switch: dismissing the capture drops game-fullscreen
    /// so the app window comes back; toggling again un-dismisses.
    #[test]
    fn viewport_toggle_round_trip() {
        let mut v = DecompView::default();
        v.game_fs = true;
        v.toggle_viewport();
        assert!(v.viewport_dismissed);
        assert!(!v.game_fs);
        v.toggle_viewport();
        assert!(!v.viewport_dismissed);
    }

    /// Dismissing the capture also releases the input tunnel —
    /// neither fullscreen nor the tunnel has anything to drive once
    /// the list is back (same contract as the emulation view).
    #[test]
    fn dismiss_viewport_drops_fullscreen_and_tunnel() {
        let mut v = DecompView::default();
        v.game_fs = true;
        v.input_tun = true;
        v.toggle_viewport();
        assert!(v.viewport_dismissed);
        assert!(!v.game_fs);
        assert!(!v.input_tun);
    }

    /// The input-tunnel switch round-trips — the band's pointer
    /// icon and Ctrl+M share it.
    #[test]
    fn input_tunnel_toggles() {
        let mut v = DecompView::default();
        v.toggle_input_tunnel();
        assert!(v.input_tun);
        v.toggle_input_tunnel();
        assert!(!v.input_tun);
    }

    /// Entering game-fullscreen un-dismisses the viewport — the
    /// request alone can't mean fullscreen without the capture
    /// layer up.
    #[test]
    fn fullscreen_undismisses_viewport() {
        let mut v = DecompView::default();
        v.viewport_dismissed = true;
        v.toggle_fullscreen();
        assert!(v.game_fs);
        assert!(!v.viewport_dismissed);
        v.toggle_fullscreen();
        assert!(!v.game_fs);
    }

    /// find_exes picks the game binary — uninstallers are skipped
    /// and the shallowest executable wins (a launcher in a subdir
    /// loses to the game exe at the root); the full list feeds the
    /// multi-exe picker.
    #[test]
    fn find_exe_skips_uninstaller_prefers_shallow() {
        let dir = std::env::temp_dir().join(format!("decomp_findexe_{}", std::process::id()));
        let sub = dir.join("bin");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(dir.join("uninstall.exe"), b"x").unwrap();
        std::fs::write(sub.join("game.exe"), b"yy").unwrap();
        assert_eq!(
            find_exes(&dir).as_slice(),
            [sub.join("game.exe").as_path()]
        );
        std::fs::write(dir.join("game.exe"), b"zzz").unwrap();
        assert_eq!(
            find_exes(&dir).first().map(|p| p.as_path()),
            Some(dir.join("game.exe").as_path())
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Uninstall routing: an idle game surfaces a direct request
    /// (one-shot); the running game parks behind the close prompt
    /// and re-arms as a request only once its dir frees.
    #[test]
    fn uninstall_request_routes_and_settles() {
        let mut v = DecompView::default();
        let e = v.entries[0].clone();
        // Idle → direct request, consumed exactly once.
        v.request_uninstall(&e);
        assert_eq!(
            v.take_uninstall_request().map(|r| r.0),
            Some(e.slug.clone())
        );
        assert!(v.take_uninstall_request().is_none());
        // Running (or in-flight launch — session_dir is set at
        // launch start) → parked + close prompt instead.
        v.session_dir = install_dir(&e.slug);
        v.request_uninstall(&e);
        assert!(v.take_uninstall_request().is_none());
        assert!(v.pending_uninstall.is_some());
        assert!(v.take_close_request());
        // Dir still owned → no re-arm yet.
        v.settle_uninstall();
        assert!(v.take_uninstall_request().is_none());
        // Dir freed → the request surfaces for the delete prompt.
        v.session_dir = None;
        v.settle_uninstall();
        assert_eq!(
            v.take_uninstall_request().map(|r| r.0),
            Some(e.slug.clone())
        );
    }

    /// A confirmed uninstall drops a queued Play for the same dir —
    /// launching a deleted tree would just fail into the folder.
    #[test]
    fn uninstall_drops_queued_launch() {
        let mut v = DecompView::default();
        let e = v.entries[0].clone();
        let dir = install_dir(&e.slug).unwrap_or_else(|| PathBuf::from("decomp-noop"));
        v.pending_launch = Some((dir.clone(), e.name.clone(), dir.join("game.exe")));
        v.uninstall(&e.slug, &egui::Context::default());
        assert!(v.pending_launch.is_none());
        // The tree deletes on a worker — the slug is in flight.
        assert!(v.uninstalling.contains(&e.slug));
        assert!(v.uninstall_rx.is_some());
    }

    /// The Favorites tab gates on the slug set — a toggle adds and
    /// removes, and only favorited entries pass `tab_matches`.
    #[test]
    fn favorites_tab_matches_slug_set() {
        let mut v = DecompView::default();
        let e = v.entries[0].clone();
        let other = v.entries[1].clone();
        v.tab = DecompTab::Favorites;
        assert!(!v.tab_matches(&e));
        v.toggle_favorite(&e.slug);
        assert!(v.tab_matches(&e));
        assert!(!v.tab_matches(&other));
        assert!(v.favorites_dirty);
        v.toggle_favorite(&e.slug);
        assert!(!v.tab_matches(&e));
        // Kind tabs still gate on kind.
        v.tab = DecompTab::All;
        assert!(v.tab_matches(&e));
    }

    /// A multi-exe install with no saved choice opens the picker
    /// instead of launching — the picker then persists the choice
    /// and launches the selected play exe.
    #[test]
    fn multi_exe_play_opens_picker_then_launches() {
        let mut v = DecompView::default();
        let e = v.entries[0].clone();
        let dir = PathBuf::from("C:/Decomps/multi");
        v.installed_exes.insert(
            e.slug.clone(),
            vec![dir.join("game.exe"), dir.join("launcher.exe")],
        );
        v.play_entry(&e, &dir);
        // No launch yet — the modal owns the choice.
        assert!(v.launch_rx.is_none());
        let pk = v.exe_prompt.take().expect("picker opened");
        assert_eq!(pk.mode, PickerMode::Launch);
        assert_eq!(pk.exes.len(), 2);
        // Confirm with launcher selected → bins persist rel paths.
        let mut pk = pk;
        pk.launcher_idx = Some(1);
        v.picker_apply(pk);
        let bins = v.bins.get(&e.slug).expect("bins saved");
        assert_eq!(bins.play, "game.exe");
        assert_eq!(bins.launcher, "launcher.exe");
        assert!(v.bins_dirty);
        assert!(v.launch_rx.is_some());
    }

    /// A saved play choice skips the picker entirely, and the
    /// Launcher press binds the saved launcher exe — both launch
    /// straight into the capture session.
    #[test]
    fn saved_bins_drive_play_and_launcher() {
        let mut v = DecompView::default();
        let e = v.entries[0].clone();
        let dir = std::env::temp_dir().join(format!("decomp_bins_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("game.exe"), b"x").unwrap();
        std::fs::write(dir.join("setup.exe"), b"x").unwrap();
        v.bins.insert(
            e.slug.clone(),
            settings::DecompBins {
                play: "game.exe".into(),
                launcher: "setup.exe".into(),
            },
        );
        v.play_entry(&e, &dir);
        assert!(v.exe_prompt.is_none());
        assert!(v.launch_rx.is_some());
        // The Launcher press resolves `bins.launcher` — and never
        // becomes a captured session (setup tools spawn detached).
        assert_eq!(
            v.launcher_exe(&e, &dir).as_deref(),
            Some(dir.join("setup.exe").as_path())
        );
        v.launch_rx = None;
        v.session_dir = None;
        v.launch_launcher(&e, &dir);
        assert!(v.launch_rx.is_none());
        assert!(v.session.is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
