//! 3DS screen layouts for the RetroArch 3DS cores (the capture context
//! menu's "Screen Layout"). The cores expose the layout as a core option;
//! the choice is written to RetroArch's per-game options file
//! (`<frontend>/config/<corename>/<rom stem>.opt` — RetroArch prefers it
//! over the core-wide file when `game_specific_options` is on, its
//! default), so every game keeps its own layout. Core options are read
//! when content loads: a change applies the next time the game starts.
//!
//! Option keys and values are the cores' own (read from the cores and
//! the option files they write): Azahar uses short values, Citra and
//! Citra 2018 the full labels. Panda3DS has no layout option.

use std::path::{Path, PathBuf};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Layout {
    /// Top screen above the bottom one.
    Default,
    /// One screen only (the top, or the bottom when swapped).
    Single,
    /// The main screen large, the other small beside it.
    Large,
    SideBySide,
}

impl Layout {
    pub const ALL: [Layout; 4] = [Layout::Default, Layout::Single, Layout::Large, Layout::SideBySide];

    pub fn label(self) -> &'static str {
        match self {
            Layout::Default => "Top / Bottom",
            Layout::Single => "Single Screen",
            Layout::Large => "Large + Small Screen",
            Layout::SideBySide => "Side by Side",
        }
    }
}

/// How one core spells the layout options.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CoreLayout {
    /// RetroArch's options folder for the core — the library name the
    /// core reports, which is not always the .info corename ("Citra 2018"
    /// keeps its options under `Citra2018`).
    pub config_dir: &'static str,
    pub layout_key: &'static str,
    pub swap_key: &'static str,
    /// Values for `Layout::ALL`, in order.
    pub values: [&'static str; 4],
}

const SHORT: [&str; 4] = ["default", "single_screen", "large_screen", "side_by_side"];
const LABELS: [&str; 4] = ["Default Top-Bottom Screen", "Single Screen Only", "Large Screen, Small Screen", "Side by Side"];

/// The layout options of a core (by its buildbot id), None when it has
/// none (Panda3DS).
pub fn for_core(id: &str) -> Option<CoreLayout> {
    match id.to_ascii_lowercase().as_str() {
        "azahar_libretro" => Some(CoreLayout {
            config_dir: "Azahar",
            layout_key: "citra_layout_option",
            swap_key: "citra_swap_screen",
            values: SHORT,
        }),
        "citra_libretro" => Some(CoreLayout {
            config_dir: "Citra",
            layout_key: "citra_layout_option",
            swap_key: "citra_swap_screen",
            values: LABELS,
        }),
        "citra2018_libretro" => Some(CoreLayout {
            config_dir: "Citra2018",
            layout_key: "citra2018_layout_option",
            swap_key: "citra2018_swap_screen",
            values: LABELS,
        }),
        _ => None,
    }
}

/// RetroArch's per-game options file for `game` under core `corename`.
pub fn game_opt_path(frontend: &Path, corename: &str, game: &Path) -> PathBuf {
    let stem = game.file_stem().map_or_else(|| "game".into(), |s| s.to_string_lossy().into_owned());
    frontend.join("config").join(corename).join(format!("{stem}.opt"))
}

/// The core-wide options file (the per-game file starts as its copy).
pub fn core_opt_path(frontend: &Path, corename: &str) -> PathBuf {
    frontend.join("config").join(corename).join(format!("{corename}.opt"))
}

fn value_of(text: &str, key: &str) -> Option<String> {
    text.lines().find_map(|l| {
        let (k, v) = l.split_once('=')?;
        (k.trim() == key).then(|| v.trim().trim_matches('"').to_string())
    })
}

/// Current (layout, swapped) of a game: its own file, else the core-wide
/// one, else the defaults.
pub fn read(core: &CoreLayout, game_opt: &Path, core_opt: &Path) -> (Layout, bool) {
    let text = std::fs::read_to_string(game_opt).or_else(|_| std::fs::read_to_string(core_opt)).unwrap_or_default();
    let layout = value_of(&text, core.layout_key)
        .and_then(|v| core.values.iter().position(|c| c.eq_ignore_ascii_case(&v)))
        .map_or(Layout::Default, |i| Layout::ALL[i]);
    let swapped = value_of(&text, core.swap_key).is_some_and(|v| v.eq_ignore_ascii_case("bottom"));
    (layout, swapped)
}

/// Set `key = "value"` in an options text, keeping every other line.
fn set(text: &str, key: &str, value: &str) -> String {
    let line = format!("{key} = \"{value}\"");
    let mut found = false;
    let mut out: Vec<String> = text
        .lines()
        .map(|l| match l.split_once('=') {
            Some((k, _)) if k.trim() == key => {
                found = true;
                line.clone()
            }
            _ => l.to_string(),
        })
        .collect();
    if !found {
        out.push(line);
    }
    out.join("\n") + "\n"
}

/// Write the game's layout. RetroArch takes a per-game file INSTEAD of
/// the core-wide one, so a new file starts as a copy of the core's
/// options (the player's other settings carry over).
pub fn write(core: &CoreLayout, game_opt: &Path, core_opt: &Path, layout: Layout, swapped: bool) -> std::io::Result<()> {
    let base = std::fs::read_to_string(game_opt).or_else(|_| std::fs::read_to_string(core_opt)).unwrap_or_default();
    let i = Layout::ALL.iter().position(|&l| l == layout).unwrap_or(0);
    let text = set(&base, core.layout_key, core.values[i]);
    let text = set(&text, core.swap_key, if swapped { "Bottom" } else { "Top" });
    if let Some(dir) = game_opt.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(game_opt, text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cores_spell_the_layout_their_own_way() {
        assert_eq!(for_core("azahar_libretro").unwrap().values[2], "large_screen");
        assert_eq!(for_core("citra_libretro").unwrap().values[0], "Default Top-Bottom Screen");
        let c18 = for_core("citra2018_libretro").unwrap();
        assert_eq!((c18.layout_key, c18.config_dir), ("citra2018_layout_option", "Citra2018"));
        assert_eq!(for_core("panda3ds_libretro"), None);
    }

    #[test]
    fn per_game_file_starts_from_the_core_options_and_round_trips() {
        let dir = std::env::temp_dir().join(format!("aes_3ds_layout_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let core = for_core("azahar_libretro").unwrap();
        let core_opt = core_opt_path(&dir, "Azahar");
        std::fs::create_dir_all(core_opt.parent().unwrap()).unwrap();
        std::fs::write(&core_opt, "citra_layout_option = \"default\"\ncitra_swap_screen = \"Top\"\ncitra_use_hw_renderer = \"enabled\"\n").unwrap();
        let game = PathBuf::from("F:/roms/Star Fox 64 3D (USA).cci");
        let game_opt = game_opt_path(&dir, "Azahar", &game);
        assert!(game_opt.ends_with("config/Azahar/Star Fox 64 3D (USA).opt"));
        assert_eq!(read(&core, &game_opt, &core_opt), (Layout::Default, false));
        write(&core, &game_opt, &core_opt, Layout::SideBySide, true).unwrap();
        assert_eq!(read(&core, &game_opt, &core_opt), (Layout::SideBySide, true));
        let text = std::fs::read_to_string(&game_opt).unwrap();
        assert!(text.contains("citra_use_hw_renderer = \"enabled\""), "other options carried over");
        assert!(text.contains("citra_layout_option = \"side_by_side\""));
        // The core-wide file is untouched: other games keep theirs.
        assert!(std::fs::read_to_string(&core_opt).unwrap().contains("\"default\""));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
