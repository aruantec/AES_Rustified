//! Stream-link resolves for URL items — cached, shared and prefetched.
//!
//! A yt-dlp resolve is a 2–4 s process run, more when the lead
//! extractor profile misses and the chain falls through. Resolved
//! googlevideo links stay valid until their `expire=` timestamp
//! (~6 h), so they are kept per item (memory + `stream_urls.json`,
//! surviving restarts) and probed before reuse — they are IP-bound and
//! can die early. Concurrent resolves of one item share a single run:
//! a play that lands while the prefetch of that item is still running
//! waits for it instead of spawning a second yt-dlp.

use crate::ytdlp::{self, ExtractorProfile};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};

/// Symphonia has no Opus decoder, so `bestaudio` (YT's webm/opus) is
/// useless to us — prefer m4a/AAC, then any non-opus direct-progressive
/// stream (protocol^=http also excludes HLS/DASH manifests symphonia
/// can't parse). `best` muxed last resort.
const SELECTOR: &str =
    "ba[ext=m4a][protocol^=http]/ba[acodec!=opus][protocol^=http]/b[protocol^=http]";

/// Audio-only resolve order. The android_music family serves audio-only
/// itags without the sign-in gate that now hits the web/tv default
/// clients — it leads by default (bot-checked IPs fail Default
/// entirely); Default is the retry, Unrestricted last.
const PROFILES: [ExtractorProfile; 3] = [
    ExtractorProfile::AndroidMusic,
    ExtractorProfile::Default,
    ExtractorProfile::Unrestricted,
];

/// A cached link must outlive the track by this much — seeks and
/// reconnects keep using it until every byte is in the stream cache.
const EXPIRY_SLACK_SECS: u64 = 15 * 60;

/// Probe attempts for a cached link (a warm edge answers the first).
const PROBE_ATTEMPTS: u32 = 2;

/// Resolved googlevideo urls carry `mime=audio%2F…` for audio-only
/// streams and `mime=video%2F…` for muxed — the latter's embedded
/// track can be HE-AAC, which symphonia can't decode, so audio-only
/// results are strongly preferred.
/// Decodable-audio check on a resolved googlevideo URL: the mime must
/// be audio/* AND not webm — webm audio itags are Opus, which
/// symphonia has no decoder for (a "resolves fine, plays nothing"
/// failure; the muxed `b` fallback carries mp4/AAC instead).
pub fn is_audio_mime(url: &str) -> bool {
    url.contains("mime=audio") && !url.contains("webm")
}

fn query_u64(url: &str, key: &str) -> Option<u64> {
    url.split(&['?', '&'][..])
        .find_map(|p| p.strip_prefix(key)?.strip_prefix('='))
        .and_then(|v| v.parse().ok())
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Whether a resolved link may be reused at `now`: it carries
/// `expire=` and outlives the track (`dur=`) plus the slack.
fn reusable(stream: &str, now: u64) -> bool {
    let Some(expire) = query_u64(stream, "expire") else {
        return false;
    };
    let dur = crate::audio::stream_cache::stream_dur_secs(stream).unwrap_or(0.0) as u64;
    expire > now + dur + EXPIRY_SLACK_SECS
}

/// The resolve chain, `one(selector, profile)` being a single yt-dlp
/// run. Tries the audio profiles starting at `lead` (the one that last
/// produced audio) and returns the stream plus the profile index that
/// produced an audio-only hit. A non-audio first hit still survives as
/// the muxed fallback; `b` under Default/Unrestricted is the last
/// resort.
fn pick_stream(
    lead: usize,
    one: impl Fn(&str, ExtractorProfile) -> Option<String>,
) -> Option<(String, Option<usize>)> {
    let mut fallback = None;
    for k in 0..PROFILES.len() {
        let i = (lead + k) % PROFILES.len();
        match one(SELECTOR, PROFILES[i]) {
            Some(u) if is_audio_mime(&u) => return Some((u, Some(i))),
            Some(u) => {
                fallback.get_or_insert(u);
            }
            None => {}
        }
    }
    fallback
        .or_else(|| one("b", ExtractorProfile::Default))
        .or_else(|| one("b", ExtractorProfile::Unrestricted))
        .map(|u| (u, None))
}

/// The real chain: yt-dlp runs, remembering the winning profile so the
/// next resolve leads with it (a miss costs a whole extra run).
fn resolve_fresh(url: &str) -> Option<String> {
    static LEAD: AtomicUsize = AtomicUsize::new(0);
    let one = |sel: &str, prof: ExtractorProfile| {
        ytdlp::stream_urls(url, sel, prof)
            .ok()
            .and_then(|v| v.into_iter().next())
    };
    let (stream, hit) = pick_stream(LEAD.load(Ordering::Relaxed), one)?;
    if let Some(i) = hit {
        LEAD.store(i, Ordering::Relaxed);
    }
    Some(stream)
}

#[derive(Serialize, Deserialize, Default)]
struct Links {
    /// Item url (cleaned) -> resolved media url.
    links: HashMap<String, String>,
}

/// One in-flight resolve; joiners wait on `cv` for `done`.
#[derive(Default)]
struct Pending {
    done: Mutex<Option<Option<String>>>,
    cv: Condvar,
}

#[derive(Default)]
struct State {
    links: Option<Links>,
    inflight: HashMap<String, Arc<Pending>>,
}

struct Resolver {
    /// `None` keeps the cache in memory only (tests).
    path: Option<PathBuf>,
    state: Mutex<State>,
}

impl Resolver {
    fn new(path: Option<PathBuf>) -> Self {
        Self {
            path,
            state: Mutex::new(State::default()),
        }
    }

    fn links<'a>(&self, st: &'a mut State) -> &'a mut Links {
        st.links.get_or_insert_with(|| {
            self.path
                .as_ref()
                .and_then(|p| std::fs::read(p).ok())
                .and_then(|b| serde_json::from_slice(&b).ok())
                .unwrap_or_default()
        })
    }

    fn save(&self, links: &Links) {
        if let Some(p) = &self.path {
            if let Some(dir) = p.parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            if let Ok(json) = serde_json::to_vec(links) {
                let _ = std::fs::write(p, json);
            }
        }
    }

    /// A reusable cached link for `url`; expired entries are dropped.
    fn cached(&self, url: &str, now: u64) -> Option<String> {
        let mut st = self.state.lock().unwrap();
        let links = self.links(&mut st);
        let s = links.links.get(url)?.clone();
        if reusable(&s, now) {
            return Some(s);
        }
        links.links.remove(url);
        None
    }

    fn store(&self, url: &str, stream: &str, now: u64) {
        if !reusable(stream, now) {
            return;
        }
        let mut st = self.state.lock().unwrap();
        let links = self.links(&mut st);
        links.links.retain(|_, s| reusable(s, now));
        links.links.insert(url.to_string(), stream.to_string());
        self.save(links);
    }

    fn forget(&self, url: &str) {
        let mut st = self.state.lock().unwrap();
        let links = self.links(&mut st);
        if links.links.remove(url).is_some() {
            self.save(links);
        }
    }

    fn inflight(&self, url: &str) -> bool {
        self.state.lock().unwrap().inflight.contains_key(url)
    }

    /// Cached link (probed live), else the in-flight resolve of the same
    /// item, else a fresh one — `fresh` runs at most once per item at a
    /// time no matter how many callers ask.
    fn resolve(
        &self,
        url: &str,
        fresh: impl FnOnce() -> Option<String>,
        probe: impl Fn(&str) -> bool,
    ) -> Option<String> {
        if let Some(s) = self.cached(url, now_secs()) {
            if probe(&s) {
                return Some(s);
            }
            self.forget(url);
        }
        let (pending, owner) = {
            let mut st = self.state.lock().unwrap();
            match st.inflight.get(url) {
                Some(p) => (p.clone(), false),
                None => {
                    let p = Arc::new(Pending::default());
                    st.inflight.insert(url.to_string(), p.clone());
                    (p, true)
                }
            }
        };
        if !owner {
            let mut done = pending.done.lock().unwrap();
            while done.is_none() {
                done = pending.cv.wait(done).unwrap();
            }
            return done.clone().flatten();
        }
        // A panicking resolve must still release its joiners.
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(fresh)).unwrap_or(None);
        if let Some(s) = &r {
            self.store(url, s, now_secs());
        }
        *pending.done.lock().unwrap() = Some(r.clone());
        pending.cv.notify_all();
        self.state.lock().unwrap().inflight.remove(url);
        r
    }
}

fn global() -> &'static Resolver {
    static R: OnceLock<Resolver> = OnceLock::new();
    R.get_or_init(|| {
        Resolver::new(
            dirs::data_local_dir()
                .map(|d| d.join("AES_Oxide").join("Cache").join("stream_urls.json")),
        )
    })
}

/// The playable media url for item `url` (blocking — run on a worker).
pub fn resolve(url: &str) -> Option<String> {
    global().resolve(
        url,
        || resolve_fresh(url),
        |s| crate::audio::probe_stream(s, PROBE_ATTEMPTS),
    )
}

/// Resolve `url` in the background so a later `resolve` is instant —
/// the next queue item while the current one plays. The fresh link is
/// probed once to warm its edge (cold googlevideo edges 403 the first
/// request). No-op when a reusable link is cached or a resolve is
/// already running.
pub fn prefetch(url: &str) {
    let r = global();
    if r.inflight(url) || r.cached(url, now_secs()).is_some() {
        return;
    }
    let url = url.to_string();
    std::thread::Builder::new()
        .name("aes-stream-prefetch".into())
        .spawn(move || {
            if let Some(s) = resolve(&url) {
                crate::audio::probe_stream(&s, 1);
            }
        })
        .ok();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU32;

    fn link(mime: &str, expire: u64, dur: u64) -> String {
        format!("https://rr1---sn-x.googlevideo.com/videoplayback?expire={expire}&itag=140&mime={mime}&dur={dur}.000")
    }

    /// The SABR-experiment regression: under the android client
    /// profile YouTube strips audio-only format URLs, so the selector
    /// falls to `b` (muxed) whose embedded audio can be HE-AAC —
    /// symphonia can't decode it. The resolver retries unrestricted
    /// clients and prefers audio-mime results; `is_audio_mime` is the
    /// discriminator. Webm audio is Opus — also undecodable — so the
    /// gate rejects it too (muxed mp4/AAC via the `b` fallback is the
    /// playable last resort).
    #[test]
    fn audio_mime_prefers_audio_only_streams() {
        assert!(is_audio_mime(
            "https://rr2---sn-x.googlevideo.com/videoplayback?expire=1&mime=audio%2Fmp4&clen=100"
        ));
        assert!(!is_audio_mime(
            "https://x/videoplayback?mime=audio%2Fwebm&foo=bar"
        ));
        assert!(!is_audio_mime(
            "https://x/videoplayback?mime=video%2Fmp4&clen=100"
        ));
        assert!(!is_audio_mime("https://x/manifest.m3u8"));
    }

    /// A link is reused only while it outlives the track plus slack.
    #[test]
    fn cached_link_reuse_respects_expire_and_duration() {
        let now = 1_000_000;
        let s = link("audio%2Fmp4", now + 6 * 3600, 240);
        assert!(reusable(&s, now));
        // 10 min left, 4 min track: under the 15 min slack.
        assert!(!reusable(&link("audio%2Fmp4", now + 600, 240), now));
        // A 2 h mix with 2 h 10 min left: the track itself won't fit.
        assert!(!reusable(&link("audio%2Fmp4", now + 7800, 7200), now));
        assert!(!reusable("https://x/videoplayback?mime=audio%2Fmp4", now));
        // `expire` must match the whole key, not a suffix like `xexpire`.
        assert_eq!(
            query_u64("https://x/v?xexpire=5&expire=9", "expire"),
            Some(9)
        );
    }

    /// The chain leads with the profile that last produced audio, and a
    /// muxed first hit survives only as the fallback.
    #[test]
    fn pick_stream_leads_with_last_good_profile() {
        let calls = Mutex::new(Vec::new());
        let audio = link("audio%2Fmp4", 9, 1);
        let r = pick_stream(1, |sel, p| {
            calls.lock().unwrap().push((sel.to_string(), p));
            (p == ExtractorProfile::Default).then(|| audio.clone())
        });
        assert_eq!(r, Some((audio, Some(1))));
        assert_eq!(calls.lock().unwrap().len(), 1, "a lead hit costs one run");

        let muxed = link("video%2Fmp4", 9, 1);
        let r = pick_stream(0, |sel, p| {
            (sel == SELECTOR && p == ExtractorProfile::AndroidMusic).then(|| muxed.clone())
        });
        assert_eq!(r, Some((muxed, None)));
        assert_eq!(pick_stream(0, |_, _| None), None);
    }

    /// A play joining an in-flight prefetch of the same item gets its
    /// result without a second yt-dlp run; the result is then cached
    /// and reused while the probe says it's alive.
    #[test]
    fn concurrent_resolves_share_one_run_and_cache() {
        let r = Arc::new(Resolver::new(None));
        let runs = Arc::new(AtomicU32::new(0));
        let s = link("audio%2Fmp4", now_secs() + 6 * 3600, 200);
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let spawn = |r: Arc<Resolver>,
                     runs: Arc<AtomicU32>,
                     s: String,
                     gate: Arc<(Mutex<bool>, Condvar)>| {
            std::thread::spawn(move || {
                r.resolve(
                    "yt:a",
                    || {
                        runs.fetch_add(1, Ordering::SeqCst);
                        let (m, cv) = &*gate;
                        let mut open = m.lock().unwrap();
                        while !*open {
                            open = cv.wait(open).unwrap();
                        }
                        Some(s)
                    },
                    |_| true,
                )
            })
        };
        let a = spawn(r.clone(), runs.clone(), s.clone(), gate.clone());
        while !r.inflight("yt:a") {
            std::thread::yield_now();
        }
        let b = spawn(r.clone(), runs.clone(), s.clone(), gate.clone());
        std::thread::sleep(std::time::Duration::from_millis(50));
        *gate.0.lock().unwrap() = true;
        gate.1.notify_all();
        assert_eq!(a.join().unwrap().as_deref(), Some(s.as_str()));
        assert_eq!(b.join().unwrap().as_deref(), Some(s.as_str()));
        assert_eq!(runs.load(Ordering::SeqCst), 1);

        // Cached: no run while the link probes alive.
        let again = r.resolve("yt:a", || panic!("must hit the cache"), |_| true);
        assert_eq!(again.as_deref(), Some(s.as_str()));
    }

    /// Live check (network + installed yt-dlp): a cold resolve, then the
    /// cached one, which must come back through the probe without a
    /// yt-dlp run. `cargo test --release live_resolve_timing -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn live_resolve_timing() {
        let url = "https://www.youtube.com/watch?v=jNQXAC9IVRw";
        let r = Resolver::new(None);
        let probe = |s: &str| crate::audio::probe_stream(s, PROBE_ATTEMPTS);
        let t = std::time::Instant::now();
        let cold = r.resolve(url, || resolve_fresh(url), probe);
        println!("cold: {:?} ok={}", t.elapsed(), cold.is_some());
        let t = std::time::Instant::now();
        let warm = r.resolve(url, || panic!("cache miss"), probe);
        println!("cached: {:?}", t.elapsed());
        assert!(cold.is_some());
        assert_eq!(cold, warm);
    }

    /// A cached link that no longer serves (IP change, revoked) is
    /// dropped and re-resolved instead of handed to the player.
    #[test]
    fn dead_cached_link_re_resolves() {
        let r = Resolver::new(None);
        let old = link("audio%2Fmp4", now_secs() + 6 * 3600, 200);
        let new = link("audio%2Fmp4", now_secs() + 6 * 3600, 201);
        r.store("yt:b", &old, now_secs());
        let got = r.resolve("yt:b", || Some(new.clone()), |u| u != old);
        assert_eq!(got.as_deref(), Some(new.as_str()));
        assert_eq!(r.cached("yt:b", now_secs()).as_deref(), Some(new.as_str()));
    }
}
