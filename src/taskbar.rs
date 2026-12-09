//! Shell media integration (ported from AES_Lacrima): System Media
//! Transport Controls — the OS routes keyboard media keys to the active
//! session even while the window is unfocused or minimized, and shows
//! the media flyout with title/artist/position — plus the taskbar
//! button's thumbnail toolbar (previous / play-pause / next) and its
//! playback progress bar.
//!
//! Commands from every source land in one queue the app drains in
//! `logic()`, so they work while minimized too (eframe skips `ui()`
//! then). On Linux the same `Media` API is MPRIS (`crate::mpris`);
//! elsewhere it is a no-op.

/// A transport command from SMTC (media keys, flyout) or a thumbnail
/// toolbar button.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MediaCmd {
    PlayPause,
    Play,
    Pause,
    Stop,
    Next,
    Prev,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Stopped,
    Playing,
    Paused,
}

/// What the shell should show — rebuilt by the app each tick; the
/// integration only touches the OS when something changed.
#[derive(Clone, Debug, PartialEq)]
pub struct NowPlaying {
    pub status: Status,
    pub title: String,
    pub artist: String,
    pub album: String,
    /// Seconds.
    pub position: f64,
    pub duration: f64,
}

/// Taskbar progress for `np`: `None` hides the bar (stopped, or a
/// stream with no known duration); otherwise `(paused, permille)` —
/// paused draws the bar yellow like media players do.
pub fn taskbar_progress(np: &NowPlaying) -> Option<(bool, u64)> {
    if np.status == Status::Stopped || !(np.duration > 0.0) {
        return None;
    }
    let f = (np.position / np.duration).clamp(0.0, 1.0);
    Some((np.status == Status::Paused, (f * 1000.0).round() as u64))
}

#[cfg(windows)]
pub use imp::Media;

#[cfg(all(unix, not(target_os = "macos")))]
pub use crate::mpris::Media;

#[cfg(not(any(windows, all(unix, not(target_os = "macos")))))]
pub struct Media;

#[cfg(not(any(windows, all(unix, not(target_os = "macos")))))]
impl Media {
    pub fn install(_cc: &eframe::CreationContext<'_>) -> Self {
        Media
    }
    pub fn take_commands(&self) -> Vec<MediaCmd> {
        Vec::new()
    }
    pub fn update(&mut self, _np: &NowPlaying) {}
}

/// True once SMTC owns the media keys — the legacy key polling must
/// then stay off or every press would fire twice.
pub fn smtc_active() -> bool {
    #[cfg(windows)]
    {
        imp::SMTC_ACTIVE.load(std::sync::atomic::Ordering::Relaxed)
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        crate::mpris::ACTIVE.load(std::sync::atomic::Ordering::Relaxed)
    }
    #[cfg(not(any(windows, all(unix, not(target_os = "macos")))))]
    {
        false
    }
}

#[cfg(all(test, windows))]
mod imp_test_hooks {
    use windows::Win32::Foundation::HWND;

    /// Everything `Media::install`/`update` does to the OS, minus the
    /// window subclass, reporting the first failure.
    pub fn bring_up(hwnd: HWND) -> Result<(), String> {
        super::imp::bring_up(hwnd)
    }
}

#[cfg(windows)]
mod imp {
    use super::{MediaCmd, NowPlaying, Status};
    use eframe::egui;
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
    use std::sync::{Mutex, OnceLock};
    use std::time::{Duration, Instant};
    use windows::core::{w, HSTRING};
    use windows::Foundation::{TimeSpan, TypedEventHandler};
    use windows::Media::{
        MediaPlaybackStatus, MediaPlaybackType, SystemMediaTransportControls,
        SystemMediaTransportControlsButton, SystemMediaTransportControlsButtonPressedEventArgs,
        SystemMediaTransportControlsTimelineProperties,
    };
    use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
    use windows::Win32::Graphics::Gdi::{CreateBitmap, DeleteObject, HGDIOBJ};
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED,
    };
    use windows::Win32::System::WinRT::ISystemMediaTransportControlsInterop;
    use windows::Win32::UI::Shell::{
        DefSubclassProc, ITaskbarList3, SetWindowSubclass, TaskbarList, THBF_ENABLED,
        THB_FLAGS, THB_ICON, THB_TOOLTIP, THUMBBUTTON, TBPF_NOPROGRESS, TBPF_NORMAL,
        TBPF_PAUSED,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateIconIndirect, GetSystemMetrics, RegisterWindowMessageW, HICON, ICONINFO,
        SM_CXSMICON, WM_COMMAND,
    };

    pub(super) static SMTC_ACTIVE: AtomicBool = AtomicBool::new(false);
    static QUEUE: Mutex<Vec<MediaCmd>> = Mutex::new(Vec::new());
    static CTX: OnceLock<egui::Context> = OnceLock::new();
    /// "TaskbarButtonCreated" — thumbnail buttons may only be added
    /// after Explorer announces the button (and again if it restarts).
    static BUTTON_CREATED_MSG: AtomicU32 = AtomicU32::new(0);
    static NEED_BUTTONS: AtomicBool = AtomicBool::new(false);

    const THBN_CLICKED: usize = 0x1800;
    const ID_PREV: u32 = 1;
    const ID_PLAY: u32 = 2;
    const ID_NEXT: u32 = 3;

    fn push(cmd: MediaCmd) {
        QUEUE.lock().unwrap_or_else(|p| p.into_inner()).push(cmd);
        if let Some(c) = CTX.get() {
            c.request_repaint();
        }
    }

    unsafe extern "system" fn proc(
        hwnd: HWND,
        umsg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
        _id: usize,
        _data: usize,
    ) -> LRESULT {
        let created = BUTTON_CREATED_MSG.load(Ordering::Relaxed);
        if created != 0 && umsg == created {
            NEED_BUTTONS.store(true, Ordering::Relaxed);
            if let Some(c) = CTX.get() {
                c.request_repaint();
            }
        } else if umsg == WM_COMMAND && (wparam.0 >> 16) & 0xFFFF == THBN_CLICKED {
            let cmd = match (wparam.0 & 0xFFFF) as u32 {
                ID_PREV => Some(MediaCmd::Prev),
                ID_PLAY => Some(MediaCmd::PlayPause),
                ID_NEXT => Some(MediaCmd::Next),
                _ => None,
            };
            if let Some(c) = cmd {
                push(c);
                return LRESULT(0);
            }
        }
        unsafe { DefSubclassProc(hwnd, umsg, wparam, lparam) }
    }

    /// Thumbnail-toolbar icons, rasterized white like the transport's
    /// own glyphs.
    struct Icons {
        prev: HICON,
        play: HICON,
        pause: HICON,
        next: HICON,
    }

    pub struct Media {
        hwnd: HWND,
        smtc: Option<SystemMediaTransportControls>,
        taskbar: Option<ITaskbarList3>,
        icons: Option<Icons>,
        buttons_added: bool,
        shown_status: Option<Status>,
        shown_meta: Option<(String, String, String)>,
        shown_progress: Option<Option<(bool, u64)>>,
        timeline_at: Option<Instant>,
        shown_position: f64,
    }

    impl Media {
        pub fn install(cc: &eframe::CreationContext<'_>) -> Self {
            use raw_window_handle::{HasWindowHandle, RawWindowHandle};
            let _ = CTX.set(cc.egui_ctx.clone());
            let hwnd = match cc.window_handle().map(|h| h.as_raw()) {
                Ok(RawWindowHandle::Win32(w)) => HWND(w.hwnd.get() as *mut core::ffi::c_void),
                _ => HWND::default(),
            };
            let mut m = Media {
                hwnd,
                smtc: None,
                taskbar: None,
                icons: None,
                buttons_added: false,
                shown_status: None,
                shown_meta: None,
                shown_progress: None,
                timeline_at: None,
                shown_position: -1.0,
            };
            if hwnd.0.is_null() {
                return m;
            }
            // winit's main thread is normally already an STA (OLE drag
            // and drop); this is a harmless no-op then.
            let _ = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
            BUTTON_CREATED_MSG.store(
                unsafe { RegisterWindowMessageW(w!("TaskbarButtonCreated")) },
                Ordering::Relaxed,
            );
            let _ = unsafe { SetWindowSubclass(hwnd, Some(proc), 0xA25_7A5B, 0) };
            m.taskbar = unsafe { CoCreateInstance(&TaskbarList, None, CLSCTX_INPROC_SERVER) }
                .ok()
                .filter(|t: &ITaskbarList3| unsafe { t.HrInit() }.is_ok());
            m.icons = make_icons();
            // The button may already exist (the message raced the
            // subclass install) — adding again is rejected harmlessly.
            NEED_BUTTONS.store(true, Ordering::Relaxed);
            m.smtc = start_smtc(hwnd).ok();
            SMTC_ACTIVE.store(m.smtc.is_some(), Ordering::Relaxed);
            m
        }

        pub fn take_commands(&self) -> Vec<MediaCmd> {
            std::mem::take(&mut *QUEUE.lock().unwrap_or_else(|p| p.into_inner()))
        }

        pub fn update(&mut self, np: &NowPlaying) {
            if self.hwnd.0.is_null() {
                return;
            }
            if NEED_BUTTONS.swap(false, Ordering::Relaxed) {
                self.add_buttons(np.status);
            }
            let status_changed = self.shown_status != Some(np.status);
            if status_changed {
                self.shown_status = Some(np.status);
                if let (Some(tb), Some(ic)) = (&self.taskbar, &self.icons) {
                    if self.buttons_added {
                        let b = [play_button(ic, np.status)];
                        let _ = unsafe { tb.ThumbBarUpdateButtons(self.hwnd, &b) };
                    }
                }
                if let Some(s) = &self.smtc {
                    let _ = s.SetPlaybackStatus(match np.status {
                        Status::Playing => MediaPlaybackStatus::Playing,
                        Status::Paused => MediaPlaybackStatus::Paused,
                        Status::Stopped => MediaPlaybackStatus::Stopped,
                    });
                }
            }
            let meta = (np.title.clone(), np.artist.clone(), np.album.clone());
            if self.shown_meta.as_ref() != Some(&meta) {
                if let Some(s) = &self.smtc {
                    let _ = set_display(s, &meta);
                }
                self.shown_meta = Some(meta);
            }
            let progress = super::taskbar_progress(np);
            if self.shown_progress != Some(progress) {
                if let Some(tb) = &self.taskbar {
                    unsafe {
                        match progress {
                            None => {
                                let _ = tb.SetProgressState(self.hwnd, TBPF_NOPROGRESS);
                            }
                            Some((paused, pm)) => {
                                let _ = tb.SetProgressState(
                                    self.hwnd,
                                    if paused { TBPF_PAUSED } else { TBPF_NORMAL },
                                );
                                let _ = tb.SetProgressValue(self.hwnd, pm, 1000);
                            }
                        }
                    }
                }
                self.shown_progress = Some(progress);
            }
            // Flyout timeline: on status changes, seeks, and ~1/s.
            let jumped = (np.position - self.shown_position).abs() > 2.0;
            let due = self
                .timeline_at
                .is_none_or(|t| t.elapsed() >= Duration::from_secs(1));
            if let Some(s) = &self.smtc {
                if np.duration > 0.0 && (status_changed || jumped || due) {
                    let _ = set_timeline(s, np.position, np.duration);
                    self.timeline_at = Some(Instant::now());
                    self.shown_position = np.position;
                }
            }
        }

        fn add_buttons(&mut self, status: Status) {
            let (Some(tb), Some(ic)) = (&self.taskbar, &self.icons) else {
                return;
            };
            let buttons = [
                button(ID_PREV, ic.prev, "Previous"),
                play_button(ic, status),
                button(ID_NEXT, ic.next, "Next"),
            ];
            let added = unsafe { tb.ThumbBarAddButtons(self.hwnd, &buttons) }.is_ok();
            // Already added (e.g. the startup pre-arm after the real
            // announcement) — refresh instead.
            if !added && self.buttons_added {
                let _ = unsafe { tb.ThumbBarUpdateButtons(self.hwnd, &buttons) };
            }
            self.buttons_added |= added;
            // A re-created taskbar button lost its progress state.
            self.shown_progress = None;
        }
    }

    fn button(id: u32, icon: HICON, tip: &str) -> THUMBBUTTON {
        let mut b = THUMBBUTTON {
            dwMask: THB_ICON | THB_TOOLTIP | THB_FLAGS,
            iId: id,
            hIcon: icon,
            dwFlags: THBF_ENABLED,
            ..Default::default()
        };
        for (d, s) in b.szTip.iter_mut().zip(tip.encode_utf16().take(259)) {
            *d = s;
        }
        b
    }

    fn play_button(ic: &Icons, status: Status) -> THUMBBUTTON {
        if status == Status::Playing {
            button(ID_PLAY, ic.pause, "Pause")
        } else {
            button(ID_PLAY, ic.play, "Play")
        }
    }

    fn start_smtc(hwnd: HWND) -> windows::core::Result<SystemMediaTransportControls> {
        let interop = windows::core::factory::<
            SystemMediaTransportControls,
            ISystemMediaTransportControlsInterop,
        >()?;
        let smtc: SystemMediaTransportControls = unsafe { interop.GetForWindow(hwnd)? };
        smtc.SetIsEnabled(true)?;
        smtc.SetIsPlayEnabled(true)?;
        smtc.SetIsPauseEnabled(true)?;
        smtc.SetIsStopEnabled(true)?;
        smtc.SetIsNextEnabled(true)?;
        smtc.SetIsPreviousEnabled(true)?;
        smtc.SetPlaybackStatus(MediaPlaybackStatus::Closed)?;
        smtc.ButtonPressed(&TypedEventHandler::<
            SystemMediaTransportControls,
            SystemMediaTransportControlsButtonPressedEventArgs,
        >::new(|_, args| {
            if let Some(a) = args.as_ref() {
                let cmd = match a.Button()? {
                    SystemMediaTransportControlsButton::Play => Some(MediaCmd::Play),
                    SystemMediaTransportControlsButton::Pause => Some(MediaCmd::Pause),
                    SystemMediaTransportControlsButton::Stop => Some(MediaCmd::Stop),
                    SystemMediaTransportControlsButton::Next => Some(MediaCmd::Next),
                    SystemMediaTransportControlsButton::Previous => Some(MediaCmd::Prev),
                    _ => None,
                };
                if let Some(c) = cmd {
                    push(c);
                }
            }
            Ok(())
        }))?;
        Ok(smtc)
    }

    fn set_display(
        s: &SystemMediaTransportControls,
        (title, artist, album): &(String, String, String),
    ) -> windows::core::Result<()> {
        let du = s.DisplayUpdater()?;
        du.SetType(MediaPlaybackType::Music)?;
        let mp = du.MusicProperties()?;
        mp.SetTitle(&HSTRING::from(title.as_str()))?;
        mp.SetArtist(&HSTRING::from(artist.as_str()))?;
        mp.SetAlbumTitle(&HSTRING::from(album.as_str()))?;
        du.Update()
    }

    fn set_timeline(
        s: &SystemMediaTransportControls,
        position: f64,
        duration: f64,
    ) -> windows::core::Result<()> {
        let ts = |secs: f64| TimeSpan {
            Duration: (secs.max(0.0) * 10_000_000.0) as i64,
        };
        let tl = SystemMediaTransportControlsTimelineProperties::new()?;
        tl.SetStartTime(ts(0.0))?;
        tl.SetMinSeekTime(ts(0.0))?;
        tl.SetEndTime(ts(duration))?;
        tl.SetMaxSeekTime(ts(duration))?;
        tl.SetPosition(ts(position.min(duration)))?;
        s.UpdateTimelineProperties(&tl)
    }

    #[cfg(test)]
    pub(super) fn bring_up(hwnd: HWND) -> Result<(), String> {
        let _ = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        let smtc = start_smtc(hwnd).map_err(|e| format!("SMTC: {e}"))?;
        set_display(&smtc, &("Title".into(), "Artist".into(), "Album".into()))
            .map_err(|e| format!("display: {e}"))?;
        set_timeline(&smtc, 12.0, 200.0).map_err(|e| format!("timeline: {e}"))?;
        smtc.SetPlaybackStatus(MediaPlaybackStatus::Playing)
            .map_err(|e| format!("status: {e}"))?;
        make_icons().ok_or("icons")?;
        let tb: ITaskbarList3 = unsafe { CoCreateInstance(&TaskbarList, None, CLSCTX_INPROC_SERVER) }
            .map_err(|e| format!("taskbar: {e}"))?;
        unsafe { tb.HrInit() }.map_err(|e| format!("HrInit: {e}"))?;
        Ok(())
    }

    fn make_icons() -> Option<Icons> {
        let size = unsafe { GetSystemMetrics(SM_CXSMICON) }.clamp(16, 64);
        Some(Icons {
            prev: icon(size, &super::glyph_prev)?,
            play: icon(size, &super::glyph_play)?,
            pause: icon(size, &super::glyph_pause)?,
            next: icon(size, &super::glyph_next)?,
        })
    }

    /// White glyph → 32bpp alpha icon (straight BGRA + empty mask).
    fn icon(size: i32, draw: &dyn Fn(&mut tiny_skia::Pixmap)) -> Option<HICON> {
        let mut pm = tiny_skia::Pixmap::new(size as u32, size as u32)?;
        draw(&mut pm);
        let bgra: Vec<u8> = pm
            .pixels()
            .iter()
            .flat_map(|p| {
                let c = p.demultiply();
                [c.blue(), c.green(), c.red(), c.alpha()]
            })
            .collect();
        let mask = vec![0u8; ((size as usize + 15) / 16) * 2 * size as usize];
        unsafe {
            let color = CreateBitmap(size, size, 1, 32, Some(bgra.as_ptr().cast()));
            let mask_bm = CreateBitmap(size, size, 1, 1, Some(mask.as_ptr().cast()));
            let info = ICONINFO {
                fIcon: true.into(),
                xHotspot: 0,
                yHotspot: 0,
                hbmMask: mask_bm,
                hbmColor: color,
            };
            let icon = CreateIconIndirect(&info).ok();
            let _ = DeleteObject(HGDIOBJ(color.0));
            let _ = DeleteObject(HGDIOBJ(mask_bm.0));
            icon
        }
    }
}

// --- Thumbnail button glyphs (unit square scaled to the pixmap) -----

fn fill(pm: &mut tiny_skia::Pixmap, path: Option<tiny_skia::Path>) {
    let Some(path) = path else { return };
    let mut paint = tiny_skia::Paint::default();
    paint.set_color_rgba8(255, 255, 255, 255);
    paint.anti_alias = true;
    let n = pm.width() as f32;
    pm.fill_path(
        &path,
        &paint,
        tiny_skia::FillRule::Winding,
        tiny_skia::Transform::from_scale(n, n),
        None,
    );
}

fn tri(a: (f32, f32), b: (f32, f32), c: (f32, f32)) -> Option<tiny_skia::Path> {
    let mut p = tiny_skia::PathBuilder::new();
    p.move_to(a.0, a.1);
    p.line_to(b.0, b.1);
    p.line_to(c.0, c.1);
    p.close();
    p.finish()
}

fn bar(x0: f32, x1: f32) -> Option<tiny_skia::Path> {
    tiny_skia::Rect::from_ltrb(x0, 0.22, x1, 0.78).map(tiny_skia::PathBuilder::from_rect)
}

#[cfg_attr(not(windows), allow(dead_code))]
fn glyph_play(pm: &mut tiny_skia::Pixmap) {
    fill(pm, tri((0.30, 0.18), (0.30, 0.82), (0.82, 0.5)));
}

#[cfg_attr(not(windows), allow(dead_code))]
fn glyph_pause(pm: &mut tiny_skia::Pixmap) {
    fill(pm, bar(0.26, 0.42));
    fill(pm, bar(0.58, 0.74));
}

#[cfg_attr(not(windows), allow(dead_code))]
fn glyph_next(pm: &mut tiny_skia::Pixmap) {
    fill(pm, tri((0.20, 0.22), (0.20, 0.78), (0.62, 0.5)));
    fill(pm, bar(0.66, 0.78));
}

#[cfg_attr(not(windows), allow(dead_code))]
fn glyph_prev(pm: &mut tiny_skia::Pixmap) {
    fill(pm, tri((0.80, 0.22), (0.80, 0.78), (0.38, 0.5)));
    fill(pm, bar(0.22, 0.34));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn np(status: Status, pos: f64, dur: f64) -> NowPlaying {
        NowPlaying {
            status,
            title: String::new(),
            artist: String::new(),
            album: String::new(),
            position: pos,
            duration: dur,
        }
    }

    /// The taskbar bar mirrors playback: hidden when stopped or the
    /// duration is unknown (live streams), green while playing, yellow
    /// (paused) while paused, clamped to 0..1000.
    #[test]
    fn taskbar_progress_mirrors_playback() {
        assert_eq!(taskbar_progress(&np(Status::Stopped, 10.0, 100.0)), None);
        assert_eq!(taskbar_progress(&np(Status::Playing, 10.0, 0.0)), None);
        assert_eq!(taskbar_progress(&np(Status::Playing, 25.0, 100.0)), Some((false, 250)));
        assert_eq!(taskbar_progress(&np(Status::Paused, 50.0, 100.0)), Some((true, 500)));
        assert_eq!(taskbar_progress(&np(Status::Playing, 130.0, 100.0)), Some((false, 1000)));
        assert_eq!(taskbar_progress(&np(Status::Playing, f64::NAN, f64::NAN)), None);
    }

    /// The button glyphs actually draw (opaque centre, clear corner).
    #[test]
    fn thumbnail_glyphs_rasterize() {
        for g in [glyph_play, glyph_pause, glyph_next, glyph_prev] {
            let mut pm = tiny_skia::Pixmap::new(20, 20).unwrap();
            g(&mut pm);
            let a = |x: u32, y: u32| pm.pixel(x, y).unwrap().alpha();
            assert_eq!(a(0, 0), 0, "corner stays clear");
            let n = pm.pixels().iter().filter(|p| p.alpha() > 200).count();
            assert!(n >= 30, "glyph drew only {n} opaque px");
        }
    }
}

/// Real-OS bring-up against a genuine top-level window: SMTC binds to
/// it, accepts metadata/timeline/status, the taskbar COM object starts,
/// and the thumbnail icons build — the same calls `Media` makes.
#[cfg(all(test, windows))]
mod os_tests {
    use super::imp_test_hooks::*;

    #[test]
    fn smtc_and_taskbar_bring_up_on_a_real_window() {
        use windows::core::w;
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, WINDOW_EX_STYLE, WS_OVERLAPPEDWINDOW,
        };
        let hwnd = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("STATIC"),
                w!("AES media test"),
                WS_OVERLAPPEDWINDOW,
                0,
                0,
                200,
                100,
                None,
                None,
                None,
                None,
            )
        }
        .expect("test window");
        let r = bring_up(hwnd);
        unsafe {
            let _ = DestroyWindow(hwnd);
        }
        r.expect("SMTC/taskbar bring-up");
    }
}
