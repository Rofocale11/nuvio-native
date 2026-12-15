//! The torrent engine: vendored pure-Rust seedpipe, run in-process.
//!
//! This facade is the old `libsbengine.so` (Nuvio Engine/libtorrent) surface —
//! same function names, same stats block, same resolve/warm/stop semantics the
//! shim codes against — reimplemented over seedpipe (`vendor/seedpipe`,
//! Apache-2.0) so no C++ library is dlopened any more. What changed underneath:
//!
//! - one tokio runtime inside this module owns the seedpipe `Engine` and its
//!   loopback HTTP server; `start_engine` builds both on the boot thread and
//!   every other entry point is a cheap clone-out of the handles;
//! - payload is seedpipe's RAM slab pool, never files: there is no window
//!   directory and no resume file. The engine runs on its in-memory store
//!   (upstream's `NoStore`), so nothing about a torrent survives a restart —
//!   the fork's one-store rule (`nuvio.redb`) owns all durable state, and
//!   seedpipe's own redb persistence can be adopted later only if cold
//!   metadata after a restart ever hurts;
//! - `stream()` no longer waits for a C++ "prepared stream": once metadata is
//!   in, the URL is seedpipe's `/stream/{info_hash}/{file}` on our ephemeral
//!   loopback port, and a reader exists only when the demuxer actually GETs.
//!   Starting the download ahead of the probe is a seedpipe prebuffer
//!   session, opened in `resolve_open` before the prebuffer gate;
//! - the configuration is upstream's TV profile verbatim — 32 MiB payload
//!   cache, 40 peers, 16 dials, one hash thread, the TV scheduler — with the
//!   burst disabled (`cache_burst_bytes = 0`: the TV profile nominally
//!   allows growth to 128 MiB, but only as far as an allowance the embedder
//!   grants after measuring free memory, and this set mid-film has none to
//!   grant) and the daily update check off. Nothing else is tuned: in
//!   particular the effective-cap rule (a torrent whose pieces need more
//!   than the cache raises the cap to 4 pieces, up to upstream's 256 MiB
//!   ceiling) is upstream's, so a rare 16 MiB-piece torrent plays at a raised
//!   cap for as long as it is loaded instead of being refused.
//!
//! # Availability
//!
//! The engine is linked in, so on the television `available()` is true
//! before `start_engine` runs (boot asks before it starts) and false only
//! if a start was attempted and failed. On a host build it is false until
//! `start_engine` is called explicitly, which keeps host unit tests and
//! the simulator free of a live DHT unless a test opts in — the same
//! posture the missing `.so` gave them.

use std::collections::HashMap;
use std::os::raw::{c_char, c_int};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use seedpipe_engine::{AddOptions, Engine, EngineConfig, Encryption, Id20, Link, TorrentHandle};
use seedpipe_types::FileIdx;

/// Upload budget, bytes/second (soft, against sharing, not against playback).
pub const DEFAULT_UPLOAD_BPS: u64 = 2 * 1024 * 1024;

/// The configuration the engine starts with: upstream's TV profile verbatim,
/// burst off, update check off. Everything else — cache size, peer and dial
/// budgets, scheduler, metadata timeout, discovery — is exactly what
/// seedpipe ships for a small host, because that profile is the one its
/// author measured on TV-class hardware.
fn tv_config() -> EngineConfig {
    let mut cfg = EngineConfig::tv();
    cfg.cache_burst_bytes = 0;
    cfg.update_check = false;
    cfg.encryption = Encryption::Prefer;
    cfg
}

/// One file of a torrent, as the shim's pick logic reads it: the path (below
/// the torrent root, `/`-joined) and the byte size. Padding files are not
/// listed here; `stream()` maps the filtered index back to seedpipe's file
/// index, which counts them.
#[derive(Clone, Copy)]
pub struct EngineFile {
    pub path: [c_char; 512],
    pub size: u64,
}

impl Default for EngineFile {
    fn default() -> Self { Self { path: [0; 512], size: 0 } }
}

impl EngineFile {
    fn from_parts(path: &str, size: u64) -> Self {
        let mut f = EngineFile { size, ..EngineFile::default() };
        for (slot, b) in f.path.iter_mut().zip(path.bytes()) {
            *slot = b as c_char;
        }
        f
    }

    pub fn path_string(&self) -> String {
        let mut len = 0usize;
        while len < self.path.len() && self.path[len] != 0 {
            len += 1;
        }
        let bytes: Vec<u8> = self.path[..len].iter().map(|c| *c as u8).collect();
        String::from_utf8_lossy(&bytes).into_owned()
    }
}

/// The statistics block diagnostics and the boot throughput thread read.
/// Field meanings are the old C++ engine's; the seedpipe mapping is in
/// `stats()` (swarm counters are summed across torrents, `window` is the
/// slab pool's charged payload, `scheduled` counts pieces left in the
/// active stream's range).
#[derive(Debug, Clone, Copy, Default)]
pub struct EngineStats {
    pub peers: u32,
    pub seeds: u32,
    pub known: u32,
    pub connecting: u32,
    pub down_bps: u64,
    pub up_bps: u64,
    pub downloaded: u64,
    pub disk_used: u64,
    pub disk_capacity: u64,
    pub window: u64,
    pub resident: u64,
    pub freed: u64,
    pub refetched: u64,
    pub mem_cache_used: u64,
    pub window_unsupported: u32,
    /// Pieces the active stream still has ahead of it (0 with no stream).
    pub scheduled: u32,
    /// HTTP reads in flight for the active stream.
    pub active_demands: u32,
    /// Bytes served to readers since the streams opened.
    pub delivered: u64,
    /// The active torrent's piece length: the unit the pool evicts by.
    pub piece_bytes: u64,
    /// File-relative offset of the newest player read (the live playhead).
    pub primary_demand_start: u64,
    /// A second live read of the same file, when one exists.
    pub secondary_demand_start: u64,
    /// Engine-wide `downloaded` minus the baseline captured when this playback began, filled
    /// by `stats()` in Rust.
    pub session_downloaded: u64,
}

// ---------------------------------------------------------------------------
// The running engine: one tokio runtime, one seedpipe Engine, one loopback
// HTTP server. This module is the fork's IO edge for torrents — the same
// place the dlopen used to be — so the runtime lives here and nowhere else.
// ---------------------------------------------------------------------------

struct Running {
    runtime: Arc<tokio::runtime::Runtime>,
    engine: Engine,
    http_port: u16,
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    server: tokio::task::JoinHandle<()>,
}

enum EngineState {
    NotStarted,
    Running(Box<Running>),
    /// A start was attempted and failed; latched for the process, as the
    /// dlopen failure used to be.
    Failed,
}

static STATE: Mutex<EngineState> = Mutex::new(EngineState::NotStarted);

/// Recent add failures by lowercase info hash, so `files_into`/`error` can
/// answer for a magnet whose metadata fetch already failed instead of
/// polling forever. Cleared when the hash is removed or re-added cleanly.
static ADD_ERRORS: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();

fn add_errors() -> &'static Mutex<HashMap<String, String>> {
    ADD_ERRORS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn record_add_error(ih: &str, msg: &str) {
    add_errors()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(ih.to_ascii_lowercase(), msg.to_string());
}

fn clear_add_error(ih: &str) {
    add_errors()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&ih.to_ascii_lowercase());
}

fn add_error(ih: &str) -> Option<String> {
    add_errors()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&ih.to_ascii_lowercase())
        .cloned()
}

/// Clone-out of the running handles, or `None` when no engine is running.
/// Callers on the shim's resolve thread use this and then talk to seedpipe
/// directly; nothing here blocks on the runtime.
fn running() -> Option<(Arc<tokio::runtime::Runtime>, Engine, u16)> {
    let held = STATE.lock().unwrap_or_else(|e| e.into_inner());
    match &*held {
        EngineState::Running(r) => Some((Arc::clone(&r.runtime), r.engine.clone(), r.http_port)),
        _ => None,
    }
}

fn parse_id20(ih: &str) -> Option<Id20> {
    ih.parse().ok()
}

/// Run `fut` to completion: block the calling (non-runtime) thread, or spawn
/// it detached when called from inside the runtime, where blocking would
/// panic. Removal is the only user: it must finish before the next resolve
/// starts warming its own file, but it must never deadlock a runtime
/// worker that happens to call back in.
fn run_to_completion<F>(runtime: &Arc<tokio::runtime::Runtime>, fut: F)
where
    F: std::future::Future<Output = ()> + Send + 'static,
{
    if tokio::runtime::Handle::try_current().is_ok() {
        runtime.spawn(fut);
    } else {
        runtime.block_on(fut);
    }
}

/// Is the engine running — or, on the television where it is compiled in,
/// about to be? See the module doc: host builds answer false until started,
/// so tests and the simulator see the same "no engine" posture the missing
/// library used to give them.
pub fn available() -> bool {
    let held = STATE.lock().unwrap_or_else(|e| e.into_inner());
    match &*held {
        EngineState::Running(_) => true,
        EngineState::Failed => false,
        EngineState::NotStarted => cfg!(all(target_os = "linux", target_arch = "arm")),
    }
}

/// The engine's version string for the boot log. Empty when not running.
pub fn version() -> String {
    match running() {
        Some((_, engine, _)) => format!(
            "seedpipe (pure Rust, TV profile, cache {} MiB, burst off)",
            engine.config().cache_bytes >> 20
        ),
        None => String::new(),
    }
}

/// Start the engine and its loopback HTTP server. `state_dir`/`cache_dir`
/// are retained for the boot call site's sake and ignored: seedpipe's
/// payload lives in its RAM slab pool and this build keeps no on-disk
/// engine state (see the module doc). Idempotent: a second call while
/// running answers true.
pub fn start_engine(_state_dir: &str, _cache_dir: &str) -> bool {
    {
        let held = STATE.lock().unwrap_or_else(|e| e.into_inner());
        match &*held {
            EngineState::Running(_) => return true,
            EngineState::Failed => return false,
            EngineState::NotStarted => {}
        }
    }
    let runtime = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
        Ok(r) => Arc::new(r),
        Err(e) => {
            let msg = format!("seedpipe runtime: {e}");
            plx_base::eventlog::log(&format!("torrentengine: {msg}"));
            *STATE.lock().unwrap_or_else(|e2| e2.into_inner()) = EngineState::Failed;
            return false;
        }
    };
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
    let started = runtime.block_on(async {
        let engine = Engine::start(tv_config()).await;
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.ok()?;
        let http_port = listener.local_addr().ok()?.port();
        let router = seedpipe_httpd::router(engine.clone());
        let server = tokio::spawn(async move {
            let _ = seedpipe_httpd::serve_router(router, listener, async move {
                let _ = stop_rx.await;
            })
            .await;
        });
        Some((engine, http_port, server))
    });
    let Some((engine, http_port, server)) = started else {
        let msg = "seedpipe loopback HTTP bind failed".to_string();
        plx_base::eventlog::log(&format!("torrentengine: {msg}"));
        *STATE.lock().unwrap_or_else(|e2| e2.into_inner()) = EngineState::Failed;
        return false;
    };
    plx_base::eventlog::log(&format!(
        "torrentengine: seedpipe started, loopback HTTP 127.0.0.1:{http_port}"
    ));
    *STATE.lock().unwrap_or_else(|e| e.into_inner()) = EngineState::Running(Box::new(Running {
        runtime,
        engine,
        http_port,
        stop: Some(stop_tx),
        server,
    }));
    true
}

/// Stop the HTTP server and shut the engine down. Idempotent. Called only
/// from boot teardown; per-playback stops go through `stop_background`.
pub fn stop_engine() {
    let taken = {
        let mut held = STATE.lock().unwrap_or_else(|e| e.into_inner());
        std::mem::replace(&mut *held, EngineState::NotStarted)
    };
    if let EngineState::Running(mut r) = taken {
        if let Some(stop) = r.stop.take() {
            let _ = stop.send(());
        }
        let engine = r.engine.clone();
        r.runtime.block_on(async move {
            let _ = tokio::time::timeout(Duration::from_secs(10), engine.shutdown()).await;
        });
        r.server.abort();
        // The runtime Arc drops with `r`; the engine's own shutdown above
        // cancelled its tasks, so nothing is left holding the process up.
    }
}

/// Add a torrent once and return at once: seedpipe resolves magnet metadata
/// in its own task (a duplicate call joins the same in-flight add), so
/// `files_into` polling afterwards observes the same not-ready/ready/failed
/// progression the C++ wrapper reported. False when no engine is running,
/// the hash does not parse, or the magnet does not.
pub fn open(magnet: &str, ih: &str) -> bool {
    let Some((runtime, engine, _)) = running() else { return false };
    let Some(id) = parse_id20(ih) else { return false };
    let Ok(link) = Link::parse(magnet) else { return false };
    if engine.get(&id).is_none() && !engine.is_resolving(&id) {
        let key = ih.to_ascii_lowercase();
        runtime.spawn(async move {
            match engine.add_link(&link, AddOptions::default()).await {
                Ok(_) => clear_add_error(&key),
                Err(e) => record_add_error(&key, &e.to_string()),
            }
        });
    }
    track_open(ih);
    true
}

/// Open `ih` so its swarm connects — peers dial and metadata resolves —
/// WITHOUT warming any payload: no prebuffer session is opened and no
/// reader exists, so the scheduler has nothing to pull for. The play that
/// follows finds the handle already open (or its add already in flight),
/// so it behaves like a seek on a live torrent instead of paying the
/// connection ramp. With the in-memory store a warmed swarm is only warm
/// for this process's lifetime, which is all a resume-after-browse needs.
/// Best effort: false when the engine is not running.
pub fn warm(ih: &str) -> bool {
    open(&format!("magnet:?xt=urn:btih:{ih}"), ih)
}

/// The torrent's files once metadata is ready, in the caller's scratch
/// buffer (cleared here, refilled with the non-padding files in seedpipe's
/// index order). Returns `None` if no engine is running, `Some(Err(msg))`
/// for a failed torrent, and `Some(Ok(0))` while metadata is in flight.
pub fn files_into(ih: &str, buf: &mut Vec<EngineFile>) -> Option<Result<usize, String>> {
    buf.clear();
    let (_, engine, _) = running()?;
    let id = parse_id20(ih)?;
    let Some(handle) = engine.get(&id) else {
        if engine.is_resolving(&id) {
            return Some(Ok(0));
        }
        return Some(match add_error(ih) {
            Some(e) => Err(e),
            None => Ok(0),
        });
    };
    if let Some(f) = handle.failure() {
        return Some(Err(f));
    }
    buf.extend(
        handle
            .meta()
            .files
            .iter()
            .filter(|f| !f.padding)
            .take(4096)
            .map(|f| EngineFile::from_parts(&f.path.join("/"), f.len)),
    );
    Some(Ok(buf.len()))
}

/// Seedpipe's file index for the `filtered`-th non-padding file — the index
/// the loopback URL must name.
fn real_file_index(handle: &TorrentHandle, filtered: u32) -> Option<u32> {
    handle
        .meta()
        .files
        .iter()
        .enumerate()
        .filter(|(_, f)| !f.padding)
        .nth(filtered as usize)
        .map(|(i, _)| i as u32)
}

/// Ask for the stream URL of file `idx` (an index into the `files_into`
/// list). Returns 1 when `url` is filled, 0 while metadata is in flight,
/// -1 on failure. The URL is ready the moment metadata is: seedpipe serves
/// range reads from the pool and blocks each read on its pieces, so there
/// is no prepared-stream state to wait for.
pub fn stream(ih: &str, idx: u32, url: &mut Vec<u8>) -> Option<c_int> {
    let (_, engine, port) = running()?;
    let id = parse_id20(ih)?;
    let Some(handle) = engine.get(&id) else {
        return Some(if engine.is_resolving(&id) { 0 } else { -1 });
    };
    if handle.failure().is_some() {
        return Some(-1);
    }
    let Some(real) = real_file_index(&handle, idx) else { return Some(-1) };
    let text = format!(
        "http://127.0.0.1:{port}/stream/{}/{}",
        handle.info_hash().as_string(),
        real
    );
    url.resize(4096, 0);
    url[..text.len()].copy_from_slice(text.as_bytes());
    Some(1)
}

/// Trim a `stream()` copy-out buffer at the first NUL.
pub fn url_trim(buf: &[u8]) -> String {
    let end = buf.iter().position(|b| *b == 0).unwrap_or(buf.len());
    String::from_utf8_lossy(&buf[..end]).into_owned()
}

/// The live handle for `ih`, if the engine is running and has it.
fn handle_for(ih: &str) -> Option<TorrentHandle> {
    let (_, engine, _) = running()?;
    engine.get(&parse_id20(ih)?)
}

/// Warm `idx`'s start with a seedpipe prebuffer session: the scheduler
/// plans and fetches its readahead as it would a player's, so the bytes
/// the probe and the player's first reads need are already landing when
/// the URL is handed over. Best effort — a refused session only means the
/// first reads pay for their own pieces, as they would without warming.
/// Returns whether a session is now warming the file.
fn start_prebuffer(ih: &str, idx: u32) -> bool {
    let Some(handle) = handle_for(ih) else { return false };
    let Some(real) = real_file_index(&handle, idx) else { return false };
    match handle.prebuffer(FileIdx(real), 0, seedpipe_engine::DEFAULT_PREBUFFER_SECS) {
        Ok(_) => true,
        Err(e) => {
            plx_base::eventlog::log(&format!("torrentengine: prebuffer refused for {ih}: {e}"));
            false
        }
    }
}

/// Pick which file of `files` to stream. Pure, so the season-pack rule is
/// testable without the engine:
///
/// 1. an explicit `preferred_idx` (the stream's own `fileIdx`) wins when it is
///    a valid index into `files`;
/// 2. else, when the caller knows the wanted episode, the file whose path
///    names that season+episode — then, for packs whose files name no season,
///    the file whose path names that episode alone (the spellings are shared
///    with the Node-side guesser in `crate::torrent`); among matches the
///    largest wins, the same tiebreak the fallback below uses;
/// 3. else the largest file (the usual season-pack heuristic for a pack whose
///    files name no episode at all).
///
/// `None` only for an empty `files`. Negative season/episode values name no
/// file and fall through to the largest-file rule, as does an out-of-range
/// `preferred_idx`.
pub fn pick_file(
    files: &[EngineFile],
    preferred_idx: Option<u32>,
    season: Option<i64>,
    episode: Option<i64>,
) -> Option<usize> {
    if files.is_empty() {
        return None;
    }
    if let Some(i) = preferred_idx {
        if (i as usize) < files.len() {
            return Some(i as usize);
        }
    }
    let paths: Vec<String> = files.iter().map(EngineFile::path_string).collect();
    let largest_matching = |pred: &dyn Fn(&str) -> bool| {
        files
            .iter()
            .enumerate()
            .filter(|(i, _)| pred(&paths[*i]))
            .max_by_key(|(_, f)| f.size)
            .map(|(i, _)| i)
    };
    if let (Some(s), Some(e)) = (season, episode) {
        if s >= 0 && e >= 0 {
            if let Some(i) = largest_matching(&|p: &str| crate::torrent::file_matches_season_episode(p, s, e)) {
                return Some(i);
            }
        }
    }
    if let Some(e) = episode {
        if e >= 0 {
            if let Some(i) = largest_matching(&|p: &str| crate::torrent::file_matches_episode(p, e)) {
                return Some(i);
            }
        }
    }
    files
        .iter()
        .enumerate()
        .max_by_key(|(_, f)| f.size)
        .map(|(i, _)| i)
}

/// Poll for a ready stream URL: `open` once, then `files` until metadata, then
/// pick the file, start its prebuffer, then take the URL. Bounded (default
/// 30 s); empty-polling sleeps 100 ms. Returns the engine-served loopback
/// URL, or an error string.
///
/// File pick (see [`pick_file`]): `stream.file_idx` wins; else a
/// season/episode filename match when the caller supplies one
/// ([`resolve_stream_with_season`]); else the largest file.
pub fn resolve_stream(magnet: &str, ih: &str, preferred_idx: Option<u32>, timeout_ms: u64) -> Result<String, String> {
    resolve_stream_with_hint(magnet, ih, preferred_idx, timeout_ms, false)
}

/// `resolve_stream`, with an explicit `skip_prebuffer` hint. Retained for the
/// caller's durable probe-cache verdict, but the hint itself does not skip the
/// prebuffer wait (buffer 1 MiB, then serve); only a same-hash retry skips it
/// (see [`resolve_open`]). This does not skip metadata, stream readiness,
/// probing, or refusal.
pub fn resolve_stream_with_hint(
    magnet: &str,
    ih: &str,
    preferred_idx: Option<u32>,
    timeout_ms: u64,
    skip_prebuffer: bool,
) -> Result<String, String> {
    resolve_stream_with_season(magnet, ih, preferred_idx, None, None, timeout_ms, skip_prebuffer)
}

/// `resolve_stream_with_hint`, threading the wanted episode into the file
/// pick: `season`/`episode` name the episode in a season pack (the caller's
/// `i64` pair; negative values name nothing), so [`pick_file`] can choose
/// that episode's file instead of the largest. `(None, None)` — what the
/// older entries pass — is exactly the previous largest-file behaviour.
pub fn resolve_stream_with_season(
    magnet: &str,
    ih: &str,
    preferred_idx: Option<u32>,
    season: Option<i64>,
    episode: Option<i64>,
    timeout_ms: u64,
    skip_prebuffer: bool,
) -> Result<String, String> {
    reset_session_download();
    resume_foreground();
    // Preparing begins here: release every other open torrent NOW, not at
    // `remember` after this title's metadata lands. The previous title's
    // swarm (and swarms warmed while browsing) otherwise keeps
    // pulling through the whole metadata wait, against the new title.
    sweep_others(ih);
    if !open(magnet, ih) {
        return Err(error(ih));
    }
    resolve_open(ih, preferred_idx, season, episode, timeout_ms, skip_prebuffer)
}

/// The file stream the shim last resolved. Seedpipe keeps every added
/// torrent alive until `remove`; without this a source change left the old
/// torrent competing with the new one for the same bandwidth and RAM.
/// The file index is part of the identity because a season pack is one
/// torrent whose episodes are different `fileIdx` values. Same hash + new
/// index is a FILE switch, not a retry.
#[derive(Clone, Debug, PartialEq, Eq)]
struct ActiveStream {
    hash: String,
    file_idx: u32,
}

static ACTIVE: std::sync::Mutex<Option<ActiveStream>> = std::sync::Mutex::new(None);

/// Baseline for the engine-wide `downloaded` counter, so the Diagnostics "got" figure means
/// bytes pulled for THIS playback rather than for the whole engine process. `u64::MAX` is
/// "not captured yet": the first `stats()` after a reset captures the counter as the new
/// baseline. Reset at every playback boundary — a new source, a resume, or leaving the player.
static SESSION_DOWNLOAD_BASE: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(u64::MAX);

fn reset_session_download() {
    SESSION_DOWNLOAD_BASE.store(u64::MAX, std::sync::atomic::Ordering::Release);
}

/// The info hash of the torrent the engine is serving now, or `None` when nothing has been
/// resolved yet. A URL we returned names one torrent's file, and `remember`
/// deletes the previous torrent when the source changes, which invalidates
/// that URL (seedpipe answers 404 for the rest of the session). Callers
/// that cache an engine URL must compare it against this before reusing it.
pub fn active_hash() -> Option<String> {
    ACTIVE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .map(|a| a.hash.clone())
}

/// Every info hash this wrapper has opened in the engine (lowercase, unique),
/// whether by a play resolve or a detail-read warm.
/// `ACTIVE` names only the last RESOLVED stream, so without this list the
/// warmed swarms from browsing detail pages are invisible to the
/// switch: `remember` removes only the previously active hash, and every
/// other open torrent keeps dialling — and its pool pieces stay charged —
/// through the next title's Preparing, competing for the same bandwidth
/// and RAM. Tracking here is advisory (the engine registry is the truth);
/// it exists so the play head can release every other open torrent by hash
/// through the existing `remove` call. One 40-byte entry per opened title,
/// cleared at every play sweep and player-leave stop; never persisted.
static OPEN_TORRENTS: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

fn track_open(ih: &str) {
    let key = ih.to_ascii_lowercase();
    let mut held = OPEN_TORRENTS.lock().unwrap_or_else(|e| e.into_inner());
    if !held.iter().any(|h| h == &key) {
        held.push(key);
    }
}

fn untrack_open(ih: &str) {
    let key = ih.to_ascii_lowercase();
    let mut held = OPEN_TORRENTS.lock().unwrap_or_else(|e| e.into_inner());
    held.retain(|h| h != &key);
}

/// Release every tracked torrent except `keep` (case-insensitive), leaving
/// only `keep` tracked when it was open. Called at the head of the play
/// resolve — when this title's Preparing begins — so the previous title and
/// every swarm warmed while browsing stop pulling before the new metadata
/// wait, not after it. `remember` still removes the previously ACTIVE hash
/// later; the sweep covers the hashes `remember` cannot see (warmed-open
/// torrents that never became the active stream).
fn sweep_others(keep: &str) {
    let drained: Vec<String> = {
        let mut held = OPEN_TORRENTS.lock().unwrap_or_else(|e| e.into_inner());
        let mut all = std::mem::take(&mut *held);
        let mut others = Vec::new();
        for h in all.drain(..) {
            if h.eq_ignore_ascii_case(keep) {
                held.push(h);
            } else {
                others.push(h);
            }
        }
        others
    };
    // If the sweep removed the torrent `ACTIVE` still names, clear it now:
    // `remember` would only replace it after this title's metadata lands,
    // and a play that fails before then must not leave the shim trusting a
    // cached engine URL for a torrent that no longer exists (the dead
    // `/stream/<id>` 404 retry loop `cached_open_url` guards against).
    {
        let mut active = ACTIVE.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(a) = active.as_ref() {
            if drained.iter().any(|h| h.eq_ignore_ascii_case(&a.hash)) {
                *active = None;
            }
        }
    }
    for other in drained {
        remove(&other);
        plx_base::eventlog::log(&format!(
            "torrentengine: released background torrent {} at play start",
            &other[..other.len().min(12)]
        ));
    }
}

// This snapshot is the tests' view of the tracked set.
#[cfg(test)]
fn tracked_hashes() -> Vec<String> {
    OPEN_TORRENTS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

/// Pure decision for a new resolve against the last active stream.
/// split the old "same hash is a no-op" rule. A retry of the SAME file must not
/// tear its own stream down; a season pack's next episode is the same hash with a DIFFERENT file
/// index.
#[derive(Debug, PartialEq, Eq)]
enum Switch {
    Retry,
    Fresh,
    Torrent(String),
    File(u32),
}

fn switch_from(active: Option<&ActiveStream>, ih: &str, idx: u32) -> Switch {
    match active {
        None => Switch::Fresh,
        Some(a) if a.hash == ih && a.file_idx == idx => Switch::Retry,
        Some(a) if a.hash == ih => Switch::File(a.file_idx),
        Some(a) => Switch::Torrent(a.hash.clone()),
    }
}

/// Remember the resolved file and release whatever it replaced. Returns `true` when this is a
/// retry of the SAME hash and file (caller skips the prebuffer gate; the stream is already open).
///
/// A season-pack file switch needs no explicit cleanup here: the URL names
/// the file index, so the next episode's reads open their own reader, the
/// previous file's prebuffer session leases out on its own, and the shared
/// pool evicts pieces nobody is reading. (With the C++ engine the
/// equivalent instinct — stopping the old stream or removing the torrent —
/// broke the handoff twice on the stable set; with seedpipe there is no
/// per-file stream object to stop in the first place.) A different hash
/// removes the previous torrent outright, freeing its pool charge before
/// the new title's prebuffer session starts.
fn remember(ih: &str, idx: u32) -> bool {
    let mut active = ACTIVE.lock().unwrap_or_else(|e| e.into_inner());
    let decision = switch_from(active.as_ref(), ih, idx);
    match decision {
        Switch::Retry => return true,
        Switch::Fresh => {}
        Switch::Torrent(previous) => {
            reset_session_download();
            remove(&previous);
            plx_base::eventlog::log(&format!(
                "torrentengine: released previous torrent {}",
                &previous[..previous.len().min(12)]
            ));
        }
        Switch::File(_) => {}
    }
    *active = Some(ActiveStream { hash: ih.to_string(), file_idx: idx });
    false
}

/// Whether `ih` was restored from kept state. Seedpipe runs on its
/// in-memory store in this build, so nothing is ever restored across a
/// restart and the answer is always `Some(false)` while running — the
/// prebuffer gate's restored-swarm skip simply never fires, and the gate
/// itself is a 1 MiB wait, not a correctness condition. `None` when no
/// engine is running.
pub fn is_restored(ih: &str) -> Option<bool> {
    let _ = ih;
    running()?;
    Some(false)
}

/// Whether `ih` resolved from kept state (see [`is_restored`]).
fn was_restored(ih: &str) -> bool {
    is_restored(ih).unwrap_or(false)
}

/// [`resolve_stream`] once the magnet is already open: wait for metadata (30 s bound by the
/// caller), pick the file, warm it, then take its URL.
///
/// The URL is returned after a short prebuffer wait (see
/// [`wait_for_prebuffer`]) except for a same-hash retry: a URL with zero
/// bytes behind it made the probe fail before data could arrive, and
/// seedpipe only schedules against a reader or a prebuffer session, so
/// the session opened here is what pulls the header pieces in. For the
/// retry case that exposure is accepted and the wait moves downstream
/// instead of disappearing: the engine's reads block per piece until
/// pieces verify and a probe failure is not cached under its content
/// key, so it retries rather than being pinned. The wait is only enough
/// for the header — the player's own buffering can start while the rest
/// of the lookahead is still in flight.
fn resolve_open(
    ih: &str,
    preferred_idx: Option<u32>,
    season: Option<i64>,
    episode: Option<i64>,
    timeout_ms: u64,
    _skip_prebuffer_hint: bool,
) -> Result<String, String> {
    let started = std::time::Instant::now();
    let deadline = started + std::time::Duration::from_millis(timeout_ms);
    // Wait for metadata first: the resolved file index is what distinguishes a retry of the
    // current stream from the next episode of a season pack (same hash, different fileIdx).
    let mut scratch: Vec<EngineFile> = Vec::new();
    let files = loop {
        match files_into(ih, &mut scratch) {
            Some(Ok(_)) if !scratch.is_empty() => break std::mem::take(&mut scratch),
            Some(Ok(_)) => {}
            Some(Err(e)) => return Err(e),
            None => return Err(error(ih)),
        }
        if std::time::Instant::now() >= deadline {
            return Err(format!("torrentengine: metadata timeout for {ih}"));
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    };
    let metadata_wait = started.elapsed();
    // `files` is non-empty here (the metadata loop above only breaks on a
    // non-empty list), so the `unwrap_or(0)` is unreachable belt-and-braces
    // keeping the previous first-file fallback spelling.
    let idx = pick_file(&files, preferred_idx, season, episode).map(|i| i as u32).unwrap_or(0);
    // Evict/release BEFORE warming, so the old torrent stops competing for
    // peers and pool while the new file's prebuffer session pulls. (The gate
    // itself reads the session's own ready bytes, never an engine-wide
    // counter, so stale bytes from a still-live previous torrent cannot
    // satisfy it — the failure mode the old delta baseline existed to
    // avoid.) A true retry of the SAME hash and file must not tear its own
    // stream down or wait for the gate again.
    let retry_same = remember(ih, idx);
    if !retry_same {
        start_prebuffer(ih, idx);
    }
    let mut buf = vec![0u8; 4096];
    loop {
        match stream(ih, idx, &mut buf) {
            Some(1) => {
                let url = url_trim(&buf);
                let url_wait = started.elapsed();
                let restored = was_restored(ih);
                // The prebuffer session warms 1 MiB before the URL is
                // served, except a same-hash retry (its stream is already
                // open). The player's reads block on the engine until
                // pieces verify either way, and the player's prime gate
                // still holds Play.
                let prebuffer = if retry_same {
                    PrebufferOutcome::SkippedSameTorrent
                } else if restored {
                    PrebufferOutcome::SkippedRestored
                } else {
                    wait_for_prebuffer(ih, idx, deadline)
                };
                if restored {
                    plx_base::eventlog::log(&format!(
                        "torrentengine: {} resumed from kept swarm state (metadata + peers restored)",
                        &ih[..ih.len().min(12)]
                    ));
                }
                // One line per opened stream: without the split, a slow start on the TV cannot be
                // attributed to peer discovery, our prebuffer gate, or the caller's deadline.
                plx_base::eventlog::log(&format!(
                    "torrentengine: {} metadata {}ms ({} files, index {}) -> url {}ms -> prebuffer {} -> resolve {}ms",
                    &ih[..ih.len().min(12)],
                    metadata_wait.as_millis(),
                    files.len(),
                    idx,
                    url_wait.as_millis(),
                    prebuffer.describe(),
                    started.elapsed().as_millis(),
                ));
                return Ok(url);
            }
            Some(0) => {}
            Some(_) => return Err(error(ih)),
            None => return Err(error(ih)),
        }
        if std::time::Instant::now() >= deadline {
            return Err(format!("torrentengine: stream timeout for {ih}"));
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

/// The last error for a torrent (its failed add, or its actor failure), or
/// the empty string when it has none — the shim logs this verbatim.
pub fn error(ih: &str) -> String {
    if let Some(e) = add_error(ih) {
        return e;
    }
    if let Some((_, engine, _)) = running() {
        if let Some(id) = parse_id20(ih) {
            if let Some(handle) = engine.get(&id) {
                if let Some(f) = handle.failure() {
                    return f;
                }
            }
        }
    }
    String::new()
}

/// How much the engine must have downloaded before a stream URL is handed to
/// the player: enough for the container header plus the first units the probe
/// reads, and no more. The URL must get to the player promptly — the player then
/// holds Play until the sink is holding the profile's depth of media (3 s for a
/// fresh Play, 0.7 s for a resume), which is the one startup gate. Making this wait
/// larger only adds latency before that gate can even begin, and made both the wait
/// and the stutter worse on the set.
///
/// 1 MiB covers the header and a keyframe; the prebuffer session opened in
/// [`resolve_open`] keeps fetching ahead of the playhead while the player
/// reads. A same-hash retry skips the wait entirely (its stream is already
/// open). A probe-cache hit alone does not skip it — the cache covers the
/// decision, not playback staging. (The restored-swarm skip of the C++
/// engine is gone with its resume files: seedpipe keeps no state across
/// restarts in this build, so there is nothing to restore.)
///
/// The count is the session's own `ready_bytes` — contiguous verified bytes
/// from the file start, read back through seedpipe's `prebuffer_status` — so
/// it is per-torrent and per-file by construction. That replaces the old
/// engine-wide downloaded-counter delta (and its post-eviction baseline),
/// whose failure mode was a stale absolute value satisfying the gate with
/// zero fresh bytes for the new torrent (the `fb0cdf43dcf8` first-try
/// failure).
const PREBUFFER_BYTES: u64 = 1024 * 1024;
/// How long the prebuffer wait may hold the URL before serving anyway. A slow
/// swarm must still play — the wait is advisory, never a gate on playback: if
/// no bytes have arrived inside this window the URL is returned anyway (the
/// player's own buffering and the `playback retry` path take over, exactly as
/// before this change). 10 s, inside the caller's 30 s resolve deadline.
const PREBUFFER_MAX_WAIT: std::time::Duration = std::time::Duration::from_secs(10);

/// What [`wait_for_prebuffer`] observed, so the one startup line can say where
/// a slow resolve spent its time.
enum PrebufferOutcome {
    Reached { bytes: u64, elapsed: std::time::Duration },
    Capped { bytes: u64, elapsed: std::time::Duration },
    SkippedSameTorrent,
    SkippedRestored,
    Unavailable,
}

impl PrebufferOutcome {
    fn describe(&self) -> String {
        match self {
            Self::Reached { bytes, elapsed } => {
                format!("{}KiB in {}ms", bytes / 1024, elapsed.as_millis())
            }
            Self::Capped { bytes, elapsed } => {
                format!("cap after {}ms, only {}KiB", elapsed.as_millis(), bytes / 1024)
            }
            Self::SkippedSameTorrent => "skipped (same torrent)".to_string(),
            Self::SkippedRestored => "skipped (restored swarm)".to_string(),
            Self::Unavailable => "no prebuffer status".to_string(),
        }
    }
}

/// Whether a prebuffer session's progress satisfies the gate: its whole
/// target ready, or [`PREBUFFER_BYTES`] contiguous verified bytes from the
/// file start. Pure, so the threshold is pinned without an engine.
fn prebuffer_met(ready_bytes: u64, ready: bool) -> bool {
    ready || ready_bytes >= PREBUFFER_BYTES
}

/// Wait until the prebuffer session for `idx` reports [`PREBUFFER_BYTES`]
/// ready (see [`prebuffer_met`]), or the bounded wait runs out. Runs on the
/// shim's resolve thread, never the UI thread (assert_may_block at the call
/// site), and polls the session's own `prebuffer_status` every 100 ms — the
/// same cadence as the metadata/stream loops above; each poll also refreshes
/// the session's lease, as seedpipe intends for its owner. Returns
/// immediately when no session status is available.
fn wait_for_prebuffer(ih: &str, idx: u32, deadline: std::time::Instant) -> PrebufferOutcome {
    let started = std::time::Instant::now();
    let cap = deadline.min(started + PREBUFFER_MAX_WAIT);
    let Some(handle) = handle_for(ih) else {
        return PrebufferOutcome::Unavailable;
    };
    let Some(real) = real_file_index(&handle, idx) else {
        return PrebufferOutcome::Unavailable;
    };
    loop {
        let Some(st) = handle.prebuffer_status(FileIdx(real)) else {
            return PrebufferOutcome::Unavailable;
        };
        if prebuffer_met(st.ready_bytes, st.ready) {
            return PrebufferOutcome::Reached {
                bytes: st.ready_bytes,
                elapsed: started.elapsed(),
            };
        }
        if std::time::Instant::now() >= cap {
            return PrebufferOutcome::Capped {
                bytes: st.ready_bytes,
                elapsed: started.elapsed(),
            };
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

/// Last rate sample for `stats()`: cumulative counters, their instant, and
/// the rates they produced, so a poll inside the sampling window reuses the
/// last rates instead of dividing by noise.
static RATE_SAMPLE: std::sync::Mutex<Option<(std::time::Instant, u64, u64, u64, u64)>> =
    std::sync::Mutex::new(None);

fn sampled_rates(downloaded: u64, uploaded: u64) -> (u64, u64) {
    let mut held = RATE_SAMPLE.lock().unwrap_or_else(|e| e.into_inner());
    let now = std::time::Instant::now();
    if let Some((at, d0, u0, dbps, ubps)) = *held {
        let ms = now.duration_since(at).as_millis() as u64;
        if ms >= 200 {
            let next = (
                downloaded.saturating_sub(d0) * 1000 / ms,
                uploaded.saturating_sub(u0) * 1000 / ms,
            );
            *held = Some((now, downloaded, uploaded, next.0, next.1));
            return next;
        }
        return (dbps, ubps);
    }
    *held = Some((now, downloaded, uploaded, 0, 0));
    (0, 0)
}

/// Copy the current transfer numbers out, or `None` when no engine is
/// running. Swarm counters sum across every loaded torrent (during a play
/// that is this title plus whatever a warm left open); `window` and
/// `mem_cache_used` are the slab pool's charged payload — with seedpipe
/// there is one payload copy, so the two old fields read the same figure,
/// and `disk_capacity` is the pool's effective cap (upstream's TV-profile
/// 32 MiB, or the 4-piece raise while a large-piece torrent is loaded).
pub fn stats() -> Option<EngineStats> {
    let (_, engine, _) = running()?;
    let pool = engine.pool().stats();
    // Pool stats count 64 KiB slabs; the stats block is bytes.
    let slab = seedpipe_types::SLAB_LEN as u64;
    let charged = pool.used.saturating_mul(slab);
    let active = ACTIVE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    let mut out = EngineStats {
        disk_used: charged,
        disk_capacity: engine.pool().cap_bytes(),
        window: charged,
        mem_cache_used: charged,
        freed: pool.steals,
        ..EngineStats::default()
    };
    let mut uploaded: u64 = 0;
    let mut connecting: u64 = 0;
    for handle in engine.list() {
        let st = handle.status();
        let meta = handle.meta();
        let piece_len = meta.geometry.piece_len() as u64;
        out.peers = out.peers.saturating_add(st.peers as u32);
        out.seeds = out.seeds.saturating_add(st.connected_seeders as u32);
        out.known = out.known.saturating_add(st.known_peers as u32);
        out.downloaded = out.downloaded.saturating_add(st.bytes_received);
        uploaded = uploaded.saturating_add(st.bytes_sent);
        out.refetched = out.refetched.saturating_add(st.pieces_failed);
        out.resident = out
            .resident
            .saturating_add(st.pieces_resident as u64 * piece_len);
        let is_active = active.as_ref().is_some_and(|a| {
            a.hash.eq_ignore_ascii_case(&handle.info_hash().as_string())
        });
        if is_active {
            out.piece_bytes = piece_len;
        } else if out.piece_bytes == 0 {
            out.piece_bytes = piece_len;
        }
        // `connecting` is a peer count for the diagnostics panel, so it counts
        // peer slots that are not open yet — never a byte rate (that field
        // holds `download_bps`, below). Seedpipe's per-torrent counters expose
        // slots-in-use and open peers; the difference is the connecting tail.
        {
            let counters = handle.counters();
            let slots = counters.peers.load(std::sync::atomic::Ordering::Relaxed);
            let open = counters.peers_open.load(std::sync::atomic::Ordering::Relaxed);
            connecting = connecting.saturating_add(slots.saturating_sub(open) as u64);
        }
        for (n, stream) in st.streams.iter().filter(|s| !s.prebuffer).enumerate() {
            out.delivered = out.delivered.saturating_add(stream.served);
            if is_active {
                out.active_demands = out.active_demands.saturating_add(1);
                if piece_len > 0 {
                    let left = stream.end.saturating_sub(stream.pos);
                    out.scheduled =
                        out.scheduled.saturating_add((left / piece_len).min(u32::MAX as u64) as u32);
                }
                match n {
                    0 => out.primary_demand_start = stream.pos,
                    1 => out.secondary_demand_start = stream.pos,
                    _ => {}
                }
            }
        }
    }
    out.connecting = connecting.min(u32::MAX as u64) as u32;
    let (down_bps, up_bps) = sampled_rates(out.downloaded, uploaded);
    out.down_bps = down_bps;
    out.up_bps = up_bps;
    use std::sync::atomic::Ordering;
    let base = SESSION_DOWNLOAD_BASE.load(Ordering::Acquire);
    if base == u64::MAX {
        let _ = SESSION_DOWNLOAD_BASE.compare_exchange(
            u64::MAX, out.downloaded, Ordering::AcqRel, Ordering::Relaxed);
    }
    let base = SESSION_DOWNLOAD_BASE.load(Ordering::Acquire);
    out.session_downloaded = out.downloaded.saturating_sub(base);
    Some(out)
}

/// Remove one torrent and free its pool charge. Blocks the calling thread
/// (bounded) so the removed torrent stops pulling before the next play's
/// prebuffer session starts; from a runtime worker it detaches instead.
pub fn remove(ih: &str) {
    untrack_open(ih);
    clear_add_error(ih);
    let Some((runtime, engine, _)) = running() else { return };
    let Some(id) = parse_id20(ih) else { return };
    run_to_completion(&runtime, async move {
        let _ = tokio::time::timeout(Duration::from_secs(5), engine.remove(&id)).await;
    });
}

/// Remove every torrent and its payload charge.
pub fn remove_all() {
    OPEN_TORRENTS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clear();
    add_errors().lock().unwrap_or_else(|e| e.into_inner()).clear();
    let Some((_, engine, _)) = running() else { return };
    for handle in engine.list() {
        remove(&handle.info_hash().as_string());
    }
}

/// Set the download/upload ceilings (bytes/second); 0 == unlimited.
pub fn limits(down_bps: u64, up_bps: u64) {
    if let Some((_, engine, _)) = running() {
        engine.set_rate_limits(down_bps, up_bps);
    }
}

/// Stop the engine's background pulling when the player leaves: remove
/// every torrent (the pool charge goes with it) and forget the active hash.
///
/// A cap was the old answer, but a torrent left downloading at 64 KiB/s still
/// stuttered Home and the sources screen. Removal is cheap; the cost is
/// that the next play pays metadata again (the in-memory store keeps
/// nothing across a removal), which the detail-read warm exists to hide
/// when the viewer resumes from its page. Clearing [`active_hash`] is
/// what makes that safe: the shim's `cached_open_url` drops a cached
/// engine URL when its torrent is no longer active, so a replay resolves
/// again rather than opening a dead `/stream/<id>` (the 404 retry loop).
pub fn stop_background() {
    if running().is_some() {
        reset_session_download();
        remove_all();
        *ACTIVE.lock().unwrap_or_else(|e| e.into_inner()) = None;
        plx_base::eventlog::log("torrentengine: engine stopped (player left)");
    }
}

/// Restore foreground (unlimited down, default up) at the head of
/// [`resolve_stream`] and from the app loop when the player page appears.
/// Leaving the player now removes the torrents (see [`stop_background`]), so
/// this is a defensive reset: a torrent opened from Home must never inherit a
/// limit set by anything else.
pub fn resume_foreground() {
    if running().is_some() {
        limits(0, DEFAULT_UPLOAD_BPS);
        plx_base::eventlog::log("torrentengine: foreground unlimited (playback)");
    }
}

/// Apply one libtorrent setting by name. Seedpipe has no such surface —
/// its budgets are `EngineConfig` fields, fixed at start, and rate limits
/// go through [`limits`] — so this always answers false. Retained because
/// the boot path's old call shape named it; nothing calls it any more.
pub fn setting(_name: &str, _value: c_int) -> bool {
    false
}

#[cfg(test)]
mod budget_tests {
    use super::{pick_file, remember, switch_from, ActiveStream, EngineFile, PrebufferOutcome, Switch, ACTIVE};

    /// The resolve log must name WHY the gate was skipped: one shared "same
    /// torrent" wording for both cases misdiagnosed restored resumes before.
    #[test]
    fn the_prebuffer_skip_names_its_reason() {
        assert_eq!(PrebufferOutcome::SkippedSameTorrent.describe(), "skipped (same torrent)");
        assert_eq!(PrebufferOutcome::SkippedRestored.describe(), "skipped (restored swarm)");
    }

    fn engine_file(path: &str, size: u64) -> EngineFile {
        let mut f = EngineFile { size, ..EngineFile::default() };
        for (slot, b) in f.path.iter_mut().zip(path.bytes()) {
            *slot = b as std::os::raw::c_char;
        }
        f
    }

    /// a season pack's next episode is the same hash with a new file index. That
    /// is a FILE switch, not a retry — retrying the same file is the only case that may keep its
    /// stream and skip the window flush.
    #[test]
    fn a_season_pack_file_switch_is_not_a_retry() {
        let active = Some(ActiveStream { hash: "abc".into(), file_idx: 33 });
        assert_eq!(switch_from(active.as_ref(), "abc", 33), Switch::Retry);
        assert_eq!(switch_from(active.as_ref(), "abc", 34), Switch::File(33));
        assert_eq!(
            switch_from(active.as_ref(), "def", 34),
            Switch::Torrent("abc".into())
        );
        assert_eq!(switch_from(None, "abc", 33), Switch::Fresh);
    }

    /// `remember` decides the switch: fresh and torrent-switch resolves
    /// become active (not a retry), a same-hash+file resolve is a retry that
    /// removes nothing, and a same-hash file switch becomes active without
    /// being a retry. (The guarded variant that served the removed dwell
    /// touch-probe is gone with it: no speculative resolve remains.)
    #[test]
    fn a_remember_switches_active_and_reports_only_a_same_file_retry() {
        let set_active = |v: Option<ActiveStream>| {
            *ACTIVE.lock().unwrap_or_else(|e| e.into_inner()) = v;
        };
        let get_active = || ACTIVE.lock().unwrap_or_else(|e| e.into_inner()).clone();

        set_active(None);
        assert!(!remember("abc", 7), "fresh resolve is not a retry");
        assert_eq!(get_active(), Some(ActiveStream { hash: "abc".into(), file_idx: 7 }));

        assert!(remember("abc", 7), "same hash + file is a retry");

        assert!(!remember("abc", 9), "same hash, new file is a file switch, not a retry");
        assert_eq!(get_active(), Some(ActiveStream { hash: "abc".into(), file_idx: 9 }));

        assert!(!remember("def", 1), "another torrent switches");
        assert_eq!(get_active(), Some(ActiveStream { hash: "def".into(), file_idx: 1 }));

        set_active(None);
    }

    /// The engine runs upstream's measured TV profile, with exactly the two
    /// embedder overrides this fork chooses: no burst (this set has no free
    /// memory to grant one mid-film) and no update check. Any other change
    /// here is a tuning change and needs device memory evidence first —
    /// the set measured 78 MB `MemAvailable` mid-film at the old C++ 72 MiB
    /// payload setting.
    #[test]
    fn the_engine_runs_the_upstream_tv_profile_with_burst_off() {
        let cfg = super::tv_config();
        assert_eq!(cfg.cache_bytes, 32 * 1024 * 1024, "TV payload cache");
        assert_eq!(cfg.cache_burst_bytes, 0, "burst disabled: no allowance is ever granted");
        assert!(!cfg.update_check, "an embedded engine does not check for updates");
        assert_eq!(cfg.peer_target, 40);
        assert_eq!(cfg.hash_threads, Some(1));
    }

    #[test]
    fn pick_file_preferred_idx_wins() {
        let files = [
            engine_file("Show.S01E02.mkv", 300),
            engine_file("Show.S01E01.mkv", 100),
        ];
        // The stream's own fileIdx beats both the season/episode match and size.
        assert_eq!(pick_file(&files, Some(1), Some(1), Some(2)), Some(1));
        assert_eq!(pick_file(&files, Some(0), None, None), Some(0));
    }

    #[test]
    fn pick_file_season_episode_match_beats_largest() {
        let files = [
            engine_file("Show.S01E01.1080p.mkv", 900),
            engine_file("Show.S01E02.720p.mkv", 100),
            engine_file("Show.S02E02.1080p.mkv", 950),
        ];
        assert_eq!(pick_file(&files, None, Some(1), Some(2)), Some(1));
        // An out-of-range preferred index does not block the match either.
        assert_eq!(pick_file(&files, Some(99), Some(1), Some(2)), Some(1));
        // Among matches for the same episode, the largest wins.
        let dupes = [
            engine_file("Show.S01E02.720p.mkv", 100),
            engine_file("Show.S01E02.1080p.mkv", 900),
        ];
        assert_eq!(pick_file(&dupes, None, Some(1), Some(2)), Some(1));
    }

    #[test]
    fn pick_file_episode_only_match_beats_largest() {
        // A pack whose files name no season: the episode spelling still picks.
        let files = [
            engine_file("Show.E02.mkv", 10),
            engine_file("Show.E03.mkv", 999),
        ];
        assert_eq!(pick_file(&files, None, Some(1), Some(2)), Some(0));
        assert_eq!(pick_file(&files, None, None, Some(2)), Some(0));
    }

    #[test]
    fn pick_file_nonmatching_names_fall_back_to_largest() {
        let files = [
            engine_file("a.mkv", 10),
            engine_file("b.mkv", 999),
            engine_file("c.mkv", 50),
        ];
        assert_eq!(pick_file(&files, None, Some(1), Some(2)), Some(1));
        // The (None, None) the older entries pass is the previous behaviour.
        assert_eq!(pick_file(&files, None, None, None), Some(1));
        assert_eq!(pick_file(&files, Some(99), None, None), Some(1));
        assert_eq!(pick_file(&files, None, Some(-1), Some(2)), Some(1));
    }

    #[test]
    fn pick_file_empty_is_none() {
        let files: [EngineFile; 0] = [];
        assert_eq!(pick_file(&files, Some(0), Some(1), Some(2)), None);
        assert_eq!(pick_file(&files, None, None, None), None);
    }

    /// Regression (owner, stable log): after leaving movie 1's player and
    /// resuming movie 2, movie 1's torrent was still pulling in the middle
    /// of movie 2's Preparing. Detail-read warms open swarms that
    /// `remember` never releases (it removes only the previously ACTIVE
    /// hash, and only after the new metadata lands), so a play resolve must
    /// release every OTHER open torrent at its head. On host there is no
    /// engine running, so the resolve fails at `open` — the sweep at the head has
    /// already run, which is what is pinned.
    #[test]
    fn a_play_resolve_releases_every_other_open_torrent_at_its_head() {
        let (a, b, c) = (
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            "cccccccccccccccccccccccccccccccccccccccc",
        );
        super::OPEN_TORRENTS.lock().unwrap_or_else(|e| e.into_inner()).clear();
        super::track_open(a);
        super::track_open(b);
        super::track_open(c);
        assert_eq!(super::tracked_hashes(), vec![a.to_string(), b.to_string(), c.to_string()]);

        let _ = super::resolve_stream(
            &format!("magnet:?xt=urn:btih:{b}"), b, None, 100);
        assert_eq!(super::tracked_hashes(), vec![b.to_string()],
            "the play resolve releases every other open torrent at its head");

        // The tracking helpers the sweep relies on: untrack drops one entry,
        // re-tracking the same hash (any case) never duplicates it.
        super::track_open(a);
        super::untrack_open(a);
        super::track_open(&b.to_ascii_uppercase());
        assert_eq!(super::tracked_hashes(), vec![b.to_string()]);

        // Removing the torrent ACTIVE still names clears ACTIVE with it, so
        // a cached engine URL for the removed torrent is never trusted
        // while its replacement is still resolving (or after it failed).
        {
            let mut active = ACTIVE.lock().unwrap_or_else(|e| e.into_inner());
            *active = Some(ActiveStream { hash: a.to_string(), file_idx: 0 });
        }
        assert_eq!(ACTIVE.lock().unwrap_or_else(|e| e.into_inner()).as_ref().map(|x| x.hash.as_str()), Some(a),
            "precondition: ACTIVE names the about-to-be-swept torrent (untracked here)");
        super::track_open(a);
        super::sweep_others(b);
        assert!(ACTIVE.lock().unwrap_or_else(|e| e.into_inner()).is_none(),
            "sweeping the active torrent clears ACTIVE");
        assert_eq!(super::tracked_hashes(), vec![b.to_string()]);

        *ACTIVE.lock().unwrap_or_else(|e| e.into_inner()) = None;
        super::OPEN_TORRENTS.lock().unwrap_or_else(|e| e.into_inner()).clear();
    }

    /// The facade against a real engine: start binds the loopback HTTP
    /// server, stats answer, a peerless magnet times out inside the
    /// caller's deadline (its metadata fetch continues in the engine, as
    /// a joined add, past our return), and stop leaves the host build
    /// unavailable again. Ignored because it opens real sockets (peer
    /// listener, DHT); run explicitly on a host loopback bench. Payload
    /// through the facade needs a loopback seeder plus tracker fixture
    /// and is tracked separately in docs/nuvio/TORRENT-ENGINE.md.
    #[test]
    #[ignore = "starts a real seedpipe engine (listen/DHT sockets)"]
    fn the_engine_starts_stops_and_times_out_a_peerless_magnet() {
        assert!(super::start_engine("", ""), "the engine refused to start");
        assert!(super::available());
        let s = super::stats().expect("stats while running");
        assert_eq!(s.disk_capacity, 32 * 1024 * 1024, "TV profile pool cap");

        let ih = "0123456789abcdef0123456789abcdef01234567";
        let err = super::resolve_stream(
            &format!("magnet:?xt=urn:btih:{ih}"),
            ih,
            None,
            1_200,
        )
        .unwrap_err();
        assert!(err.contains("metadata timeout"), "{err}");

        super::stop_engine();
        assert!(!super::available(), "a stopped host engine stays unavailable");
    }

    /// The gate reads the session's own ready bytes: below 1 MiB and not
    /// ready keeps waiting; the threshold or a completed target releases it.
    #[test]
    fn the_prebuffer_gate_reads_the_sessions_ready_bytes() {
        assert!(!super::prebuffer_met(0, false));
        assert!(!super::prebuffer_met(super::PREBUFFER_BYTES - 1, false));
        assert!(super::prebuffer_met(super::PREBUFFER_BYTES, false));
        assert!(super::prebuffer_met(123, true), "a completed target releases the gate early");
    }

    /// Hand the URL to the player promptly. The hold-until-3-s gate lives in the player, so a
    /// bigger torrent prebuffer only delays when that gate can start.
    #[test]
    fn the_prebuffer_only_covers_the_header_and_first_units() {
        assert_eq!(
            super::PREBUFFER_BYTES,
            1024 * 1024,
            "the URL must reach the player before the sink's 3 s gate begins"
        );
        assert!(
            super::PREBUFFER_MAX_WAIT.as_secs() <= 10,
            "the prebuffer wait must stay advisory inside the resolve deadline"
        );
    }
}
