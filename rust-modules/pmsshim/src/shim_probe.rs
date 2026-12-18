//! What a stream really holds, from the app's bundled FFmpeg (`plx_media::ff::probe::probe_url`),
//! injected at boot as a [`Prober`] so this crate does not depend on the media layer. Field names
//! mirror `plx_media::ff_probe::MediaProbe` one for one; the app's adapter is a copy plus the two
//! `*_decodable` verdicts it takes from the TV's codec table (`devcaps`).
//!
//! `docs/nuvio/PLAYBACK.md` is the contract: probe at decision time, cache per content (a torrent's
//! info hash + file index — an engine URL is only stable within one engine run (its port is
//! ephemeral), so a URL key never survives a restart — and per host+path for everything else, with signed query params such as
//! debrid expiry stripped), emit the real fields, and refuse (never "transcode") a stream the TV
//! cannot decode.

use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct Dovi {
    pub profile: u8,
    pub level: u8,
    pub bl_compat: u8,
    pub rpu: bool,
    pub el: bool,
    pub bl: bool,
}

#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct Video {
    pub codec: String,
    pub width: i32,
    pub height: i32,
    pub fps: f64,
    pub bit_depth: i32,
    pub profile: i32,
    pub color_trc: i32,
    pub color_primaries: i32,
    pub color_space: i32,
    pub dovi: Option<Dovi>,
}

#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct Audio {
    pub codec: String,
    pub profile: i32,
    pub channels: i32,
    /// The file's own sample rate in Hz (`ProbedAudio::sample_rate`), 0 when the probe could not
    /// say. Published as PMS `samplingRate`, which is what the player's fork lanes read: the AC3
    /// encode lane declares at 48 kHz only and the PCM lane states the exact rate in its
    /// `pcmInfo`, so without this field every track off this shim arrived with "rate not told".
    pub sample_rate: i32,
    pub language: String,
    pub title: String,
    pub default: bool,
    /// The TV decodes this track directly (the app's verdict).
    pub decodable: bool,
    /// The set's own decoder plays this track natively, as opposed to `decodable` only because
    /// the app converts it (stereo PCM, or AC-3 5.1 with the pick on). The initial pick prefers
    /// a native track over an app-converted default so a file with both a DTS default and an
    /// AC-3 sibling plays the sibling's surround instead of a downmix. Defaulted so a probe
    /// cache written before the field existed still parses (as app-only, the safe read).
    #[serde(default)]
    pub native: bool,
}

/// What the viewer chose at Settings > Audio > Language. Only a NAMED language overrides the
/// default; everything else — an explicit "Original" (an empty language with
/// `autoSelectAudio=true`) and a viewer who never touched the setting — keeps the container's own
/// default track, which is the original-language one on the multi-audio releases the probe sees.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum AudioLanguage {
    #[default]
    Original,
    Named(String),
}

#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct Sub {
    pub codec: String,
    pub language: String,
    pub title: String,
    pub default: bool,
    pub forced: bool,
}

/// one container chapter, copied from `plx_nuvio_probe::ProbedChapter`. A real
/// BluRay REMUX carries named chapters, the last of which is often "End Credits" — the only exact
/// credits boundary a Nuvio source can provide. Kept here so the shim (which must not depend on the
/// media layer) still owns the shape it puts in its own probe cache.
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct Chapter {
    pub start_ms: i64,
    pub end_ms: i64,
    pub title: String,
}

#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct ProbeInfo {
    /// `mkv` / `mp4` / `mpegts` (`MediaProbe::container()`).
    pub container: String,
    pub duration_ms: i64,
    pub size: i64,
    pub video: Option<Video>,
    /// The TV decodes the video track directly (the app's verdict).
    pub video_decodable: bool,
    pub audio: Vec<Audio>,
    pub subtitles: Vec<Sub>,
    /// container chapters in file order. Empty for most torrents and every
    /// debrid HTTP URL; present for author-made MKVs and BluRay remuxes.
    #[serde(default)]
    pub chapters: Vec<Chapter>,
}

/// the file's own chapters as PMS `Chapter[]` rows. The app already parses these
/// (`convert_chapters`) to draw the Chapters strip; the shim simply never published them before.
/// Index is 1-based over the rows we keep, so a malformed atom cannot leave a hole in the list.
/// `thumb` is the item's landscape still for every chapter: containers carry no
/// per-chapter stills, and the strip asks at still size (480x270), so a cold
/// direct play pays one small rung fetch per title — never a hero-size decode.
/// (480x270 is a different transcode key from the stamped hero path regardless
/// of URL form, so publishing the unstamped source URL costs nothing.)
pub fn chapters_json(info: &ProbeInfo, thumb: &str) -> Option<Value> {
    if info.chapters.is_empty() {
        return None;
    }
    let rows: Vec<Value> = info
        .chapters
        .iter()
        .filter(|c| c.start_ms >= 0 && c.end_ms > c.start_ms)
        .enumerate()
        .map(|(i, c)| {
            json!({
                "id": (i + 1) as i64,
                "index": (i + 1) as i64,
                "startTimeOffset": c.start_ms,
                "endTimeOffset": c.end_ms,
                "tag": c.title,
                "thumb": thumb
            })
        })
        .collect();
    (!rows.is_empty()).then(|| Value::Array(rows))
}

/// Which row field a chapter still comes from. A movie's `art` is its own
/// landscape backdrop and its `thumb` the portrait poster; an episode's
/// `thumb` is that episode's landscape still and its `art` the show backdrop
/// shared by every episode. So movies take `art`, episodes take `thumb`
/// (falling back to `art` when the episode carries no still).
pub fn chapter_thumb<'a>(art: &'a str, thumb: &'a str, is_episode: bool) -> &'a str {
    if is_episode && !thumb.is_empty() {
        thumb
    } else {
        art
    }
}

/// the PMS `Marker` a named final credits chapter makes. Emitted as a normal
/// server marker so the existing Up Next / Skip Credits chain needs no second path: the app's
/// `convert_markers` already reads `Marker[]` off a leaf item. A chapter only qualifies when its
/// NAME says credits and it runs to the end of the file — a mid-file credits chapter followed by a
/// post-credits scene must not become a final segment.
pub fn credits_marker(info: &ProbeInfo) -> Option<Value> {
    let dur = info.duration_ms;
    if dur <= 0 {
        return None;
    }
    let c = info.chapters.iter().rev().find(|c| {
        let t = c.title.to_ascii_lowercase();
        (t.contains("credit") || t.contains("generique") || t.contains("générique"))
            && c.start_ms > 0
            && c.end_ms > c.start_ms
    })?;
    // A chapter ending within two seconds of the item counts as running to the end, the same
    // slack the app uses for PMS markers whose `final` flag is absent.
    if c.end_ms + 2_000 < dur {
        return None;
    }
    Some(json!({
        "id": 0, "type": "credits",
        "startTimeOffset": c.start_ms,
        "endTimeOffset": c.end_ms.max(dur),
        "final": true,
        "Attributes": {"id": 0, "version": 1}
    }))
}

/// the PMS `intro` marker a named opening chapter makes, which drives the app's
/// existing Skip Intro pill. Much narrower than the credits rule: the chapter must be near the
/// start AND short, because a chapter merely called "Introduction" in the middle of a film is not a
/// title sequence, and offering to skip it would jump the viewer into the story.
pub fn intro_marker(info: &ProbeInfo) -> Option<Value> {
    let dur = info.duration_ms;
    if dur <= 0 {
        return None;
    }
    let c = info.chapters.iter().find(|c| {
        let t = c.title.to_ascii_lowercase();
        (t.contains("intro")
            || t.contains("opening")
            || t.contains("titles"))
            && c.start_ms >= 0
            && c.end_ms > c.start_ms
            && c.start_ms <= dur / 10
            && c.end_ms <= (dur / 4).min(600_000)
    })?;
    Some(json!({
        "id": 0, "type": "intro",
        "startTimeOffset": c.start_ms,
        "endTimeOffset": c.end_ms,
        "final": false,
        "Attributes": {"id": 0, "version": 1}
    }))
}

/// the PMS `recap` marker a named "previously on" / recap chapter makes, which
/// drives the app's Skip Recap pill. Nuvio offers it distinctly from the title sequence. Same
/// narrow geometry as [`intro_marker`]: near the start AND short. `has_recap` keeps the crowd-sourced
/// IntroDB recap from doubling a named one.
pub fn recap_marker(info: &ProbeInfo) -> Option<Value> {
    let dur = info.duration_ms;
    if dur <= 0 {
        return None;
    }
    let c = info.chapters.iter().find(|c| {
        let t = c.title.to_ascii_lowercase();
        (t.contains("recap") || t.contains("previously on"))
            && c.start_ms >= 0
            && c.end_ms > c.start_ms
            && c.start_ms <= dur / 10
            && c.end_ms <= (dur / 4).min(600_000)
    })?;
    Some(json!({
        "id": 0, "type": "recap",
        "startTimeOffset": c.start_ms,
        "endTimeOffset": c.end_ms,
        "final": false,
        "Attributes": {"id": 0, "version": 1}
    }))
}

/// `(url, deadline) -> probe`. `Err` = not playable here (unreachable or unsupported container).
pub type Prober = Arc<dyn Fn(&str, Duration) -> Result<ProbeInfo, String> + Send + Sync>;

/// `(url, at, deadline) -> total size`: open `url` at byte `at` and report the resource's total
/// size, `Err` when the server refuses that offset. The DASH gate asks for each track's LAST
/// 64 KiB: googlevideo grants most client identities only the first 60 s of an adaptive track, so
/// it can answer its first window, pass the probe, and then fail every later range — a `Media`
/// that starts and never finishes. Absent on the host bin and in tests, where the gate then trusts
/// the probe alone.
pub type Reacher = Arc<dyn Fn(&str, i64, Duration) -> Result<i64, String> + Send + Sync>;

pub const PROBE_DEADLINE: Duration = Duration::from_secs(45);

/// Deadline for a bounded HEAD probe (see [`ProbeCache::probe_head`]): the bounded window is
/// ~16 KiB past the header, so anything still unanswered after this is a connection that cannot
/// carry a trailer at any usable rate and the gate should demote the pair, not wait out the
/// movie probe's 45 s.
pub const HEAD_PROBE_DEADLINE: Duration = Duration::from_secs(10);

/// How long a head-probe verdict (result AND the elapsed its run measured) is trusted. Matches
/// the trailer reach verdicts' minute: long enough for one detail session's publish + Part
/// double-ask to share one measurement, short enough that an edge which recovers is retried
/// soon. Head verdicts are never persisted and never enter the durable cache.
const HEAD_TTL: Duration = Duration::from_secs(60);
/// A head verdict that ANSWERED slowly (over the trailer gate's slow threshold,
/// `TRAILER_PROBE_SLOW_MS` in `shim_trailer`) is trusted for far less than a fast one:
/// one-sample elapsed straddling the threshold must not freeze a demotion for a full
/// minute while the edge recovers. Mirrored threshold, by design small.
const HEAD_SLOW_MS: u64 = 3_000;
const HEAD_SLOW_TTL: Duration = Duration::from_secs(10);

fn head_entry_live(at: &Instant, ms: u64, now: Instant) -> bool {
    let ttl = if ms > HEAD_SLOW_MS { HEAD_SLOW_TTL } else { HEAD_TTL };
    now.duration_since(*at) < ttl
}
/// How long a **URL-keyed** answer is trusted. A signed debrid link can be re-pointed and a 403 is
/// transient, so those verdicts expire. A content key cannot go stale at all (see
/// [`content_key`]) and is kept for the life of the process, then across a relaunch on disk.
const PROBE_TTL: Duration = Duration::from_secs(30 * 60);
/// The real ceiling on the whole cache, oldest dropped first. `PROBE_TTL` alone never bounded it: a
/// session playing many titles keeps every entry fresh. ~4 KB per entry at worst (a 4K remux with
/// 45 subtitle tracks), so this is about 2 MB of RAM, and the same on disk.
const MAX_ENTRIES: usize = 512;
/// The durable side of the cache, beside the swarm state in
/// `p2p_state_candidates()` — `probe-cache.json` (see `ProbeCache::attach`).
pub const PROBE_CACHE_FILE: &str = "probe-cache.json";

/// Cache key for a URL: scheme + host + path, without query or fragment.
///
/// Debrid re-resolves a file to a fresh signed URL on each play
/// (`?Signature=...&Expires=...&token=...`), so the same host+path is the
/// same file and must share one probe entry \u2014 otherwise a second play pays a
/// cold probe. The query is never part of path/file identity for these signed
/// URLs, so it is dropped here. Path bytes (including any credential embedded
/// in the path) are kept byte-identical, as is any userinfo; only scheme/host
/// casing is normalized. The stored `ProbeInfo` and the URL handed to the
/// prober stay byte-identical to the caller's \u2014 only this key is normalized.
/// **Exception — `*.googlevideo.com`:** /videoplayback is shared by many trailers;
/// file identity is `id` + `itag` in the query. The key keeps those so one
/// trailer's 403 cannot poison the edge for 30 min. See the inline note.
fn cache_key(url: &str) -> String {
    let end = url.find(['?', '#']).unwrap_or(url.len());
    let base = &url[..end];
    let Some(sep) = base.find("://") else {
        return base.to_string();
    };
    let scheme = base[..sep].to_ascii_lowercase();
    let rest = &base[sep + 3..];
    let (authority, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, ""),
    };
    // Preserve userinfo (credentials) byte-identical; lowercase only the host.
    let authority = match authority.rfind('@') {
        Some(at) => format!("{}@{}", &authority[..at], authority[at + 1..].to_ascii_lowercase()),
        None => authority.to_ascii_lowercase(),
    };
    let mut key = format!("{scheme}://{authority}{path}");
    // googlevideo: file identity is id+itag, not host+path (same edge serves
    // different trailers). Stripping the query would let one trailer's 403
    // poison all later trailers on that edge for 30 min. Keep id+itag so
    // each deciphered format probes separately; re-signing the same id+itag
    // (new sig) still shares an entry, as with debrid.
    if authority.ends_with(".googlevideo.com") || authority == "googlevideo.com" {
        let qstart = url.find('?').unwrap_or(url.len());
        let q = if qstart < url.len() { &url[qstart + 1..] } else { "" };
        let q = q.split('#').next().unwrap_or(q);
        let mut id = "";
        let mut itag = "";
        for pair in q.split('&') {
            if let Some(v) = pair.strip_prefix("id=") {
                id = v;
            } else if let Some(v) = pair.strip_prefix("itag=") {
                itag = v;
            }
            if !id.is_empty() && !itag.is_empty() {
                break;
            }
        }
        if !id.is_empty() || !itag.is_empty() {
            key.push_str("?id=");
            key.push_str(id);
            key.push_str("&itag=");
            key.push_str(itag);
        }
    }
    key
}

/// The probe-cache key for a stream ranked from `marker`, or `None` when the URL's own key is the
/// right one.
///
/// A `torrent:<hash>` marker names the **content**, so it is the key — with the file, because a
/// season pack holds one probe per episode. An engine URL is deterministic within a run but
/// its port changes every restart, so a URL-keyed entry cannot be reused across runs — and
/// since `remove()` on a source switch leaves no
/// payload, each probe re-read the container header **and the tail cues** from the swarm. On a
/// 4K remux that was 5.7 s and then 10.7 s for the same part, spent before DIRECT PLAY.
///
/// `file_idx` is the stream's own hint, which is also what the engine resolves (`None` = it picks
/// the largest file, deterministically, so `largest` names that choice).
pub fn content_key(marker: &str, file_idx: Option<u32>) -> Option<String> {
    marker.strip_prefix(crate::shim_media::TORRENT_SCHEME)?;
    Some(match file_idx {
        Some(i) => format!("{marker}/{i}"),
        None => format!("{marker}/largest"),
    })
}

/// Whether `key` names content rather than a URL — the one property that decides both the expiry
/// rule and whether the entry is worth writing to disk.
fn content_key_of(key: &str) -> Option<&str> {
    key.strip_prefix(crate::shim_media::TORRENT_SCHEME)
}

/// Debounce for the background probe-cache saver: a burst of newly probed files
/// coalesces into one whole-file write. Loss inside this window only costs a
/// re-probe (the entries are a cache; failures were never persisted), so the
/// window can be short — one second.
const PROBE_SAVE_DEBOUNCE: Duration = Duration::from_secs(1);

#[derive(Default)]
struct ProbeSaverState {
    pending: bool,
    dirty_since: Option<Instant>,
    shutdown: bool,
    saved_gen: u64,
}

/// The shared half of [`ProbeCache`] the background saver thread holds: the same
/// shape as the watch store's saver (`shim_store::WatchShared`) — state behind
/// a locker, a condvar, a generation counter, and a save mutex that serializes
/// snapshot capture + write so a later snapshot is never older than an earlier
/// one. A second, divergent design would only drift; this mirrors it on the
/// probe cache's own fields (a `done` map + a file path, not a redb snapshot).
struct ProbeCore {
    done: Mutex<HashMap<String, (Instant, Result<ProbeInfo, String>)>>,
    /// Where content-keyed entries persist. `None` (tests, the host bin, an unwritable device)
    /// keeps the cache in RAM only — persistence is an optimisation, never a requirement.
    disk: Mutex<Option<PathBuf>>,
    saver_state: Mutex<ProbeSaverState>,
    saver_cond: Condvar,
    save_mutex: Mutex<()>,
    gen: AtomicU64,
    writes: AtomicU64,
    saver_failed: AtomicBool,
    /// Debounce window in milliseconds (atomic so a test can widen it after `attach`).
    debounce_ms: AtomicU64,
}

impl Default for ProbeCore {
    fn default() -> Self {
        ProbeCore {
            done: Mutex::new(HashMap::new()),
            disk: Mutex::new(None),
            saver_state: Mutex::new(ProbeSaverState::default()),
            saver_cond: Condvar::new(),
            save_mutex: Mutex::new(()),
            gen: AtomicU64::new(0),
            writes: AtomicU64::new(0),
            saver_failed: AtomicBool::new(false),
            debounce_ms: AtomicU64::new(PROBE_SAVE_DEBOUNCE.as_millis() as u64),
        }
    }
}

impl ProbeCore {
    fn lock_saver(&self) -> std::sync::MutexGuard<'_, ProbeSaverState> {
        self.saver_state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn mark_dirty(&self) {
        self.gen.fetch_add(1, Ordering::SeqCst);
        {
            let mut st = self.lock_saver();
            if !st.pending {
                st.pending = true;
                st.dirty_since = Some(Instant::now());
            }
        }
        self.saver_cond.notify_all();
    }

    /// Snapshot (under the `done` lock), serialize and atomically replace the file,
    /// all under `save_mutex` so captures are ordered. Inserts that land during the
    /// write bump `gen` past `saved_gen`, so they stay pending for the next pass and
    /// this older snapshot can never resurrect a trimmed entry or drop a newer one:
    /// it is written whole, then immediately superseded by the newer pending pass.
    /// Trimmed/evicted entries are simply absent from the snapshot taken after trim.
    fn save_now(&self) -> bool {
        let _g = self.save_mutex.lock().unwrap_or_else(|e| e.into_inner());
        let gen = self.gen.load(Ordering::SeqCst);
        {
            let st = self.lock_saver();
            if st.saved_gen >= gen && gen != 0 {
                return false;
            }
        }
        let Some(path) = self.disk.lock().unwrap_or_else(|e| e.into_inner()).clone() else {
            return false;
        };
        let keep: HashMap<String, ProbeInfo> = {
            let g = self.done.lock().unwrap_or_else(|e| e.into_inner());
            g.iter()
                .filter(|(k, (_, r))| content_key_of(k).is_some() && r.is_ok())
                .filter_map(|(k, (_, r))| r.as_ref().ok().map(|p| (k.clone(), p.clone())))
                .collect()
        };
        let Ok(bytes) = serde_json::to_vec(&keep) else { return false };
        let tmp = path.with_extension("json.tmp");
        if std::fs::write(&tmp, &bytes).is_err() {
            return false;
        }
        if let Err(e) = std::fs::rename(&tmp, &path) {
            plx_base::eventlog::log(&format!("probe cache: could not save {}: {e}", path.display()));
            return false;
        }
        self.writes.fetch_add(1, Ordering::SeqCst);
        let mut st = self.lock_saver();
        st.saved_gen = gen;
        if self.gen.load(Ordering::SeqCst) == gen {
            st.pending = false;
            st.dirty_since = None;
        } else if st.pending {
            st.dirty_since = Some(Instant::now());
        }
        true
    }
}

/// The single background saver (watch-saver shape): wait for the debounce
/// deadline, flush, repeat; on shutdown flush once more and exit.
fn probe_saver_loop(core: Arc<ProbeCore>) {
    loop {
        {
            let mut st = core.lock_saver();
            loop {
                if st.shutdown && !st.pending {
                    return;
                }
                if st.shutdown {
                    break;
                }
                if !st.pending {
                    st = match core.saver_cond.wait(st) {
                        Ok(g) => g,
                        Err(e) => e.into_inner(),
                    };
                    continue;
                }
                let deadline = st
                    .dirty_since
                    .map(|t| t + Duration::from_millis(core.debounce_ms.load(Ordering::SeqCst)))
                    .unwrap_or_else(Instant::now);
                let now = Instant::now();
                if now >= deadline {
                    break;
                }
                st = match core.saver_cond.wait_timeout(st, deadline - now) {
                    Ok((g, _)) => g,
                    Err(e) => e.into_inner().0,
                };
            }
        }
        core.save_now();
    }
}

#[derive(Default)]
pub struct ProbeCache {
    prober: Mutex<Option<Prober>>,
    /// Bounded head prober for the trailer publish gate (see [`ProbeCache::probe_head`]).
    /// Separate from `prober` so a head verdict can never be read as a movie probe: the
    /// bounded window may not inventory every track, and the movie cache/disk must not learn
    /// from it. Absent in tests/host runs, where `probe_head` falls back to `prober`.
    head_prober: Mutex<Option<Prober>>,
    /// Head verdicts: cache key -> (measured at, elapsed ms of the run that produced it,
    /// result). The elapsed is stored, not re-measured on a hit, so a slow pair demotes
    /// identically on every publish that shares the verdict instead of publishing on the
    /// second ask merely because the cache answered instantly. Successes only are stored: a
    /// googlevideo failure is transient (see `probe_keyed`), and a failed head probe must be
    /// retried next publish, not frozen.
    head_done: Mutex<std::collections::HashMap<String, (Instant, u64, Result<ProbeInfo, String>)>>,
    core: Arc<ProbeCore>,
    /// One probe per URL at a time: a second asker waits on the first.
    inflight: Mutex<HashMap<String, Arc<Mutex<()>>>>,
    save_handle: Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl Drop for ProbeCache {
    fn drop(&mut self) {
        {
            let mut st = self.core.lock_saver();
            st.shutdown = true;
        }
        self.core.saver_cond.notify_all();
        let handle = self.save_handle.lock().unwrap_or_else(|e| e.into_inner()).take();
        match handle {
            Some(h) => {
                let _ = h.join();
            }
            None => {
                // No saver ever spawned (never attached, or spawn failed): flush
                // synchronously on the way out if anything is pending on disk.
                self.core.save_now();
            }
        }
    }
}

impl ProbeCache {
    pub fn set_prober(&self, p: Prober) {
        *self.prober.lock().unwrap_or_else(|e| e.into_inner()) = Some(p);
    }

    pub fn has_prober(&self) -> bool {
        self.prober.lock().unwrap_or_else(|e| e.into_inner()).is_some()
    }

    /// Install the bounded head prober (boot does this beside [`set_prober`](Self::set_prober)).
    pub fn set_head_prober(&self, p: Prober) {
        *self.head_prober.lock().unwrap_or_else(|e| e.into_inner()) = Some(p);
    }

    /// Bounded head probe for the trailer publish gate: `(result, elapsed_ms)` of the run that
    /// produced it — a cache hit returns the STORED elapsed, so the gate's slow-pair verdict is
    /// the same on every ask that shares the entry (see `head_done`). `None` when no prober of
    /// either kind is installed. Without a head prober this runs the ordinary full
    /// prober under the SAME [`HEAD_PROBE_DEADLINE`] cap (tests, host bins): the gate's
    /// slow-pair verdict compares elapsed against 3 s, and a full-window elapsed
    /// measured against the 45 s movie deadline would read "slow" for almost every
    /// real pair — so the fallback must not keep the movie deadline.
    /// Single-flight per URL like the movie cache: a second concurrent asker waits on the first
    /// instead of paying a second bounded window beside it.
    pub fn probe_head(&self, url: &str) -> Option<(Result<ProbeInfo, String>, u64)> {
        let key = cache_key(url);
        let hkey = format!("head:{key}");
        {
            let now = Instant::now();
            let mut g = self.head_done.lock().unwrap_or_else(|e| e.into_inner());
            g.retain(|_, (at, ms, _)| head_entry_live(at, *ms, now));
            if let Some((_, ms, r)) = g.get(&hkey) {
                return Some((r.clone(), *ms));
            }
        }
        let head = self.head_prober.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let (prober, deadline) = match head {
            Some(h) => (h, HEAD_PROBE_DEADLINE),
            None => (
                self.prober.lock().unwrap_or_else(|e| e.into_inner()).clone()?,
                HEAD_PROBE_DEADLINE,
            ),
        };
        let gate = self
            .inflight
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(hkey.clone())
            .or_default()
            .clone();
        let _held = gate.lock().unwrap_or_else(|e| e.into_inner());
        {
            let now = Instant::now();
            let mut g = self.head_done.lock().unwrap_or_else(|e| e.into_inner());
            g.retain(|_, (at, ms, _)| head_entry_live(at, *ms, now));
            if let Some((_, ms, r)) = g.get(&hkey) {
                return Some((r.clone(), *ms));
            }
        }
        let started = Instant::now();
        let r = prober(url, deadline);
        let ms = started.elapsed().as_millis() as u64;
        if r.is_ok() {
            let mut g = self.head_done.lock().unwrap_or_else(|e| e.into_inner());
            let now = Instant::now();
            g.retain(|_, (at, ms, _)| head_entry_live(at, *ms, now));
            if g.len() >= MAX_ENTRIES {
                g.clear();
            }
            g.insert(hkey.clone(), (now, ms, r.clone()));
        }
        self.inflight.lock().unwrap_or_else(|e| e.into_inner()).remove(&hkey);
        Some((r, ms))
    }

    /// [`probe_head`](Self::probe_head) with a caller budget and abandonment: the
    /// prober runs on a detached thread handed `budget` as its own deadline (the
    /// production probers honour it in reads and, since the probe-open watchdog,
    /// in opens too); if it has not answered by `budget` + a small grace the ask
    /// returns an abandoned-error verdict at the budget's elapsed instead of
    /// waiting the prober out. The trailer publish walk runs several pairs'
    /// probes beside each other under one press deadline — a synchronous probe
    /// per pair made the walk's wall time the SUM of crawling heads (38 s
    /// measured on the set), where this bounds it by the budget. No single-flight:
    /// the publish walk is already single-flight per tile, and a late answer from
    /// an abandoned thread is simply dropped (its result is not cached; a later
    /// ask re-probes within its own budget). An on-time Ok result caches exactly
    /// like `probe_head`'s, stored elapsed included.
    pub fn probe_head_timed(
        &self,
        url: &str,
        budget: Duration,
    ) -> Option<(Result<ProbeInfo, String>, u64)> {
        self.probe_head_timed_cancellable(url, budget, None)
    }

    /// [`probe_head_timed`](Self::probe_head_timed) with a cancellation flag:
    /// the publish walk sets it as soon as another pair of the same wave
    /// published, so this pair's waiting worker returns promptly instead of
    /// holding the scope join until its own slow head or budget runs out. The
    /// abandoned probe thread is already detached and drops its late answer.
    pub fn probe_head_timed_cancellable(
        &self,
        url: &str,
        budget: Duration,
        cancel: Option<&AtomicBool>,
    ) -> Option<(Result<ProbeInfo, String>, u64)> {
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return Some((
                Err("probe abandoned at deadline".to_string()),
                budget.as_millis() as u64,
            ));
        }
        let key = cache_key(url);
        let hkey = format!("head:{key}");
        {
            let now = Instant::now();
            let mut g = self.head_done.lock().unwrap_or_else(|e| e.into_inner());
            g.retain(|_, (at, ms, _)| head_entry_live(at, *ms, now));
            if let Some((_, ms, r)) = g.get(&hkey) {
                return Some((r.clone(), *ms));
            }
        }
        let head = self.head_prober.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let prober = match head {
            Some(h) => h,
            None => self.prober.lock().unwrap_or_else(|e| e.into_inner()).clone()?,
        };
        let (tx, rx) = std::sync::mpsc::channel::<(Result<ProbeInfo, String>, u64)>();
        let owned_url = url.to_string();
        if std::thread::Builder::new()
            .name("pmsshim-probe-timed".into())
            .spawn(move || {
                let started = Instant::now();
                let r = prober(&owned_url, budget);
                let _ = tx.send((r, started.elapsed().as_millis() as u64));
            })
            .is_err()
        {
            // No thread, no verdict: report the same unknown as an abandonment
            // (never the legacy no-prober `None`, which callers treat as
            // unverified-and-publishable).
            return Some((
                Err("probe abandoned at deadline".to_string()),
                budget.as_millis() as u64,
            ));
        }
        let grace = Duration::from_millis(250);
        let until = Instant::now() + budget + grace;
        let outcome = loop {
            if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                break None;
            }
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break None;
            }
            match rx.recv_timeout(left.min(Duration::from_millis(20))) {
                Ok(v) => break Some(v),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break None,
            }
        };
        match outcome {
            Some((r, ms)) => {
                // A prober honouring its deadline returns its OWN error at
                // ~budget, beating this wrapper's timeout — that is still an
                // abandonment (unknown pair), not a hard failure: normalise it
                // to the sentinel so callers don't evict on it.
                if r.is_err() && ms as u128 >= budget.as_millis() {
                    return Some((
                        Err("probe abandoned at deadline".to_string()),
                        ms,
                    ));
                }
                if r.is_ok() {
                    let mut g = self.head_done.lock().unwrap_or_else(|e| e.into_inner());
                    let now = Instant::now();
                    g.retain(|_, (at, ms, _)| head_entry_live(at, *ms, now));
                    if g.len() >= MAX_ENTRIES {
                        g.clear();
                    }
                    g.insert(hkey, (now, ms, r.clone()));
                }
                Some((r, ms))
            }
            None => Some((
                Err("probe abandoned at deadline".to_string()),
                budget.as_millis() as u64,
            )),
        }
    }

    /// Make the content-keyed half of the cache durable at `path`, loading what a previous run
    /// wrote. Called once at boot with `p2p_state_candidates()[0]/probe-cache.json`, beside the
    /// swarm state. A torrent's probe is what costs 10 s on a 4K remux (the container header and the
    /// tail cues come back from the swarm), so paying it once per file rather than once per relaunch
    /// is the point. A missing, unreadable or stale-format file just means an empty cache.
    pub fn attach(&self, path: PathBuf) {
        let loaded = std::fs::read(&path)
            .ok()
            .and_then(|b| serde_json::from_slice::<HashMap<String, ProbeInfo>>(&b).ok())
            .unwrap_or_default();
        if !loaded.is_empty() {
            let mut g = self.core.done.lock().unwrap_or_else(|e| e.into_inner());
            let now = Instant::now();
            for (k, v) in loaded.into_iter().take(MAX_ENTRIES) {
                if content_key_of(&k).is_some() {
                    g.insert(k, (now, Ok(v)));
                }
            }
            trim(&mut g, now);
        }
        *self.core.disk.lock().unwrap_or_else(|e| e.into_inner()) = Some(path);
        // Start the single debounced saver now that there is somewhere to write.
        let mut handle = self.save_handle.lock().unwrap_or_else(|e| e.into_inner());
        if handle.is_none() && !self.core.saver_failed.load(Ordering::SeqCst) {
            let core = Arc::clone(&self.core);
            match std::thread::Builder::new().name("pmsshim-probe-save".into()).spawn(move || {
                probe_saver_loop(core)
            }) {
                Ok(h) => *handle = Some(h),
                Err(_) => self.core.saver_failed.store(true, Ordering::SeqCst),
            }
        }
    }

    /// Coalesce a newly probed entry into the background saver's next pass
    /// instead of writing the whole file on the probing thread. Falls back to a
    /// synchronous save when no saver thread could start.
    fn schedule_save(&self) {
        if self.core.saver_failed.load(Ordering::SeqCst) {
            self.core.gen.fetch_add(1, Ordering::SeqCst);
            self.core.save_now();
        } else {
            self.core.mark_dirty();
        }
    }

    /// Flush any pending save now (the saver's own path, and the test seam).
    #[allow(dead_code)]
    pub(crate) fn flush_save(&self) -> bool {
        self.core.save_now()
    }

    #[cfg(test)]
    fn durable_writes(&self) -> u64 {
        self.core.writes.load(Ordering::SeqCst)
    }

    /// A cached answer, without probing.
    pub fn cached(&self, url: &str) -> Option<Result<ProbeInfo, String>> {
        self.cached_keyed(&cache_key(url))
    }

    /// A cached answer under an explicit key, without probing. A content key never expires (the
    /// infohash fixes the bytes); a URL key lasts [`PROBE_TTL`].
    pub fn cached_keyed(&self, key: &str) -> Option<Result<ProbeInfo, String>> {
        let g = self.core.done.lock().unwrap_or_else(|e| e.into_inner());
        g.get(key)
            .filter(|(at, _)| content_key_of(key).is_some() || at.elapsed() < PROBE_TTL)
            .map(|(_, r)| r.clone())
    }

    /// [`probe`](Self::probe) for a stream ranked from `marker`: a torrent is keyed by its
    /// content (`hash` + file), everything else by its URL. `url` is always what the prober opens.
    pub fn probe_for(
        &self,
        marker: &str,
        file_idx: Option<u32>,
        url: &str,
    ) -> Option<Result<ProbeInfo, String>> {
        match content_key(marker, file_idx) {
            Some(key) => self.probe_keyed(&key, url),
            None => self.probe(url),
        }
    }

    /// [`cached`](Self::cached) for a stream ranked from `marker`.
    pub fn cached_for(
        &self,
        marker: &str,
        file_idx: Option<u32>,
        url: &str,
    ) -> Option<Result<ProbeInfo, String>> {
        match content_key(marker, file_idx) {
            Some(key) => self.cached_keyed(&key),
            None => self.cached(url),
        }
    }

    /// The `inflight` key `marker`/`url` probe under (see [`cached_for`](Self::cached_for)).
    fn inflight_key(&self, marker: &str, file_idx: Option<u32>, url: &str) -> String {
        match content_key(marker, file_idx) {
            Some(key) => key,
            None => cache_key(url),
        }
    }

    /// Whether a probe for this stream is already running (or claimed by a
    /// pre-probe thread that has not started yet). The detail read's
    /// pre-probe spawn checks this — and [`claim_for`](Self::claim_for) —
    /// instead of only the `done` cache, because the in-flight window lasts
    /// up to [`PROBE_DEADLINE`] and every concurrent detail read used to
    /// spawn another thread that then queued on this key's gate.
    pub fn inflight_for(&self, marker: &str, file_idx: Option<u32>, url: &str) -> bool {
        let key = self.inflight_key(marker, file_idx, url);
        self.inflight
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(&key)
    }

    /// Claim the in-flight slot for this stream if nobody holds it. `true`
    /// for the one caller that claimed it (which must then probe or
    /// [`release_claim_for`](Self::release_claim_for) if it cannot), `false`
    /// when a probe is already running/claimed. The claim only registers the
    /// per-key gate [`probe_keyed`](Self::probe_keyed) reuses; it does not
    /// hold the gate lock, so a decision-time probe that finds the gate
    /// still serialises on the pre-probe thread's probe as before.
    pub fn claim_for(&self, marker: &str, file_idx: Option<u32>, url: &str) -> bool {
        let key = self.inflight_key(marker, file_idx, url);
        let mut g = self.inflight.lock().unwrap_or_else(|e| e.into_inner());
        if g.contains_key(&key) {
            return false;
        }
        g.insert(key, Arc::new(Mutex::new(())));
        true
    }

    /// Drop a claim whose thread never spawned (see
    /// [`claim_for`](Self::claim_for)).
    pub fn release_claim_for(&self, marker: &str, file_idx: Option<u32>, url: &str) {
        let key = self.inflight_key(marker, file_idx, url);
        self.inflight
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&key);
    }

    /// Probe (or wait for the probe already running). `None` when no prober is installed (host
    /// runs of the bin, tests): the caller keeps the label guesses.
    ///
    /// The `done`/`inflight` maps are keyed by [`cache_key`] (host+path, no query), but the prober
    /// is invoked with the caller's original `url` byte-identical \u2014 the first URL to ask
    /// determines the probe URL, and later re-signed URLs for the same file reuse its result.
    pub fn probe(&self, url: &str) -> Option<Result<ProbeInfo, String>> {
        self.probe_keyed(&cache_key(url), url)
    }

    /// [`probe`](Self::probe) under an explicit key. The prober still opens the caller's `url`
    /// byte-identical; only the entry it fills is named by `key`.
    pub fn probe_keyed(&self, key: &str, url: &str) -> Option<Result<ProbeInfo, String>> {
        if let Some(r) = self.cached_keyed(key) {
            return Some(r);
        }
        let prober = self.prober.lock().unwrap_or_else(|e| e.into_inner()).clone()?;
        let gate = self.inflight.lock().unwrap_or_else(|e| e.into_inner()).entry(key.to_string()).or_default().clone();
        let _held = gate.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(r) = self.cached_keyed(key) {
            return Some(r);
        }
        let r = prober(url, PROBE_DEADLINE);
        let content = content_key_of(key).is_some();
        // YouTube 403s are transient (IP throttling / edge variance): caching a googlevideo failure
        // would freeze the shelf as empty. A content key never caches a failure either: the same
        // file becomes readable the moment the swarm delivers its header, and freezing that refusal
        // would turn a slow start into a permanent one.
        let cacheable = r.is_ok() || (!content && !url.contains("googlevideo.com"));
        if cacheable {
            let mut g = self.core.done.lock().unwrap_or_else(|e| e.into_inner());
            let now = Instant::now();
            g.insert(key.to_string(), (now, r.clone()));
            trim(&mut g, now);
            drop(g);
            if content {
                self.schedule_save();
            }
        }
        self.inflight.lock().unwrap_or_else(|e| e.into_inner()).remove(key);
        Some(r)
    }

    /// Push every entry's age back by `d`, so a test can observe both the expiry rules without
    /// waiting 30 minutes.
    #[cfg(test)]
    fn age(&self, d: Duration) {
        let mut g = self.core.done.lock().unwrap_or_else(|e| e.into_inner());
        for (at, _) in g.values_mut() {
            *at = at.checked_sub(d).unwrap_or(*at);
        }
    }

}

/// Hold at most [`MAX_ENTRIES`], dropping the oldest first. Expiry alone never bounded the map: a
/// session that plays many titles keeps every entry fresh, and a longer TTL would only make that
/// worse.
fn trim(g: &mut HashMap<String, (Instant, Result<ProbeInfo, String>)>, now: Instant) {
    g.retain(|k, (at, _)| content_key_of(k).is_some() || now.duration_since(*at) < PROBE_TTL);
    if g.len() <= MAX_ENTRIES {
        return;
    }
    let mut ages: Vec<(Instant, String)> = g.iter().map(|(k, (at, _))| (*at, k.clone())).collect();
    ages.sort_unstable();
    for (_, k) in ages.into_iter().take(g.len() - MAX_ENTRIES) {
        g.remove(&k);
    }
}

/// Why this probed stream cannot direct-play, or `None` when it can.
pub fn refusal(p: &ProbeInfo) -> Option<String> {
    let Some(v) = &p.video else { return Some("This stream has no video track.".into()) };
    if !p.video_decodable {
        return Some(format!("This TV cannot play {} video.", v.codec.to_uppercase()));
    }
    if !p.audio.is_empty() && !p.audio.iter().any(|a| a.decodable) {
        let codecs: Vec<String> = p.audio.iter().map(|a| audio_name(a)).collect();
        return Some(format!("Audio format not supported on this TV ({}). Pick another stream.", codecs.join(", ")));
    }
    None
}

fn audio_name(a: &Audio) -> String {
    match (a.codec.as_str(), a.profile) {
        ("dts", 60) => "DTS-HD MA".into(),
        ("dts", _) => "DTS".into(),
        ("truehd", _) => "TrueHD".into(),
        ("eac3", _) => "E-AC-3".into(),
        (c, _) => c.to_uppercase(),
    }
}

fn trc_name(t: i32) -> Option<&'static str> {
    match t {
        16 => Some("smpte2084"),
        18 => Some("arib-std-b67"),
        1 => Some("bt709"),
        _ => None,
    }
}

fn res_class(w: i32, h: i32) -> &'static str {
    if w >= 3200 || h >= 1800 {
        "4k"
    } else if h >= 1000 || w >= 1900 {
        "1080"
    } else if h >= 700 || w >= 1260 {
        "720"
    } else if h >= 560 {
        "576"
    } else {
        "sd"
    }
}

/// Overwrite a guessed `Media` block with what the probe found. Sidecar (addon) subtitle rows
/// already on the part are kept after the embedded ones.
pub fn apply(media: &mut Value, p: &ProbeInfo) {
    apply_with(media, p, &AudioLanguage::Original)
}

/// `apply` with the seated viewer's Audio > Language choice. The chosen track is published as the
/// PMS `selected` stream; upstream's route ranks a selected non-default track ABOVE every language
/// preference, so this is the one place the shim must get the viewer's intent right.
pub fn apply_with(media: &mut Value, p: &ProbeInfo, pref: &AudioLanguage) {
    let part_id = media["Part"][0]["id"].as_i64().unwrap_or(0);
    let sidecars: Vec<Value> = media["Part"][0]["Stream"]
        .as_array()
        .map(|v| v.iter().filter(|s| s["external"].as_bool() == Some(true)).cloned().collect())
        .unwrap_or_default();
    let mut streams: Vec<Value> = Vec::new();
    let mut index = 0;
    if let Some(v) = &p.video {
        media["videoCodec"] = json!(v.codec);
        media["width"] = json!(v.width);
        media["height"] = json!(v.height);
        media["videoResolution"] = json!(res_class(v.width, v.height));
        media["videoFrameRate"] = json!(if v.fps >= 49.0 { "60p" } else if v.fps >= 29.0 { "NTSC" } else { "24p" });
        media["videoProfile"] = json!(if v.codec == "hevc" && v.bit_depth >= 10 { "main 10" } else { "" });
        let mut s = json!({
            "id": part_id * 10 + 1, "streamType": 1, "codec": v.codec, "index": index,
            "width": v.width, "height": v.height, "frameRate": v.fps, "bitDepth": v.bit_depth,
            "displayTitle": format!("{} ({})", res_class(v.width, v.height).to_uppercase(), v.codec.to_uppercase()),
            "selected": true, "default": true,
        });
        if let Some(t) = trc_name(v.color_trc) {
            s["colorTrc"] = json!(t);
        }
        if v.color_primaries == 9 {
            s["colorPrimaries"] = json!("bt2020");
        }
        if v.color_space == 9 {
            s["colorSpace"] = json!("bt2020nc");
        }
        if let Some(d) = &v.dovi {
            // A profile-7 dual-layer remux with an HDR10 (6) or SDR-compatible (1) base plays as
            // that base: no DOVI keys at all, so the route treats it as plain HEVC (PLAYBACK.md).
            let p7_as_base = d.profile == 7 && matches!(d.bl_compat, 1 | 6);
            if !p7_as_base {
                s["DOVIPresent"] = json!(true);
                s["DOVIProfile"] = json!(d.profile);
                s["DOVILevel"] = json!(d.level);
                s["DOVIBLCompatID"] = json!(d.bl_compat);
                s["DOVIRPUPresent"] = json!(d.rpu);
                s["DOVIELPresent"] = json!(d.el);
                s["DOVIBLPresent"] = json!(d.bl);
                s["DOVIVersion"] = json!("1.0");
            }
        }
        streams.push(s);
        index += 1;
    }
    // Original is the DEFAULT for every viewer: the container's own default track is the
    // original-language one on the multi-audio releases the probe sees. Only a named language
    // overrides it. A session track choice still outranks both in the route.
    let commentary = |a: &Audio| a.title.to_ascii_lowercase().contains("commentary");
    let default_or_first = || {
        // A release that flags a commentary track as the container default still means the
        // original-language DIALOGUE, not the commentary: skip it when another track can serve.
        // A natively decoded track outranks an app-converted one at the same language: the
        // app's conversion is a downmix (or a re-encode), the set's own decoder is the file.
        // Width is the guard: a native STEREO sibling does not outrank a surround default the
        // app would convert (kept surround by the AC-3 lane, or mixed by the PCM lane exactly
        // as before this preference existed).
        let converted = p.audio.iter()
            .find(|a| a.default && a.decodable && !a.native && !commentary(a));
        let converted_width = converted.map(|a| a.channels);
        // Tier 2 must also stay in the converted default's language: an English native
        // sibling does not outrank a German DTS default in Original mode.
        let converted_lang = converted.map(|a| crate::shim_media::lang_key(&a.language));
        let native_ok = |a: &Audio| {
            converted_width.map_or(true, |w| a.channels >= w)
                && converted_lang.as_ref().map_or(true, |l| l.is_empty() || crate::shim_media::lang_key(&a.language) == *l)
        };
        p.audio.iter().position(|a| a.default && a.native && !commentary(a) && native_ok(a))
            .or_else(|| p.audio.iter().position(|a| a.native && !commentary(a) && native_ok(a)))
            .or_else(|| p.audio.iter().position(|a| a.default && a.decodable && !commentary(a)))
            .or_else(|| p.audio.iter().position(|a| a.decodable && !commentary(a)))
            .or_else(|| p.audio.iter().position(|a| a.default && a.decodable))
            .or_else(|| p.audio.iter().position(|a| a.decodable))
            .unwrap_or(0)
    };
    let pick = match pref {
        AudioLanguage::Original => default_or_first(),
        AudioLanguage::Named(want) => {
            let code = crate::shim_media::lang_key(want);
            // A native track in the wanted language outranks an app-converted one in it, for
            // the same reason (and width guard) as the default pick above.
            let converted_width = p.audio.iter()
                .find(|a| a.decodable && !a.native && !commentary(a)
                    && !code.is_empty() && crate::shim_media::lang_key(&a.language) == code)
                .map(|a| a.channels);
            p.audio.iter().position(|a| {
                !code.is_empty() && a.native && !commentary(a)
                    && converted_width.map_or(true, |w| a.channels >= w)
                    && crate::shim_media::lang_key(&a.language) == code
            })
            .or_else(|| p.audio.iter().position(|a| {
                !code.is_empty() && a.decodable && !commentary(a)
                    && crate::shim_media::lang_key(&a.language) == code
            }))
            .unwrap_or_else(default_or_first)
        }
    };
    for (n, a) in p.audio.iter().enumerate() {
        let atmos = a.profile == 30 && matches!(a.codec.as_str(), "eac3" | "truehd");
        let name = if atmos { format!("{} Atmos", audio_name(a)) } else { audio_name(a) };
        let lang = if a.language.is_empty() { "und".to_string() } else { a.language.clone() };
        streams.push(json!({
            "id": part_id * 10 + 2 + n as i64 * 1000, "streamType": 2, "codec": a.codec, "index": index,
            "channels": a.channels, "samplingRate": a.sample_rate,
            "language": lang, "languageCode": lang,
            "title": if a.title.is_empty() { name.clone() } else { a.title.clone() },
            "displayTitle": format!("{} ({} {}ch)", lang, name, a.channels),
            "selected": n == pick, "default": a.default,
        }));
        if n == pick {
            media["audioCodec"] = json!(a.codec);
            media["audioChannels"] = json!(a.channels);
        }
        index += 1;
    }
    for (n, s) in p.subtitles.iter().enumerate() {
        let lang = if s.language.is_empty() { "und".to_string() } else { s.language.clone() };
        streams.push(json!({
            "id": part_id * 10 + 3 + n as i64 * 1000, "streamType": 3, "codec": s.codec, "index": index,
            "language": lang, "languageCode": lang, "title": s.title,
            "displayTitle": format!("{} ({})", lang, s.codec.to_uppercase()),
            "forced": s.forced, "default": s.default, "selected": false,
        }));
        index += 1;
    }
    for mut s in sidecars {
        s["index"] = json!(index);
        streams.push(s);
        index += 1;
    }
    media["container"] = json!(p.container);
    if p.duration_ms > 0 {
        media["duration"] = json!(p.duration_ms);
        media["Part"][0]["duration"] = json!(p.duration_ms);
        if p.size > 0 {
            media["bitrate"] = json!(p.size * 8 / p.duration_ms);
        }
    }
    if p.size > 0 {
        media["Part"][0]["size"] = json!(p.size);
    }
    media["Part"][0]["container"] = json!(p.container);
    // The key's extension is not decoration: the PLAYER routes by it. `play-feed` engages its
    // segmented HLS demuxer only on a path ending `.m3u8` (`hls: segmented demux start`), and the
    // route's own streamable-container check reads the same name. A key left at the pre-probe
    // guess therefore contradicts the container beside it, and the stream is handed to the TV
    // pipeline as a container it is not: `container_of` answers `mkv` for an addon URL with no
    // file name, so a live HLS channel reached the pipeline as Matroska and refused to start.
    if let Some(ext) = part_ext(&p.container) {
        let key = media["Part"][0]["key"].as_str().unwrap_or_default().to_string();
        if let Some(rewritten) = with_part_ext(&key, ext) {
            media["Part"][0]["key"] = json!(rewritten);
        }
    }
    media["Part"][0]["Stream"] = Value::Array(streams);
}

/// The file extension a probed container is served under; `None` for a container this fork has no
/// spelling for, which leaves the key exactly as the addon's own naming produced it.
fn part_ext(container: &str) -> Option<&'static str> {
    Some(match container {
        "hls" => "m3u8",
        "mkv" => "mkv",
        "mp4" => "mp4",
        "webm" => "webm",
        "ts" => "ts",
        "avi" => "avi",
        "mov" => "mov",
        _ => return None,
    })
}

/// `…/file.mkv?query` → `…/file.m3u8?query`. Only a name that already ends in a media extension is
/// rewritten, so a Part key that names no file keeps whatever it had.
fn with_part_ext(key: &str, ext: &str) -> Option<String> {
    const KNOWN: [&str; 10] = [
        "mkv", "mp4", "m4v", "mov", "avi", "webm", "ts", "m2ts", "m3u8", "mpd",
    ];
    let (plain, query) = match key.split_once('?') {
        Some((plain, query)) => (plain, Some(query)),
        None => (key, None),
    };
    let (stem, old) = plain.rsplit_once('.')?;
    if !KNOWN.iter().any(|known| old.eq_ignore_ascii_case(known)) {
        return None;
    }
    Some(match query {
        Some(query) => format!("{stem}.{ext}?{query}"),
        None => format!("{stem}.{ext}"),
    })
}

#[cfg(test)]
mod tests {
    /// a real 2160p BluRay REMUX has `Chapter 01` … `Chapter 23` then
    /// `End Credits` ending at the container duration. That atom is the credits start.
    #[test]
    fn a_named_end_credits_chapter_becomes_a_final_marker() {
        let p = ProbeInfo {
            duration_ms: 9_654_048,
            chapters: vec![
                Chapter { start_ms: 0, end_ms: 9_000_000, title: "Chapter 23".into() },
                Chapter { start_ms: 9_057_631, end_ms: 9_654_048, title: "End Credits".into() },
            ],
            ..Default::default()
        };
        let m = credits_marker(&p).expect("the named chapter is the credits boundary");
        assert_eq!(m["type"], "credits");
        assert_eq!(m["startTimeOffset"], 9_057_631);
        assert_eq!(m["final"], true);
    }

    /// the same probe also feeds the player's Chapters strip. The shim must use
    /// the PMS field names the app's `convert_chapters` reads, with a 1-based index.
    #[test]
    fn container_chapters_become_pms_chapter_rows() {
        let p = ProbeInfo {
            chapters: vec![
                Chapter { start_ms: 0, end_ms: 20_000, title: "Main".into() },
                Chapter { start_ms: -1, end_ms: 5_000, title: "broken".into() },
                Chapter { start_ms: 20_000, end_ms: 27_000, title: "End Credits".into() },
            ],
            ..Default::default()
        };
        let rows = chapters_json(&p, "https://images.metahub.space/background/medium/tt1254207/img").expect("chapters");
        let rows = rows.as_array().unwrap();
        assert_eq!(rows.len(), 2, "a degenerate atom is dropped, not left as a hole");
        assert_eq!(rows[0]["index"], 1);
        assert_eq!(rows[0]["startTimeOffset"], 0);
        assert_eq!(rows[0]["tag"], "Main");
        assert_eq!(rows[1]["index"], 2);
        assert_eq!(rows[1]["tag"], "End Credits");
        // Every chapter carries the item backdrop as its still: the container
        // has no per-chapter images, and the strip asks at still size.
        assert_eq!(rows[0]["thumb"], "https://images.metahub.space/background/medium/tt1254207/img");
        assert_eq!(rows[1]["thumb"], "https://images.metahub.space/background/medium/tt1254207/img");
        assert!(chapters_json(&ProbeInfo::default(), "https://images.metahub.space/background/medium/tt1254207/img").is_none());
    }

    /// A movie's chapter still is its backdrop (`art`, landscape); an episode's
    /// is its own still (`thumb`, landscape) — the episode's `art` is the show
    /// backdrop every episode shares, and a movie's `thumb` is its portrait
    /// poster. An episode with no still falls back to `art`.
    #[test]
    fn a_chapters_thumb_is_the_items_landscape_still() {
        assert_eq!(chapter_thumb("movie-backdrop", "movie-poster", false), "movie-backdrop");
        assert_eq!(chapter_thumb("show-backdrop", "episode-still", true), "episode-still");
        assert_eq!(chapter_thumb("show-backdrop", "", true), "show-backdrop");
        assert_eq!(chapter_thumb("", "movie-poster", false), "");
    }

    /// an opening chapter becomes the PMS intro marker the Skip Intro pill reads.
    #[test]
    fn a_named_opening_chapter_becomes_a_non_final_intro_marker() {
        let p = ProbeInfo {
            duration_ms: 2_700_000,
            chapters: vec![
                Chapter { start_ms: 0, end_ms: 90_000, title: "Opening Titles".into() },
                Chapter { start_ms: 90_000, end_ms: 2_700_000, title: "Chapter 02".into() },
            ],
            ..Default::default()
        };
        let m = intro_marker(&p).expect("a short opening chapter");
        assert_eq!(m["type"], "intro");
        assert_eq!(m["startTimeOffset"], 0);
        assert_eq!(m["endTimeOffset"], 90_000);
        assert_eq!(m["final"], false);
    }

    /// a named recap / "previously on" chapter is its OWN Skip Recap marker,
    /// distinct from the title-sequence intro.
    #[test]
    fn a_named_recap_chapter_becomes_a_distinct_recap_marker() {
        let p = ProbeInfo {
            duration_ms: 2_700_000,
            chapters: vec![
                Chapter { start_ms: 0, end_ms: 90_000, title: "Previously On".into() },
                Chapter { start_ms: 90_000, end_ms: 150_000, title: "Opening Titles".into() },
            ],
            ..Default::default()
        };
        let r = recap_marker(&p).expect("a short recap chapter");
        assert_eq!(r["type"], "recap");
        assert_eq!(r["startTimeOffset"], 0);
        assert_eq!(r["endTimeOffset"], 90_000);
        // The recap chapter does NOT count as the title-sequence intro.
        assert_eq!(intro_marker(&p).unwrap()["type"], "intro", "a separate opening still fills the intro");
        // And a lone recap chapter is not an intro.
        let recap_only = ProbeInfo { duration_ms: 2_700_000, chapters: vec![Chapter { start_ms: 0, end_ms: 90_000, title: "Recap".into() }], ..Default::default() };
        assert!(intro_marker(&recap_only).is_none(), "recap is not the title sequence");
        assert!(recap_marker(&recap_only).is_some());
    }

    #[test]
    fn intro_chapters_must_be_early_and_short() {
        let mut p = ProbeInfo { duration_ms: 2_700_000, ..Default::default() };
        p.chapters = vec![Chapter { start_ms: 2_000_000, end_ms: 2_100_000, title: "Intro".into() }];
        assert!(intro_marker(&p).is_none(), "a late 'Intro' is not a title sequence");
        p.chapters = vec![Chapter { start_ms: 0, end_ms: 1_500_000, title: "Introduction".into() }];
        assert!(intro_marker(&p).is_none(), "a 25-minute 'Introduction' is not a skip");
    }

    /// Generic chapter names and mid-file credits do not invent a boundary.
    #[test]
    fn a_generic_chapter_or_a_mid_file_credits_chapter_is_no_marker() {
        let base = ProbeInfo { duration_ms: 3_600_000, ..Default::default() };
        let mut p = base.clone();
        p.chapters = vec![Chapter { start_ms: 3_000_000, end_ms: 3_600_000, title: "Chapter 24".into() }];
        assert!(credits_marker(&p).is_none(), "a generic name says nothing about credits");
        p.chapters = vec![Chapter { start_ms: 100_000, end_ms: 200_000, title: "Credits".into() }];
        assert!(credits_marker(&p).is_none(), "a credits chapter with a scene after it is not final");
    }
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Two re-signed debrid URLs for the same host+path but different query
    /// strings (`Signature`/`Expires`/`token`) must share one cache entry:
    /// the prober is called once, with the first URL byte-identical, and the
    /// second `probe`/`cached` returns that same `ProbeInfo`. Different
    /// paths, however, stay distinct entries; path bytes (including any
    /// credential embedded in the path) are never stripped.
    #[test]
    fn cache_key_normalizes_query_but_keeps_path() {
        let base = "https://cdn.debrid.example/videos/movie.mkv";
        let a = format!("{base}?Signature=AAA&Expires=111&token=one#frag");
        let b = format!("{base}?Signature=BBB&Expires=222&token=two");
        assert_eq!(cache_key(&a), cache_key(&b));
        assert_eq!(cache_key(&a), base);
        assert_ne!(cache_key(&a), cache_key("https://cdn.debrid.example/videos/other.mkv?Signature=AAA"));
        assert_ne!(
            cache_key("https://cdn.debrid.example/cred/secret-token-1/movie.mkv?x=1"),
            cache_key("https://cdn.debrid.example/cred/secret-token-2/movie.mkv?x=1"),
        );
        // Host casing folds; scheme casing folds; path casing does not.
        assert_eq!(cache_key("HTTPS://CDN.DEBRID.example/videos/m.mkv?x=1"), "https://cdn.debrid.example/videos/m.mkv");
        assert_ne!(cache_key("https://h.example/Videos/m.mkv?x=1"), cache_key("https://h.example/videos/m.mkv?x=1"));
    }

    #[test]
    fn res_signed_urls_for_same_file_probe_once() {
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = Arc::new(Mutex::new(Vec::new()));
        let probe_calls = calls.clone();
        let probe_seen = seen.clone();
        let cache = ProbeCache::default();
        cache.set_prober(Arc::new(move |url: &str, _deadline| {
            probe_calls.fetch_add(1, Ordering::SeqCst);
            probe_seen.lock().unwrap().push(url.to_string());
            Ok(ProbeInfo { container: "mkv".into(), ..Default::default() })
        }));
        let first = "https://cdn.debrid.example/videos/movie.mkv?Signature=AAA&Expires=111";
        let second = "https://cdn.debrid.example/videos/movie.mkv?Signature=BBB&Expires=222&token=two";

        let r1 = cache.probe(first).expect("prober installed");
        let r2 = cache.probe(second).expect("prober installed");
        assert_eq!(calls.load(Ordering::SeqCst), 1, "same host+path must probe once");
        assert_eq!(seen.lock().unwrap().as_slice(), [first.to_string()], "prober gets the first URL byte-identical");
        assert_eq!(r1.expect("ok").container, "mkv");
        assert_eq!(r2.expect("ok").container, "mkv");

        // `cached()` (the read-only path) also hits under the normalized key,
        // and a different path does not.
        assert!(cache.cached(second).is_some());
        assert!(cache.cached("https://cdn.debrid.example/videos/other.mkv?Signature=BBB").is_none());
        let _ = cache.probe("https://cdn.debrid.example/videos/other.mkv?Signature=BBB");
        assert_eq!(calls.load(Ordering::SeqCst), 2, "a different path probes separately");
    }

    #[test]
    fn head_probe_caches_its_elapsed_and_never_enters_the_movie_cache() {
        let calls = Arc::new(AtomicUsize::new(0));
        let probe_calls = calls.clone();
        let cache = ProbeCache::default();
        cache.set_head_prober(Arc::new(move |_url: &str, _deadline| {
            probe_calls.fetch_add(1, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(60));
            Ok(ProbeInfo { container: "mp4".into(), ..Default::default() })
        }));
        let url = "https://rr1---sn-h.example.googlevideo.com/videoplayback?id=abc&itag=701";
        let (r1, ms1) = cache.probe_head(url).expect("head prober installed");
        assert!(r1.is_ok());
        assert!(ms1 >= 55, "the run's own elapsed is measured, got {ms1}ms");
        let again = "https://rr1---sn-h.example.googlevideo.com/videoplayback?id=abc&itag=701&sig=other";
        let (r2, ms2) = cache.probe_head(again).expect("head prober installed");
        assert!(r2.is_ok());
        assert_eq!(calls.load(Ordering::SeqCst), 1, "the normalized key probes once");
        assert_eq!(ms2, ms1, "a cache hit returns the STORED elapsed, so the slow verdict is stable");
        assert!(cache.cached(url).is_none(), "a head verdict must not read as a movie probe");

        // Without a head prober the full prober answers (tests and host bins).
        let full_calls = Arc::new(AtomicUsize::new(0));
        let full_calls2 = full_calls.clone();
        let fallback = ProbeCache::default();
        fallback.set_prober(Arc::new(move |_url: &str, _deadline| {
            full_calls2.fetch_add(1, Ordering::SeqCst);
            Ok(ProbeInfo { container: "mkv".into(), ..Default::default() })
        }));
        let (r, _) = fallback.probe_head(url).expect("full prober fallback");
        assert_eq!(r.expect("ok").container, "mkv");
        assert_eq!(full_calls.load(Ordering::SeqCst), 1);

        // A failed head probe is not cached: the next publish retries it.
        let fail_calls = Arc::new(AtomicUsize::new(0));
        let fail_calls2 = fail_calls.clone();
        let failing = ProbeCache::default();
        failing.set_head_prober(Arc::new(move |_url: &str, _deadline| {
            if fail_calls2.fetch_add(1, Ordering::SeqCst) == 0 {
                Err("Status(403)".to_string())
            } else {
                Ok(ProbeInfo { container: "mp4".into(), ..Default::default() })
            }
        }));
        let (r, _) = failing.probe_head(url).expect("head prober installed");
        assert!(r.is_err());
        let (r, _) = failing.probe_head(url).expect("head prober installed");
        assert!(r.is_ok(), "the retry probes again");
        assert_eq!(fail_calls.load(Ordering::SeqCst), 2);
    }

    /// The same torrent file can arrive under a different engine URL after a restart
    /// (ephemeral port), so a URL key misses. Keyed by content it probes
    /// once; without that the TV re-read the container header and the tail cues from
    /// the swarm on every replay (5.7 s, then 10.7 s, on one part).
    #[test]
    fn a_new_engine_url_for_the_same_file_reuses_the_probe() {
        let calls = Arc::new(AtomicUsize::new(0));
        let probe_calls = calls.clone();
        let cache = ProbeCache::default();
        cache.set_prober(Arc::new(move |_url: &str, _deadline| {
            probe_calls.fetch_add(1, Ordering::SeqCst);
            Ok(ProbeInfo { container: "mkv".into(), ..Default::default() })
        }));
        let marker = "torrent:9bb5a1b259c6abf5451366b9c0ffee0123456789";
        let first = "http://127.0.0.1:43289/stream/aaaa";
        let second = "http://127.0.0.1:43289/stream/bbbb";

        assert!(cache.probe_for(marker, Some(0), first).is_some());
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(cache.probe_for(marker, Some(0), second).is_some());
        assert_eq!(calls.load(Ordering::SeqCst), 1, "same torrent file must probe once");
        assert!(cache.cached_for(marker, Some(0), second).is_some());

        // Another file of the same torrent is its own entry: a season pack has one
        // probe per episode, not one per torrent.
        assert!(cache.probe_for(marker, Some(1), first).is_some());
        assert_eq!(calls.load(Ordering::SeqCst), 2, "each file probes separately");
        // A non-torrent URL keeps the host+path key.
        let h = "https://cdn.debrid.example/videos/m.mkv?Signature=A";
        assert!(cache.probe_for(h, None, h).is_some());
        assert_eq!(calls.load(Ordering::SeqCst), 3);
    }

    /// A content key must not freeze a refusal for the TTL: the same file becomes
    /// readable the moment the swarm delivers its header, and the next resolve has
    /// to reach the prober again. URL keys keep today's behaviour (a refused debrid
    /// link stays refused).
    #[test]
    fn a_content_key_does_not_cache_a_failure() {
        let calls = Arc::new(AtomicUsize::new(0));
        let probe_calls = calls.clone();
        let cache = ProbeCache::default();
        cache.set_prober(Arc::new(move |_url: &str, _deadline| {
            match probe_calls.fetch_add(1, Ordering::SeqCst) {
                0 => Err("not openable yet".into()),
                _ => Ok(ProbeInfo { container: "mkv".into(), ..Default::default() }),
            }
        }));
        let marker = "torrent:1111111111111111111111111111111111111111";
        let url = "http://127.0.0.1:43289/stream/aaaa";
        assert!(cache.probe_for(marker, Some(0), url).expect("prober").is_err());
        assert!(cache.cached_for(marker, Some(0), url).is_none(), "a refusal is not a cached answer");
        assert!(cache.probe_for(marker, Some(0), url).expect("prober").is_ok());
        assert_eq!(calls.load(Ordering::SeqCst), 2, "the retry reaches the prober");
    }

    /// A content key cannot go stale, so it must outlive the URL TTL; a URL key must not.
    #[test]
    fn a_content_verdict_never_expires_but_a_url_one_does() {
        let cache = ProbeCache::default();
        cache.set_prober(Arc::new(|_url: &str, _deadline| {
            Ok(ProbeInfo { container: "mkv".into(), ..Default::default() })
        }));
        let marker = "torrent:2222222222222222222222222222222222222222";
        assert!(cache.probe_for(marker, Some(0), "http://127.0.0.1:1/stream/aa").is_some());
        assert!(cache.probe("https://cdn.example/v/m.mkv?Signature=A").is_some());
        cache.age(PROBE_TTL * 3);
        assert!(cache.cached_for(marker, Some(0), "http://127.0.0.1:1/stream/bb").is_some(), "content outlives the TTL");
        assert!(cache.cached("https://cdn.example/v/m.mkv?Signature=B").is_none(), "a URL verdict expires");
    }

    /// The point of `attach`: a reboot used to re-pay the probe (10 s on a 4K remux, because the
    /// payload is tmpfs and the header and tail cues come back from the swarm).
    #[test]
    fn a_content_verdict_survives_a_relaunch() {
        let dir = std::env::temp_dir().join(format!("pmsshim-probe-reload-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(PROBE_CACHE_FILE);
        let marker = "torrent:3333333333333333333333333333333333333333";
        let url = "http://127.0.0.1:1/stream/aa";
        {
            let cache = ProbeCache::default();
            cache.attach(path.clone());
            cache.set_prober(Arc::new(|_u: &str, _d| {
                Ok(ProbeInfo { container: "mkv".into(), duration_ms: 7200000, ..Default::default() })
            }));
            assert!(cache.probe_for(marker, Some(0), url).is_some());
            // A URL verdict is not durable state: it is a signed link's answer.
            assert!(cache.probe("https://cdn.example/v/m.mkv?Signature=A").is_some());
        }
        let again = ProbeCache::default();
        again.attach(path.clone());
        let hit = again.cached_for(marker, Some(0), url).expect("restored from disk");
        assert_eq!(hit.expect("ok").duration_ms, 7200000);
        assert!(again.cached("https://cdn.example/v/m.mkv?Signature=B").is_none(), "URL answers stay in RAM");
        // And a prober that must not run proves the hit above came from the file.
        again.set_prober(Arc::new(|_u: &str, _d| panic!("restored entry must not re-probe")));
        assert!(again.probe_for(marker, Some(0), url).is_some());
    }

    #[test]
    fn probe_saves_coalesce_and_never_resurrect_an_evicted_entry() {
        let dir = std::env::temp_dir().join(format!("pmsshim-probe-coalesce-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(PROBE_CACHE_FILE);
        let cache = ProbeCache::default();
        cache.core.debounce_ms.store(3_600_000, Ordering::SeqCst);
        cache.attach(path.clone());
        cache.set_prober(Arc::new(|_u: &str, _d| Ok(ProbeInfo { container: "mkv".into(), ..Default::default() })));
        for i in 0..8u32 {
            let marker = format!("torrent:{i:040x}");
            let _ = cache.probe_for(&marker, Some(0), "http://127.0.0.1:1/stream/aa");
        }
        assert_eq!(cache.durable_writes(), 0, "a burst inside the debounce writes nothing yet");
        assert!(cache.flush_save(), "flush writes the coalesced snapshot once");
        assert_eq!(cache.durable_writes(), 1);
        assert!(!cache.flush_save(), "a second flush with no new generation is a no-op");
        // An insert landing after a snapshot is pending, not lost, and a later
        // flush carries it (generation check) without resurrecting evictions:
        // evict the oldest by overflowing, flush, reload — the evicted key stays gone.
        for i in 8..(MAX_ENTRIES + 4) {
            let marker = format!("torrent:{i:040x}");
            let _ = cache.probe_for(&marker, Some(0), "http://127.0.0.1:1/stream/aa");
        }
        assert!(cache.flush_save());
        drop(cache);
        let again = ProbeCache::default();
        again.attach(path.clone());
        let oldest = "torrent:0000000000000000000000000000000000000000";
        assert!(again.cached_for(oldest, Some(0), "http://127.0.0.1:1/stream/aa").is_none(), "evicted entries are not resurrected");
        let newest = format!("torrent:{:040x}", MAX_ENTRIES + 3);
        assert!(again.cached_for(&newest, Some(0), "http://127.0.0.1:1/stream/aa").is_some());
    }

    /// `PROBE_TTL` alone never bounded the map: a long session keeps every entry fresh, so the
    /// ceiling has to evict by age.
    #[test]
    fn the_cache_drops_the_oldest_past_its_ceiling() {
        let cache = ProbeCache::default();
        cache.set_prober(Arc::new(|_u: &str, _d| {
            Ok(ProbeInfo { container: "mkv".into(), ..Default::default() })
        }));
        for i in 0..(MAX_ENTRIES + 8) {
            let marker = format!("torrent:{i:040x}");
            let _ = cache.probe_for(&marker, Some(0), "http://127.0.0.1:1/stream/aa");
        }
        let len = cache.core.done.lock().unwrap().len();
        assert_eq!(len, MAX_ENTRIES, "the ceiling holds");
        let oldest = "torrent:0000000000000000000000000000000000000000";
        assert!(cache.cached_for(oldest, Some(0), "http://127.0.0.1:1/stream/aa").is_none(), "oldest evicted");
        let newest = format!("torrent:{:040x}", MAX_ENTRIES + 7);
        assert!(cache.cached_for(&newest, Some(0), "http://127.0.0.1:1/stream/aa").is_some());
    }

    /// With no named language the original track wins even when an English dub is present.
    #[test]
    fn the_default_pick_keeps_the_original_track_over_an_english_dub() {
        let mut p = p7(6);
        p.audio = vec![
            Audio { codec: "ac3".into(), language: "rus".into(), default: true, decodable: true, ..Default::default() },
            Audio { codec: "eac3".into(), language: "eng".into(), decodable: true, ..Default::default() },
        ];
        let mut m = json!({"Part": [{"id": 5}]});
        apply(&mut m, &p);
        let s = &m["Part"][0]["Stream"];
        assert_eq!(s[1]["selected"], true);
        assert_eq!(s[2]["selected"], false);
    }

    /// A viewer who explicitly picks English still gets it: the named language overrides the
    /// default. The fold is deliberately the same one the addon subtitle filter uses.
    #[test]
    fn a_named_english_preference_still_selects_the_english_track() {
        let mut p = p7(6);
        p.audio = vec![
            Audio { codec: "ac3".into(), language: "rus".into(), default: true, decodable: true, ..Default::default() },
            Audio { codec: "eac3".into(), language: "eng".into(), decodable: true, ..Default::default() },
        ];
        let mut m = json!({"Part": [{"id": 5}]});
        apply_with(&mut m, &p, &AudioLanguage::Named("en".into()));
        let s = &m["Part"][0]["Stream"];
        assert_eq!(s[1]["selected"], false);
        assert_eq!(s[2]["selected"], true);
    }

    /// Settings > Audio > Language = Original is an explicit empty-string choice. It must keep
    /// the file's original track even when a decodable English dub is also present.
    #[test]
    fn an_original_preference_keeps_the_containers_default_track() {
        let mut p = p7(6);
        p.audio = vec![
            Audio { codec: "ac3".into(), language: "spa".into(), default: true, decodable: true, ..Default::default() },
            Audio { codec: "eac3".into(), language: "eng".into(), decodable: true, ..Default::default() },
        ];
        let mut m = json!({"Part": [{"id": 5}]});
        apply_with(&mut m, &p, &AudioLanguage::Original);
        let s = &m["Part"][0]["Stream"];
        assert_eq!(s[1]["selected"], true, "the Spanish original must stay selected");
        assert_eq!(s[2]["selected"], false);
        assert_eq!(m["audioCodec"], "ac3");
    }

    /// A stated language still wins over the container default, and is matched by folded code
    /// (`es` against a probe's `spa`) the same way the addon subtitle filter works.
    #[test]
    fn a_named_preference_selects_that_language_over_the_default() {
        let mut p = p7(6);
        p.audio = vec![
            Audio { codec: "ac3".into(), language: "eng".into(), default: true, decodable: true, ..Default::default() },
            Audio { codec: "eac3".into(), language: "spa".into(), decodable: true, ..Default::default() },
        ];
        let mut m = json!({"Part": [{"id": 5}]});
        apply_with(&mut m, &p, &AudioLanguage::Named("es".into()));
        let s = &m["Part"][0]["Stream"];
        assert_eq!(s[1]["selected"], false);
        assert_eq!(s[2]["selected"], true);
    }

    /// A default DTS the app must convert (no native path) does not outrank a native AC-3
    /// sibling in the same language: the sibling plays its own surround, the DTS would be
    /// downmixed to stereo (or re-encoded). An explicit player pick still outranks this.
    #[test]
    fn a_native_sibling_beats_an_app_converted_default() {
        let mut p = p7(6);
        p.audio = vec![
            Audio { codec: "dts".into(), channels: 6, language: "eng".into(), default: true, decodable: true, native: false, ..Default::default() },
            Audio { codec: "ac3".into(), channels: 6, language: "eng".into(), decodable: true, native: true, ..Default::default() },
        ];
        let mut m = json!({"Part": [{"id": 5}]});
        apply_with(&mut m, &p, &AudioLanguage::Original);
        let s = &m["Part"][0]["Stream"];
        assert_eq!(s[1]["selected"], false, "the app-converted DTS default is not picked");
        assert_eq!(s[2]["selected"], true, "the native AC-3 sibling is picked");
    }

    /// The width guard on that preference: a native STEREO sibling does not outrank a
    /// surround default the app converts — the conversion (AC-3 lane, or the PCM downmix as
    /// before) keeps more of the track than the stereo sibling plays.
    #[test]
    fn a_narrower_native_sibling_does_not_beat_a_surround_default_it_would_convert() {
        let mut p = p7(6);
        p.audio = vec![
            Audio { codec: "dts".into(), channels: 6, language: "eng".into(), default: true, decodable: true, native: false, ..Default::default() },
            Audio { codec: "aac".into(), channels: 2, language: "eng".into(), decodable: true, native: true, ..Default::default() },
        ];
        let mut m = json!({"Part": [{"id": 5}]});
        apply_with(&mut m, &p, &AudioLanguage::Original);
        let s = &m["Part"][0]["Stream"];
        assert_eq!(s[1]["selected"], true, "the surround DTS default stays picked");
        assert_eq!(s[2]["selected"], false);
    }

    /// Tier 2 keeps the converted default's language: an English native sibling does not
    /// outrank a German surround default in Original mode (the width guard alone would
    /// have let it, at equal widths).
    #[test]
    fn a_native_sibling_in_another_language_does_not_beat_the_converted_default() {
        let mut p = p7(6);
        p.audio = vec![
            Audio { codec: "dts".into(), channels: 6, language: "ger".into(), default: true, decodable: true, native: false, ..Default::default() },
            Audio { codec: "ac3".into(), channels: 6, language: "eng".into(), decodable: true, native: true, ..Default::default() },
        ];
        let mut m = json!({"Part": [{"id": 5}]});
        apply_with(&mut m, &p, &AudioLanguage::Original);
        let s = &m["Part"][0]["Stream"];
        assert_eq!(s[1]["selected"], true, "the German DTS default stays picked");
        assert_eq!(s[2]["selected"], false);
    }

    /// The player's fork lanes read the track's own rate off the Media: the AC3 encode lane
    /// declares at 48 kHz only, and the PCM lane states the exact rate in its `pcmInfo`. The probe
    /// already knows it, so the shim must say it — without `samplingRate` every track arrived with
    /// "rate not told" and the TrueHD Load was refused outright (TV log 2026-11-01).
    #[test]
    fn audio_streams_publish_the_probed_sampling_rate() {
        let mut p = p7(6);
        p.audio[0].channels = 8;
        p.audio[0].sample_rate = 48_000;
        let mut m = json!({"Part": [{"id": 5}]});
        apply(&mut m, &p);
        let audio = &m["Part"][0]["Stream"][1];
        assert_eq!(audio["streamType"], 2);
        assert_eq!(audio["samplingRate"], 48_000);
        assert_eq!(audio["channels"], 8);
    }

    fn p7(bl_compat: u8) -> ProbeInfo {
        ProbeInfo {
            container: "mkv".into(),
            duration_ms: 7_200_000,
            size: 72_000_000_000,
            video: Some(Video { codec: "hevc".into(), width: 3840, height: 2160, fps: 23.976, bit_depth: 10, color_trc: 16, color_primaries: 9, color_space: 9,
                dovi: Some(Dovi { profile: 7, level: 6, bl_compat, rpu: true, el: true, bl: true }), ..Default::default() }),
            video_decodable: true,
            audio: vec![
                Audio { codec: "truehd".into(), profile: 30, channels: 8, language: "eng".into(), default: true, decodable: false, ..Default::default() },
                Audio { codec: "ac3".into(), channels: 6, language: "eng".into(), decodable: true, ..Default::default() },
            ],
            subtitles: vec![Sub { codec: "subrip".into(), language: "eng".into(), ..Default::default() }],
            chapters: Vec::new(),
        }
    }

    #[test]
    fn english_commentary_does_not_outrank_english_dialogue() {
        let mut p = p7(6);
        p.audio = vec![
            Audio { codec: "ac3".into(), language: "en".into(), title: "Director commentary".into(), default: true, decodable: true, ..Default::default() },
            Audio { codec: "eac3".into(), language: "en-US".into(), decodable: true, ..Default::default() },
        ];
        let mut m = json!({"Part": [{"id": 5}]}); apply(&mut m, &p);
        assert_eq!(m["Part"][0]["Stream"][2]["selected"], true);
        assert_eq!(m["audioCodec"], "eac3");
    }

    #[test]
    fn p7_with_hdr10_base_drops_dovi_and_selects_decodable_audio() {
        let mut m = json!({"Part": [{"id": 5, "Stream": [{"streamType": 3, "external": true, "key": "/library/streams/9.srt"}]}]});
        apply(&mut m, &p7(6));
        let s = &m["Part"][0]["Stream"];
        assert!(s[0].get("DOVIPresent").is_none());
        assert_eq!(s[0]["colorTrc"], "smpte2084");
        assert_eq!(s[1]["selected"], false);
        assert_eq!(s[2]["selected"], true);
        assert_eq!(s[4]["key"], "/library/streams/9.srt");
        assert_eq!(m["videoResolution"], "4k");
        assert_eq!(m["bitrate"], 80_000);
        assert!(refusal(&p7(6)).is_none());
    }

    #[test]
    fn p8_keeps_dovi_and_undecodable_audio_refuses() {
        let mut p = p7(1);
        p.video.as_mut().unwrap().dovi = Some(Dovi { profile: 8, level: 6, bl_compat: 1, rpu: true, el: false, bl: true });
        let mut m = json!({"Part": [{"id": 5}]});
        apply(&mut m, &p);
        assert_eq!(m["Part"][0]["Stream"][0]["DOVIProfile"], 8);
        p.audio.retain(|a| !a.decodable);
        assert!(refusal(&p).unwrap().contains("TrueHD"));
    }

    /// A live addon channel whose URL names no file is ranked as `mkv` — `container_of` has
    /// nothing to guess from — and the probe is what finds out it is HLS. The Part key must follow
    /// the probe: the player picks its segmented HLS demuxer by that `.m3u8` path, so a key left
    /// at `.mkv` sent a live channel to the TV pipeline as Matroska and it refused to start.
    #[test]
    fn a_probed_part_key_takes_the_extension_of_what_the_stream_really_is() {
        let mut p = ProbeInfo {
            container: "hls".into(),
            video: Some(Video {
                codec: "h264".into(),
                width: 1280,
                height: 720,
                fps: 25.0,
                bit_depth: 8,
                ..Default::default()
            }),
            video_decodable: true,
            audio: vec![Audio {
                codec: "aac".into(),
                channels: 2,
                decodable: true,
                ..Default::default()
            }],
            ..Default::default()
        };
        let mut m = json!({"container": "mkv", "Part": [{"id": 7, "key": "/library/parts/7000/0/file.mkv?x=1", "container": "mkv"}]});
        apply(&mut m, &p);
        assert_eq!(m["container"], "hls");
        assert_eq!(m["Part"][0]["key"], "/library/parts/7000/0/file.m3u8?x=1");
        assert_eq!(m["Part"][0]["container"], "hls");
        p.container = "mp4".into();
        let mut m = json!({"Part": [{"id": 7, "key": "/library/parts/7000/0/file.mkv", "container": "mkv"}]});
        apply(&mut m, &p);
        assert_eq!(m["Part"][0]["key"], "/library/parts/7000/0/file.mp4");
        // A key that already says what the stream is is left alone, and so is one that names no file.
        p.container = "hls".into();
        let mut m = json!({"Part": [{"id": 7, "key": "/library/parts/7000/0/file.m3u8"}]});
        apply(&mut m, &p);
        assert_eq!(m["Part"][0]["key"], "/library/parts/7000/0/file.m3u8");
        let mut m = json!({"Part": [{"id": 7, "key": "/library/parts/7000/0/file"}]});
        apply(&mut m, &p);
        assert_eq!(m["Part"][0]["key"], "/library/parts/7000/0/file", "nothing to rename");
    }
}
