//! Linux media keys + now-playing via MPRIS (the `org.mpris.MediaPlayer2`
//! D-Bus interface) — the Linux counterpart of the Windows SMTC in
//! `taskbar`. Desktops (GNOME, KDE, …) grab the keyboard's media keys
//! (the laptop Fn-row play/next/prev) globally and forward them to the
//! active MPRIS player; a window never sees them as key events, focused
//! or not. Registering as a player is the only way they reach the app,
//! and the desktop's media widget shows the title/artist for free.
//!
//! Commands arrive on zbus's own thread, land in the same queue the
//! app drains in `logic()`, and wake the event loop with a repaint
//! request so they work while minimized.
#![cfg(all(unix, not(target_os = "macos")))]

use std::collections::HashMap;
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Arc, Mutex};

use eframe::egui;
use zbus::zvariant::{ObjectPath, OwnedValue, Value};

use crate::taskbar::{MediaCmd, NowPlaying, Status};

const PATH: &str = "/org/mpris/MediaPlayer2";
const BUS_NAME: &str = "org.mpris.MediaPlayer2.aes_oxide";

/// `PlaybackStatus` string for a status.
fn status_str(s: Status) -> &'static str {
    match s {
        Status::Playing => "Playing",
        Status::Paused => "Paused",
        Status::Stopped => "Stopped",
    }
}

/// MPRIS method name → command (Play/Pause/… are their own methods).
fn method_cmd(name: &str) -> Option<MediaCmd> {
    Some(match name {
        "PlayPause" => MediaCmd::PlayPause,
        "Play" => MediaCmd::Play,
        "Pause" => MediaCmd::Pause,
        "Stop" => MediaCmd::Stop,
        "Next" => MediaCmd::Next,
        "Previous" => MediaCmd::Prev,
        _ => return None,
    })
}

/// `xesam:`/`mpris:` metadata for the current track. Lengths are µs;
/// the track id only has to be a valid, per-track-stable object path.
fn metadata(np: &NowPlaying) -> HashMap<String, OwnedValue> {
    let mut m = HashMap::new();
    let mut put = |k: &str, v: Value<'_>| {
        if let Ok(v) = OwnedValue::try_from(v) {
            m.insert(k.to_string(), v);
        }
    };
    let id = if np.status == Status::Stopped {
        "/org/mpris/MediaPlayer2/TrackList/NoTrack".to_string()
    } else {
        // A hash keeps the path valid for any title characters.
        let mut h = std::collections::hash_map::DefaultHasher::new();
        std::hash::Hash::hash(&(&np.title, &np.artist, &np.album), &mut h);
        format!("/org/aes_oxide/track/t{:x}", std::hash::Hasher::finish(&h))
    };
    if let Ok(p) = ObjectPath::try_from(id) {
        put("mpris:trackid", Value::from(p));
    }
    if !np.title.is_empty() {
        put("xesam:title", Value::from(np.title.clone()));
    }
    if !np.artist.is_empty() {
        put("xesam:artist", Value::from(vec![np.artist.clone()]));
    }
    if !np.album.is_empty() {
        put("xesam:album", Value::from(np.album.clone()));
    }
    if np.duration > 0.0 {
        put("mpris:length", Value::from((np.duration * 1e6) as i64));
    }
    m
}

struct Shared {
    np: Mutex<NowPlaying>,
    tx: Mutex<Sender<MediaCmd>>,
    ctx: egui::Context,
}

impl Shared {
    fn send(&self, name: &str) {
        if let Some(c) = method_cmd(name) {
            let _ = self.tx.lock().map(|tx| tx.send(c));
            self.ctx.request_repaint();
        }
    }
    fn np(&self) -> NowPlaying {
        self.np.lock().map(|n| n.clone()).unwrap_or_else(|e| e.into_inner().clone())
    }
}

struct Root;

#[zbus::interface(name = "org.mpris.MediaPlayer2")]
impl Root {
    fn raise(&self) {}
    fn quit(&self) {}
    #[zbus(property)]
    fn can_quit(&self) -> bool {
        false
    }
    #[zbus(property)]
    fn can_raise(&self) -> bool {
        false
    }
    #[zbus(property)]
    fn has_track_list(&self) -> bool {
        false
    }
    #[zbus(property)]
    fn identity(&self) -> String {
        "AES Oxide".into()
    }
    /// Matches the shipped `aes-oxide.desktop` / app id.
    #[zbus(property)]
    fn desktop_entry(&self) -> String {
        "aes-oxide".into()
    }
    #[zbus(property)]
    fn supported_uri_schemes(&self) -> Vec<String> {
        Vec::new()
    }
    #[zbus(property)]
    fn supported_mime_types(&self) -> Vec<String> {
        Vec::new()
    }
}

struct Player(Arc<Shared>);

#[zbus::interface(name = "org.mpris.MediaPlayer2.Player")]
impl Player {
    fn play_pause(&self) {
        self.0.send("PlayPause");
    }
    fn play(&self) {
        self.0.send("Play");
    }
    fn pause(&self) {
        self.0.send("Pause");
    }
    fn stop(&self) {
        self.0.send("Stop");
    }
    fn next(&self) {
        self.0.send("Next");
    }
    fn previous(&self) {
        self.0.send("Previous");
    }
    fn seek(&self, _offset_us: i64) {}
    fn set_position(&self, _track: ObjectPath<'_>, _pos_us: i64) {}
    fn open_uri(&self, _uri: String) {}

    #[zbus(property)]
    fn playback_status(&self) -> String {
        status_str(self.0.np().status).into()
    }
    #[zbus(property)]
    fn metadata(&self) -> HashMap<String, OwnedValue> {
        metadata(&self.0.np())
    }
    #[zbus(property)]
    fn position(&self) -> i64 {
        (self.0.np().position * 1e6) as i64
    }
    #[zbus(property)]
    fn rate(&self) -> f64 {
        1.0
    }
    #[zbus(property)]
    fn minimum_rate(&self) -> f64 {
        1.0
    }
    #[zbus(property)]
    fn maximum_rate(&self) -> f64 {
        1.0
    }
    #[zbus(property)]
    fn volume(&self) -> f64 {
        1.0
    }
    #[zbus(property)]
    fn can_go_next(&self) -> bool {
        true
    }
    #[zbus(property)]
    fn can_go_previous(&self) -> bool {
        true
    }
    #[zbus(property)]
    fn can_play(&self) -> bool {
        true
    }
    #[zbus(property)]
    fn can_pause(&self) -> bool {
        true
    }
    #[zbus(property)]
    fn can_seek(&self) -> bool {
        false
    }
    #[zbus(property)]
    fn can_control(&self) -> bool {
        true
    }
}

pub struct Media {
    rx: Receiver<MediaCmd>,
    shared: Arc<Shared>,
    conn: Option<zbus::blocking::Connection>,
    /// Last state announced over PropertiesChanged.
    shown: Option<(Status, String, String, String, i64)>,
}

/// True once a player is registered on the session bus.
pub static ACTIVE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn connect(shared: &Arc<Shared>) -> zbus::Result<zbus::blocking::Connection> {
    let build = |name: String| -> zbus::Result<zbus::blocking::Connection> {
        zbus::blocking::connection::Builder::session()?
            .name(name)?
            .serve_at(PATH, Root)?
            .serve_at(PATH, Player(shared.clone()))?
            .build()
    };
    // A second running instance can't take the well-known name — MPRIS
    // allows a per-instance suffix.
    build(BUS_NAME.to_string())
        .or_else(|_| build(format!("{BUS_NAME}.instance{}", std::process::id())))
}

impl Media {
    pub fn install(cc: &eframe::CreationContext<'_>) -> Self {
        let (tx, rx) = std::sync::mpsc::channel();
        let shared = Arc::new(Shared {
            np: Mutex::new(NowPlaying {
                status: Status::Stopped,
                title: String::new(),
                artist: String::new(),
                album: String::new(),
                position: 0.0,
                duration: 0.0,
            }),
            tx: Mutex::new(tx),
            ctx: cc.egui_ctx.clone(),
        });
        // No session bus (bare X server, container) → keys stay
        // focus-only; nothing else depends on MPRIS.
        let conn = match connect(&shared) {
            Ok(c) => {
                ACTIVE.store(true, std::sync::atomic::Ordering::Relaxed);
                Some(c)
            }
            Err(e) => {
                crate::boot_mark(&format!("mpris unavailable: {e}"));
                None
            }
        };
        Self {
            rx,
            shared,
            conn,
            shown: None,
        }
    }

    pub fn take_commands(&self) -> Vec<MediaCmd> {
        self.rx.try_iter().collect()
    }

    pub fn update(&mut self, np: &NowPlaying) {
        if let Ok(mut cur) = self.shared.np.lock() {
            *cur = np.clone();
        }
        let key = (
            np.status,
            np.title.clone(),
            np.artist.clone(),
            np.album.clone(),
            (np.duration * 10.0) as i64,
        );
        if self.shown.as_ref() == Some(&key) {
            return;
        }
        self.shown = Some(key);
        let Some(conn) = &self.conn else {
            return;
        };
        if let Ok(iface) = conn.object_server().interface::<_, Player>(PATH) {
            let em = iface.signal_emitter();
            let p = iface.get();
            let _ = zbus::block_on(p.playback_status_changed(em));
            let _ = zbus::block_on(p.metadata_changed(em));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn np(status: Status) -> NowPlaying {
        NowPlaying {
            status,
            title: "It's All Good".into(),
            artist: "DMX".into(),
            album: "Flesh Of My Flesh".into(),
            position: 4.0,
            duration: 257.0,
        }
    }

    /// Every MPRIS transport method maps to the app's command.
    #[test]
    fn mpris_methods_map_to_commands() {
        assert_eq!(method_cmd("PlayPause"), Some(MediaCmd::PlayPause));
        assert_eq!(method_cmd("Next"), Some(MediaCmd::Next));
        assert_eq!(method_cmd("Previous"), Some(MediaCmd::Prev));
        assert_eq!(method_cmd("Stop"), Some(MediaCmd::Stop));
        assert_eq!(method_cmd("Seek"), None);
        assert_eq!(status_str(Status::Paused), "Paused");
    }

    /// Metadata carries a valid track id (any title characters) and µs
    /// length; stopped reports the spec's NoTrack id.
    #[test]
    fn metadata_is_spec_shaped() {
        let m = metadata(&np(Status::Playing));
        let id: ObjectPath<'_> = m["mpris:trackid"].clone().try_into().unwrap();
        assert!(id.as_str().starts_with("/org/aes_oxide/track/t"));
        let len: i64 = m["mpris:length"].clone().try_into().unwrap();
        assert_eq!(len, 257_000_000);
        let artists: Vec<String> = m["xesam:artist"].clone().try_into().unwrap();
        assert_eq!(artists, vec!["DMX".to_string()]);
        let stopped = metadata(&np(Status::Stopped));
        let id: ObjectPath<'_> = stopped["mpris:trackid"].clone().try_into().unwrap();
        assert_eq!(id.as_str(), "/org/mpris/MediaPlayer2/TrackList/NoTrack");
    }
}
