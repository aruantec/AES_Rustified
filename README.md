# AES Oxide

**AES Oxide is a Rust/egui port of [AES_Lacrima](https://github.com/aruantec/AES_Lacrima).**

AES stands for **"Aruan's Entertainment Software"**, formerly known as **@ES** in a small emulation
community. AES_Lacrima is a personal research project created with the Avalonia UI framework — this
port brings it to Rust with [egui](https://github.com/emilk/egui). It's by no means the perfect
project, but it helps me learn.

AES Oxide is a **multi-system emulator and multimedia player** in one app:

- **Built-in emulation** — its own emulator cores run inside the app, written from public hardware
  documentation: PlayStation (AruanPSX), Capcom CPS-1/2/3 arcade boards (AruanCPSX), NES,
  Super Nintendo with its cartridge coprocessors, Nintendo 64, Game Boy Advance and Nintendo 3DS
  (AruanNEX), and Mega Drive / Genesis and Sega 32X (AruanGEN). Games run in-process with save
  states, battery saves and debug tools; the 3DS and Nintendo 64 draw on your graphics card at up
  to 4x resolution. No console BIOS dumps or system files are needed: the PlayStation boots with
  **AES-PSX**, our own BIOS written from public hardware documentation (AruanBX), the GBA core
  brings its own BIOS functions, the 32X starts up with its own boot code, and the 3DS core runs
  the console's system services itself.
- **More systems through external emulators** — Xbox and Xbox 360, Dreamcast, PS2, PS3, PS4,
  GameCube, Wii, Wii U and Switch, plus RetroArch for PSP, Saturn and MAME arcade (and as the
  fallback for games a built-in core can't run): each launches in its emulator and is captured
  into the same view, with managed downloads and per-game settings. The Sega 32X section takes
  `.32x` files (plain, zipped or 7z, and `.bin` files with a 32X header); its RetroArch fallback
  card's "Download all cores" installs PicoDrive (the default, no BIOS needed) and BlastEm.
- **A game library** — section strips and cover grids, metadata and box-art lookup, per-game
  configuration.
- **A music and media player** — a cover-flow carousel and card grids for the music library, local
  folder scanning, online media playback (YouTube and friends via yt-dlp), playlist import/export,
  a metadata editor, an equalizer, and spectrum-driven shader backgrounds.

Some of the included shaders react to the music by using the player's spectrum data (`iChannel0`
is fed a 512-wide spectrum texture every frame).

## Screenshots

![Music view — cover-flow carousel, spectrum analyzer and album strip](screenshots/music-view.png)

![Audio settings — spectrum, ReplayGain and playback options](screenshots/settings.png)

![Shader view — spectrum-reactive background with the clock widget](screenshots/shader-view.png)

## Controls

### Global

| Key | Function |
|---|---|
| `F12` | Toggle fullscreen — entering is instant, exiting shows a confirmation prompt |
| `Esc` | Layered back-out: close prompt → close search → exit game-fullscreen → ask to close emulator → fullscreen prompt → navigate back → ask to exit the app (Main view) |
| `Backspace` | Back navigation |
| `Ctrl+F` | Focus search (album filter, item search, or the emulation pill) |
| `Ctrl+R` | Cycle repeat mode (Off → All → One) |
| Media keys | `⏯` play/pause · `⏹` stop · `⏭`/`⏮` next/previous track — active while the window is focused |

### Music view

| Key | Function |
|---|---|
| `←` `→` `↑` `↓` | Navigate the card grid / album strip |
| `Shift` + arrows | Reorder the selection (cards or albums) |
| `Ctrl+A` | Select all in the owning list |
| `Delete` | Delete the selection (with confirmation) |
| `Tab` | Cycle keyboard ownership between the album strip and the card grid |
| `Enter` | Activate like a double-click — open the album / play the track |
| `Alt` (clean tap) | Cycle the cover layout (carousel → vertical → horizontal) |
| `Ctrl` + `↑`/`↓` | Volume ±5% |
| `Ctrl` + `←`/`→` | Seek ∓5s / ±5s |
| `1`–`9` | Activate the numbered main-menu entries (Main view only) |

### Re/Decompilation view

A curated catalog of decomp, recomp and disassembly projects (zeldaret, n64decomp, pret, RSDK,
devilution and friends). Each card shows the game's box art (fetched once via the same image
pipeline that powers emulation covers, then cached under `Decomps/covers/`), install state,
and the band's refresh button checks `pushed_at` on every repo and flags updates. Install/Update
downloads the project's latest release build for your OS when it publishes one (DevilutionX,
OpenGOAL, Zelda64Recomp and friends ship real binaries); projects that don't publish releases
fall back to the source zipball — those still need the project's own toolchain and a baserom.
Installs land in `Decomps/` under the app data directory.

| Key | Function |
|---|---|
| `←` `→` `↑` `↓` | Navigate the project grid |
| `Enter` | Run the card's action — Install / Update / Open folder |
| `Esc` | Back to the main menu |

### Emulation view

| Key | Function |
|---|---|
| `←` `→` `↑` `↓` | Navigate the section strip / ROM card grid — the strip stays navigable while a game is captured |
| `Shift` + arrows | Reorder sections or ROMs |
| `Ctrl+A` | Select all on the owning list |
| `Delete` | Remove selected ROMs (with confirmation) |
| `Tab` | Cycle keyboard ownership between the section strip and the ROM grid — while capturing, switches back to the list |
| `Enter` | Open the selected section / launch the selected ROM — or return to the running game's capture |
| `Ctrl+S` | Switch between the capture viewport and the ROM list (the ⇄ band button) |
| `Ctrl+E` | Toggle capture fullscreen (same as double-clicking the capture) |
| `Ctrl+M` | Toggle the input tunnel — clicks/keys over the capture reach the emulator; `Esc` also releases it |
| `Ctrl+Q` | Ask to close the running emulator (same prompt as the power button) |
| `Esc` | Release the input tunnel → exit game-fullscreen → ask to close the emulator |
| `F12` | Application fullscreen |
| Double-click on capture | Toggle game-fullscreen (capture covers the whole screen) |

### Dialogs & widgets

| Key | Function |
|---|---|
| `Tab` / arrows | Move focus between dialog buttons |
| `Enter` | Run the focused dialog button |
| `Esc` | Close overlays and prompts (settings, tag editor, ROM editor, patches, custom config) |
| Arrows on a focused slider | Nudge the value (`Shift` = ×10 step) |

Text fields capture their own keys while focused — no shortcuts fire while typing.

## Built-in emulation cores

Some sections run their games inside AES itself instead of an external emulator. When a
built-in core can't run a game and no other handler is pinned for the section, AES falls back
to RetroArch (install the matching RetroArch core from the section card).

| Section | Core | What it needs |
|---|---|---|
| PSX | AruanPSX | Nothing — it boots with **AES-PSX**, our own built-in BIOS (AruanBX), written from public hardware documentation with no Sony code. BIOS dumps (`scph*.bin`) dropped in `Emulators\PSX\AruanPSX\bios` appear in the BIOS selector on the AruanPSX row |
| CPS1-3 | AruanCPSX | Nothing — CPS-1, CPS-2 and CPS-3 sets run as-is |
| NES | AruanNEX | Nothing |
| SNES | AruanNEX | Nothing for most games; see coprocessor firmware below |
| N64 | AruanNEX | Nothing — the console's boot ROM is not needed. Saves (EEPROM, SRAM, FlashRAM, Controller Pak) live in `Emulators\N64\AruanNEX\saves`; save files from another emulator that sit next to the ROM under the same name (`.eep`/`.eeprom`, `.sra`/`.ram`, `.fla`, `.mpk`/`.pak`) are imported on the first launch |
| 3DS | AruanNEX | Decrypted games (`.3ds`/`.cci`, `.cxi`, `.cia`, `.3dsx`) — no system files, firmware or console keys. Saves live in `Emulators\3DS\AruanNEX\saves` |
| GBA | AruanNEX | Nothing — no BIOS dump is needed. Saves (SRAM, Flash, EEPROM) live in `Emulators\GBA\AruanNEX\saves` and are detected automatically; a `.sav` file next to the ROM under the same name is imported on the first launch. The cartridge clock (e.g. Pokémon Ruby / Sapphire) follows your PC's local time |
| GENESIS | AruanGEN | Nothing — Mega Drive / Genesis cartridges (`.md`, `.gen`, `.bin`, `.smd`, plain or zipped) run as-is. Battery saves (SRAM, EEPROM) live in `Emulators\GENESIS\AruanGEN\saves`; a `.srm` (or `.sav`) file next to the ROM under the same name is imported on the first launch. 32X games belong in the Sega 32X section; SG-1000 games and `.7z` archives launch through RetroArch |
| 32X | AruanGEN | Nothing — 32X cartridges (`.32x`, `.bin` with a 32X header, plain or zipped) boot with AruanGEN's own start-up code; no BIOS is needed. Optionally, Sega's three boot ROMs (`32X_G_BIOS.BIN`, `32X_M_BIOS.BIN`, `32X_S_BIOS.BIN`, any case) dropped in `Emulators\32X\AruanGEN\bios` make **Real BIOS** available in the BIOS selector on the AruanGEN row (Built-in stays the default; if the files go missing the built-in start-up is used). Battery saves live in `Emulators\32X\AruanGEN\saves`; a `.srm` (or `.sav`) file next to the ROM under the same name is imported on the first launch. `.7z` archives launch through RetroArch |

**SNES coprocessor firmware.** A few SNES cartridge chips contain a program ROM of their own.
AruanNEX does not ship those images; dump them from your own cartridges and copy them into
`Emulators\SNES\AruanNEX\firmware` (under the app data folder) — AES loads every file in that
folder and hands it to the core. Expected file names:

| File | Chip | Games (examples) |
|---|---|---|
| `dsp1b.rom` | DSP-1 / 1A / 1B | Pilotwings, Super Mario Kart (also run without it, through a built-in fallback) |
| `dsp2.rom` | DSP-2 | Dungeon Master |
| `dsp3.rom` | DSP-3 | SD Gundam GX |
| `dsp4.rom` | DSP-4 | Top Gear 3000 |
| `st010.rom` | ST010 | F1 ROC II |
| `st011.rom` | ST011 | Hayazashi Nidan Morita Shougi |
| `cx4.rom` | Cx4 | Mega Man X2, Mega Man X3 |

Cartridge dumps that already carry the firmware appended after the game data work without a
separate file. SuperFX, SA-1, S-DD1, SPC7110, OBC1 and S-RTC games need no firmware.

In-game keys for the built-in cores: `F5` save state, `F7` load state, `F6` next slot,
`F9` debug dump (written to `%TEMP%`), `Ctrl+R` reset (NES / SNES / N64 / GBA / Genesis / 32X).
Right-click the game picture in any section for its options, including **Shader** to switch the
capture shader while playing.

GBA controls: `X` / `Z` (or the gamepad's East / South buttons) = A / B, `Q` / `W` = L / R,
`Enter` / `Backspace` = Start / Select, arrow keys or the d-pad to move.

Genesis and 32X controls: `A` / `Z` / `X` (or the gamepad's West / South / East buttons) = A / B / C,
`Q` / `S` / `W` (or the left shoulder / North / right shoulder buttons) = X / Y / Z,
`Enter` = Start, `Backspace` (or the gamepad's Select / Back) = Mode, arrow keys or the d-pad to
move. A 6-button pad is plugged in by default; right-click the game → **Controller** switches to a
3-button pad for the few early games that misread the extra buttons, and **Region** runs the game
as an NTSC-U, NTSC-J or PAL console (Auto follows the cartridge header). Both choices are kept per
game.

N64 controls: the arrow keys or the gamepad's left stick move the analog stick; `Z` / `A` = A / B,
`E` (or the left trigger) = Z, `Q` / `W` = L / R, `Enter` = Start, `I` `J` `K` `L` or the right
stick = the C buttons (`X` / `S` and the gamepad's East / North buttons are C-down / C-left), and
the gamepad's d-pad is the D-pad.

N64 picture options (right-click the game): **Internal Resolution** draws a sharper copy of every
frame for the screen while the game's own framebuffer stays at native resolution, so effects that
read it back keep working. The copy is drawn on your graphics card, so higher scales cost little;
without a usable graphics card the CPU draws it. **Auto** (the default) picks the highest scale
(up to 4x) that keeps the game at full speed on your PC and steps down when a scene gets heavy;
1x–4x fix the scale; **VI Filters** off drops the console's anti-alias/de-dither blur for a
crisper image.

N64 accessories (right-click the game → **Accessory**, saved per game; the section default is in
the Rendering panel): **Auto** plugs in the Rumble Pak, or the Controller Pak when the game saves
to one (no save chip on the cartridge, or your Controller Pak already holds saves);
**Controller Pak**, **Rumble Pak** and **None** pick one. The Rumble Pak vibrates your gamepad
(on/off and strength in the Rendering panel; Xbox-style pads on Windows). Controller Pak saves
are kept when you switch. Some games only look for a pak at start-up or in their options menu —
reset the game after switching if it doesn't notice.

3DS controls: the arrow keys or the gamepad's d-pad = D-pad, the left stick = circle pad;
`X` / `Z` / `S` / `A` (or the gamepad's East / South / North / West buttons) = A / B / X / Y,
`Q` / `W` = L / R, `Enter` / `Backspace` = Start / Select. The mouse is the stylus: hold the left
button on the touch screen (a double click there is a tap for the game, not fullscreen).

3DS options (right-click the game): **Screen Layout** (Top / Bottom, Large + Small Screen, Single
Screen, Side by Side, plus **Swap Screens** — one choice for every 3DS game, RetroArch included) and
**Internal Resolution** (Auto, the default, or 1x–4x). The 3DS draws on your graphics card; the
shaders it needs are compiled in the background and remembered per game
(`Emulators\3DS\AruanNEX\gpu_cache`), so a game doesn't stutter on effects it has shown before.
The first start of a game after a graphics-driver update can take a few seconds longer while
they're prepared.

## Build

- Compile: `cargo build --release`
- Binary: `target/release/AES-Oxide.exe`

Optional: **yt-dlp** for online media — manage it from *Settings → Libraries* and the app
downloads it into `%LOCALAPPDATA%\AES_Oxide\Tools` automatically (no PATH needed).

App data (settings, metadata/cover caches, stream cache, tools) lives under
`%LOCALAPPDATA%\AES_Oxide`.

## Disclaimer

This software is a personal research project made for **research and learning purposes
only**. It is not intended for production use or any commercial purpose.

This software is provided **"as is"**, without warranty of any kind, express or implied,
including but not limited to the warranties of merchantability, fitness for a particular
purpose and noninfringement. In no event shall the author be liable for any claim, damages
or other liability — whether in an action of contract, tort or otherwise — arising from,
out of or in connection with the software or the use or other dealings in the software.

**You, the user, are solely responsible for how you use this software** and for any
consequences of that use, including any damage caused directly or indirectly by the
software, and for ensuring your use complies with the laws and terms of service applicable
to you.