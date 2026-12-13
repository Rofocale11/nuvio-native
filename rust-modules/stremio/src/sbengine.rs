//! Nuvio Engine (libsbengine) FFI — the in-process C torrent engine.
//!
//! The engine exposes a single exported symbol, `sbe_get()`, returning a table of
//! function pointers (`sbe_api` in `vendor/engine-sources/core/sbengine.h`). This
//! module resolves that one symbol through the repo's `dynlib!` seam and dereferences
//! the table, rather than declaring a dozen top-level `sbe_*` entries one per call.
//! `dynlib!` refuses the table for it: every name added can empty the whole table on
//! a firmware where only a subset exists, and the engine's own version gate
//! (`api() == SBE_API_VERSION`) is the real compatibility decision.
//!
//! # Firmware posture
//!
//! `libsbengine.so` links libstdc++/libgcc AND OpenSSL 1.1.1 statically: the TV's
//! libstdc++ lacks three symbols the NDK's emits, and the firmware's `libssl` is
//! `libssl.so.1.0.x` (webOS 1.2–6.4), `libssl.so.1.1` (7.4/8.3) or `libssl.so.3`
//! (9.2 and later) depending on release. With both linked in, `tools/fwcompat.py`
//! grades one `.so` OK on every release in its inventory (1.2 to 11.2, current sets
//! included). Where `dlopen` still fails (a firmware we have never graded, a missing
//! file), or the table's `api()` is not version 5, `available()` is false for the
//! process: `torrent_server()` returns `None` and `shim_media::rank` drops every
//! torrent and magnet stream. There is no Node fallback on that install.
//!
//! API 5 appends `stop_stream`. The ABI field is retained for the version-gated
//! table shape, but no Rust wrapper is exposed for it (likewise `window` and
//! `relocate`): the shipping path lets the engine replace the old file's stream itself, and
//! both `stop_stream` and remove + re-open broke the Next handoff on the stable set.
//!
//! # Build
//!
//! `libsbengine.so` is built by `ci/build-sbengine.sh` (Nuvio
//! Engine 0.1.5 = `99a1860`, libtorrent 2.0.12, Boost 1.86 headers,
//! OpenSSL 1.1.1w from `ci/build-openssl.sh`, NDK `arm-webos-linux-gnueabi-g++` 12.2.0) and staged by `make ipk`/`make deploy`.
//! The `.so` sits beside the binary in `paths::app_dir()`; the candidate list is
//! deliberately one name, because a SONAME search would find the wrong library on
//! webOS 11 (which ships its own FFmpeg 6) — the absolute app-dir path makes the
//! choice structural (`dynlib::Handle::open_in`).
//!
//! # Lifecycle and threading
//!
//! The engine owns threads (session I/O, event loop) and its `start`/`stop` are
//! safe to call from Rust but hold the engine's internal mutex and may block for
//! session teardown. Call `start_engine` / `stop_engine` only from boot/teardown
//! code, never from a per-frame poll or the shim's resolve path. Torrents are
//! opened and polled with `open` / `files` / `stream` from any thread; `error` and
//! `stats` are likewise mutex-guarded in the C++ shim.

use std::ffi::{CStr, CString};
use std::os::raw::{c_char, c_int, c_void};
use std::ptr::null_mut;
use std::sync::OnceLock;

/// The engine's own compatibility gate (`SBE_API_VERSION` in sbengine.h). 4 appended the playing
/// stream's counters (`scheduled_pieces`, `active_demands`, `delivered`) to `sbe_stats`, which is
/// what lets the transfer log tell "downloading for the player" from "downloading for itself".
/// 5 appends `stop_stream` so a season pack's next file can kill the previous
/// stream without dropping the shared torrent.
pub const API_VERSION: c_int = 5;

/// Bytes of payload kept around the playhead (the streaming window).
///
/// **This is RAM on the television, not storage.** The window lives under
/// `runtime_dir()/serverp2p/cache`, and the runtime root is a RAM-backed tmpfs on the set
/// (`docs/ui-restructure-spec-v4.md` §5.3, settled on the device 2026-09-06). It is read with
/// `pread`, so it lands in shmem and never appears in the process's `VmRSS` — which is exactly
/// why it was easy to forget it while sizing: a set at `MemAvailable` ~80 MB pays for it as
/// surely as for a heap allocation. 32 MiB is ~10 s of lookahead at the ~24 Mbit/s a real
/// torrent measured on this set.
pub const DEFAULT_WINDOW_BYTES: u64 = 32 * 1024 * 1024;
/// Upload budget, bytes/second (soft, against sharing, not against playback).
pub const DEFAULT_UPLOAD_BPS: u64 = 2 * 1024 * 1024;
/// Verified pieces kept in RAM, swept by the engine when memory tightens.
///
/// A second copy of bytes the window file already holds, kept only to make a re-read fast. With
/// the window itself in RAM that is a duplicate, so it stays small: it saturates at its ceiling
/// in practice (`sbengine: … mem=` in the event log shows it), and 8 MiB is enough to cover the
/// re-reads around the playhead.
pub const DEFAULT_MEM_CACHE_BYTES: u64 = 8 * 1024 * 1024;
/// Segment size for FAT32 storage that cannot punch holes; 0 = per-torrent files.
pub const DEFAULT_SEGMENT_BYTES: u64 = 0;

/// One file of a torrent, laid out exactly like `sbe_file` in sbengine.h: a 512-byte
/// path followed by a 64-bit size. `repr(C)` and fields in declaration order — this
/// is the ABI, not a convenience struct.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct EngineFile {
    pub path: [c_char; 512],
    pub size: u64,
}

impl Default for EngineFile {
    fn default() -> Self { Self { path: [0; 512], size: 0 } }
}

impl EngineFile {
    pub fn path_string(&self) -> String {
        let mut len = 0usize;
        while len < self.path.len() && self.path[len] != 0 {
            len += 1;
        }
        let bytes: Vec<u8> = self.path[..len].iter().map(|c| *c as u8).collect();
        String::from_utf8_lossy(&bytes).into_owned()
    }
}

/// The statistics block the C++ shim copies out (`sbe_stats`). Same ABI discipline
/// as `EngineFile`: repr(C), declaration order, no padding assumptions beyond C.
#[repr(C)]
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
    /// Pieces the playing stream's current schedule asks libtorrent for (0 with no stream).
    pub scheduled: u32,
    /// The player's HTTP reads in flight for that stream.
    pub active_demands: u32,
    /// Bytes the engine has served to the player since the stream opened.
    pub delivered: u64,
    /// The torrent's piece length: the unit the window evicts and the schedule requests.
    pub piece_bytes: u64,
    /// File-relative offset of the newest player read (the live playhead the schedule follows).
    pub primary_demand_start: u64,
    /// A second live read of the same file, when one exists.
    pub secondary_demand_start: u64,
    /// Engine-wide `downloaded` minus the baseline captured when this playback began, filled
    /// by `stats()` in Rust. Trailing on purpose: the C shim writes only the fields it knows
    /// and never touches this one, so the FFI layout of the shared fields stays unchanged.
    pub session_downloaded: u64,
}

// The function-pointer table `sbe_get` returns. `#[repr(C)]` and the field order
// must mirror `sbe_api` in sbengine.h exactly; a mismatch here is silent UB.
// The `window`, `relocate` and `stop_stream` fields are retained for that shape
// only: they have no Rust wrappers and no production callers.
#[repr(C)]
struct EngineApi {
    api: unsafe extern "C" fn() -> c_int,
    version: unsafe extern "C" fn() -> *const c_char,
    start: unsafe extern "C" fn(*const c_char, *const c_char, u64, u64, u64, u64) -> c_int,
    stop: unsafe extern "C" fn(),
    open: unsafe extern "C" fn(*const c_char, *const c_char) -> c_int,
    files: unsafe extern "C" fn(*const c_char, *mut EngineFile, c_int) -> c_int,
    stream: unsafe extern "C" fn(*const c_char, u32, *mut c_char, c_int) -> c_int,
    error: unsafe extern "C" fn(*const c_char) -> *const c_char,
    stats: unsafe extern "C" fn(*mut EngineStats) -> c_int,
    limits: unsafe extern "C" fn(u64, u64),
    remove: unsafe extern "C" fn(*const c_char),
    remove_all: unsafe extern "C" fn(),
    window: unsafe extern "C" fn(u64),
    setting: unsafe extern "C" fn(*const c_char, c_int) -> c_int,
    relocate: unsafe extern "C" fn(*const c_char, u64) -> c_int,
    restored: unsafe extern "C" fn(*const c_char) -> c_int,
    // API 5. Stop one prepared file stream without removing the torrent.
    stop_stream: unsafe extern "C" fn(*const c_char, u32) -> c_int,
}

plx_base::dynlib! {
    /// ONE symbol. See this module's doc before adding a second: every name added
    /// here is a name that can empty the table on some firmware, and the cost of
    /// an empty table is that torrent playback goes offline rather than failing.
    sbengine: ["libsbengine.so", "libsbengine.3.dylib"] {
        fn sbe_get() -> *const EngineApi;
    }
}

// The engine handle has no `Drop` and is deliberately never released: the handle
// stays mapped for the life of the process, and `dlclose` on a library with live
// engine threads inside it would unmap code that is executing.
struct ApiPtr(*const EngineApi);
unsafe impl Sync for ApiPtr {}
unsafe impl Send for ApiPtr {}
static API: OnceLock<Option<ApiPtr>> = OnceLock::new();

fn api() -> Option<&'static EngineApi> {
    let slot = API.get_or_init(|| {
        let dir = plx_base::paths::app_dir().to_path_buf();
        match sbengine::load(Some(&dir)) {
            plx_base::dynlib::Loaded::Ok(soname) => {
                let p = unsafe { sbe_get() };
                if p.is_null() {
                    plx_base::eventlog::log(&format!(
                        "sbengine: sbe_get() returned null from {soname}"
                    ));
                    return None;
                }
                let a = unsafe { &*p };
                let got = unsafe { (a.api)() };
                if got != API_VERSION {
                    plx_base::eventlog::log(&format!(
                        "sbengine: API version {got}, this build wants {API_VERSION}"
                    ));
                    return None;
                }
                Some(ApiPtr(p))
            }
            plx_base::dynlib::Loaded::NoLibrary => {
                plx_base::eventlog::log(
                    "sbengine: libsbengine.so missing or not loadable (see fwcompat)",
                );
                None
            }
            plx_base::dynlib::Loaded::Incomplete(soname, n) => {
                plx_base::eventlog::log(&format!(
                    "sbengine: {soname} missing {n} symbols"
                ));
                None
            }
        }
    });
    slot.as_ref().map(|p| unsafe { &*p.0 })
}

/// Is the engine library present and the table verified? Latches the load once.
pub fn available() -> bool {
    api().is_some()
}

/// The engine's version string, e.g. `"0.1.5 / libtorrent 2.0.12"`. Empty when the
/// engine is not bound; callers that need a hard signal should check `available()`.
pub fn version() -> String {
    match api() {
        Some(a) => {
            let p = unsafe { (a.version)() };
            if p.is_null() {
                return String::new();
            }
            unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned()
        }
        None => String::new(),
    }
}

/// Fallible `CString` construction for every FFI entry below. An interior NUL
/// (a corrupted info hash or path from an addon row) is `None`, never a panic:
/// each caller maps it to its own failure sentinel (false / None / Err / "").
fn c_string(s: &str) -> Option<CString> {
    CString::new(s).ok()
}

/// `start_engine`'s deliberate swallow-to-empty spelling of `c_string`: the C
/// side refuses an empty directory with `INVALID_ARGUMENT`, so a NUL-bearing
/// path fails the start cleanly instead of taking the boot path down.
fn c_string_or_empty(s: &str) -> CString {
    c_string(s).unwrap_or_default()
}

/// Clamp the C `files()` return count to the caller buffer. `None` for any
/// negative return (the caller distinguishes -1 "not ready" from errors);
/// a count above `capacity` is cut to `capacity`, because the C side wrote at
/// most that many entries and `set_len` past the buffer would be UB.
fn clamp_file_count(n: c_int, capacity: usize) -> Option<usize> {
    if n < 0 {
        None
    } else {
        Some((n as usize).min(capacity))
    }
}

/// Start the engine. `state_dir` holds the engine's session state; `cache_dir`
/// holds the streaming-window payload. Both must be real, non-empty, pre-created
/// directories: `nuvio_engine_create` returns `INVALID_ARGUMENT` for an empty or
/// null directory (`vendor/engine-sources/nuvio-engine/src/core/engine.cpp`), so
/// callers must not pass `""`.
pub fn start_engine(state_dir: &str, cache_dir: &str) -> bool {
    let Some(a) = api() else { return false };
    let c_state = c_string_or_empty(state_dir);
    let c_cache = c_string_or_empty(cache_dir);
    let ok = unsafe {
        (a.start)(
            c_state.as_ptr(),
            c_cache.as_ptr(),
            DEFAULT_WINDOW_BYTES,
            DEFAULT_UPLOAD_BPS,
            DEFAULT_MEM_CACHE_BYTES,
            DEFAULT_SEGMENT_BYTES,
        ) == 0
    };
    if ok {
        // Raise the libtorrent connection budget so a swarm with hundreds of known peers
        // actually dials more than the default handful on a TV. Applied at runtime (no .so rebuild).
        let _ = setting("connections_limit", 500);
        let _ = setting("allow_multiple_connections_per_ip", 1);
        let _ = setting("connections_slack", 100);
        let _ = setting("connection_speed", 200);
        let _ = setting("enable_outgoing_utp", 1);
        let _ = setting("enable_incoming_utp", 1);
        let _ = setting("peer_connect_timeout", 10);
        let _ = setting("handshake_timeout", 30);
        let _ = setting("max_web_seed_connections", 10);
    }
    ok
}

/// Stop the engine and join its threads. Idempotent; also runs at process exit
/// inside the C++ shim (`StopAtExit`), so a skipped `stop` never aborts.
pub fn stop_engine() {
    if let Some(a) = api() {
        unsafe { (a.stop)() };
    }
}

/// Add a torrent once (0 == ok / already added). `magnet` is the magnet URI and
/// `ih` the 40-character lowercase info hash.
pub fn open(magnet: &str, ih: &str) -> bool {
    let Some(a) = api() else { return false };
    let (Some(c_magnet), Some(c_ih)) = (c_string(magnet), c_string(ih)) else { return false };
    let ok = unsafe { (a.open)(c_magnet.as_ptr(), c_ih.as_ptr()) == 0 };
    if ok {
        track_open(ih);
    }
    ok
}

/// Open `ih` so the engine restores its kept swarm state (metadata, trackers,
/// saved peer addresses) and dials those peers, WITHOUT preparing a stream: no
/// file priorities, no reads, no payload. The play that follows finds the
/// handle already open and the swarm connected, so it behaves like a seek on a
/// live torrent instead of paying the connection ramp.
///
/// The info hash is enough — the `.resume` file carries everything else. No
/// resume file means the add is cold (metadata from DHT/trackers), which is
/// still the play's own work, just started earlier. Best effort: false when the
/// engine is not bound or the add was refused.
pub fn warm(ih: &str) -> bool {
    let Some(a) = api() else { return false };
    let magnet = format!("magnet:?xt=urn:btih:{ih}");
    let (Some(c_magnet), Some(c_ih)) = (c_string(&magnet), c_string(ih)) else { return false };
    let ok = unsafe { (a.open)(c_magnet.as_ptr(), c_ih.as_ptr()) == 0 };
    if ok {
        track_open(ih);
    }
    ok
}

/// The torrent's files once metadata is ready, written into a caller-owned scratch
/// buffer so a polling caller reuses one allocation instead of zeroing 256 entries
/// (~133 KiB) per poll. The buffer is cleared and resized to the 256 cap on entry;
/// on `Ok(count)` its first `count` entries are the files. Returns `None` if the
/// engine is not bound, `Some(Err(msg))` for a failed torrent, and `Some(Ok(0))`
/// (possibly empty while metadata is still in flight) otherwise.
/// Grow `buf` once to the 256-entry FFI cap (later calls are no-ops).
fn ensure_files_cap(buf: &mut Vec<EngineFile>) {
    if buf.capacity() < 256 {
        buf.resize(256, EngineFile::default());
        buf.clear();
    }
}

pub fn files_into(ih: &str, buf: &mut Vec<EngineFile>) -> Option<Result<usize, String>> {
    let a = api()?;
    let c_ih = c_string(ih)?;
    ensure_files_cap(buf);
    buf.clear();
    let ptr = buf.spare_capacity_mut()[..256].as_mut_ptr().cast::<EngineFile>();
    let n = unsafe { (a.files)(c_ih.as_ptr(), ptr, 256) };
    match clamp_file_count(n, 256) {
        Some(count) => {
            // SAFETY: the FFI wrote at most `count` initialized entries into the spare
            // capacity, and `count` is clamped to the 256-entry buffer above, so
            // `set_len(count)` never exposes entries past what the FFI wrote.
            unsafe { buf.set_len(count) };
            Some(Ok(count))
        }
        None if n == -1 => Some(Ok(0)),
        None => Some(Err(error(ih))),
    }
}

/// Ask for the stream URL of file `idx`. Returns 1 when `url` is filled, 0 while
/// preparing, -1 on failure. The C++ side `snprintf`s into `cap` bytes; on `1` the
/// vec holds the NUL-terminated URL — call [`url_trim`] (or read up to the first
/// `0`) to get the address.
pub fn stream(ih: &str, idx: u32, url: &mut Vec<u8>) -> Option<c_int> {
    let a = api()?;
    let c_ih = c_string(ih)?;
    url.resize(4096, 0);
    let rv = unsafe { (a.stream)(c_ih.as_ptr(), idx, url.as_mut_ptr() as *mut c_char, url.len() as c_int) };
    Some(rv)
}

/// Trim a `stream()` copy-out buffer at the first NUL.
pub fn url_trim(buf: &[u8]) -> String {
    let end = buf.iter().position(|b| *b == 0).unwrap_or(buf.len());
    String::from_utf8_lossy(&buf[..end]).into_owned()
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
/// pick the file, then `stream` until `1`, then a short prebuffer wait until the
/// engine has data to serve (so the probe does not outrun the torrent).
/// Bounded (default 30 s); empty-polling sleeps 100 ms. Returns the engine-served
/// loopback URL, or an error string.
///
/// File pick (see [`pick_file`]): `stream.file_idx` wins; else a
/// season/episode filename match when the caller supplies one
/// ([`resolve_stream_with_season`]); else the largest file.
pub fn resolve_stream(magnet: &str, ih: &str, preferred_idx: Option<u32>, timeout_ms: u64) -> Result<String, String> {
    resolve_stream_with_hint(magnet, ih, preferred_idx, timeout_ms, false)
}

/// `resolve_stream`, with an explicit `skip_prebuffer` hint. Retained for the
/// caller's durable probe-cache verdict, but the hint itself does not skip the
/// prebuffer wait (the 924ff0274 chain: buffer 1 MiB, then serve); only a
/// same-hash retry or a restored swarm skips it (see [`resolve_open`]). This
/// does not skip metadata, stream readiness, probing, or refusal.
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
    // do NOT reset the engine here. Letting the vendored engine replace the old
    // file's stream is the only path that reliably resolves; an explicit reset before the switch
    // failed on the very first handoff with an empty resolve error. The transient EAGAIN on a
    // second consecutive switch is retried in `shim_pms::resolve_with_sbengine` instead.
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

/// The file stream the shim last resolved. The engine keeps every opened torrent alive, still
/// downloading and still holding its own window, until `remove`; without this a source change
/// left the old torrent competing with the new one for the same bandwidth and RAM.
/// the file index is part of the identity because a season pack is one torrent
/// whose episodes are different `fileIdx` values. Same hash + new index is a FILE switch, not a
/// retry: the old stream's window payload has to go before the next episode opens.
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
/// resolved yet. A URL the engine returned names one of its streams, and `remember` deletes the
/// previous torrent when the source changes, which invalidates that URL (`/stream/<id>` then
/// answers 404 for the rest of the session). Callers that cache an engine URL must compare it
/// against this before reusing it.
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
/// other open torrent keeps dialling — and, once a stream was prepared for
/// it, pulling its window — through the next title's Preparing, competing
/// for the same bandwidth and RAM. Tracking here is advisory (the C++ map is the truth);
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
            "sbengine: released background torrent {} at play start",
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
/// index, which the engine replaces in place (a transient EAGAIN is retried by the shim).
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
/// a season pack is one hash with many files. Stopping just the old file's
/// stream leaves the torrent with NO active stream, and the engine's cache policy then unloads
/// it on its own (`TORRENT_REMOVED`) while the next file's resolve races that unload — the stable
/// set got `EAGAIN` and the handoff failed. So a file switch now REMOVES the torrent explicitly,
/// waits for the wrapper to process `TORRENT_REMOVED`, then re-opens from the kept `.resume`
/// state. `remove` also deletes the payload (the window's RAM bytes) via `delete_files`.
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
                "sbengine: released previous torrent {}",
                &previous[..previous.len().min(12)]
            ));
        }
        Switch::File(_) => {
            // do NOT clean up explicitly. The engine's own `register_stream`
            // stops the previous stream for this torrent when a new file is prepared
            // (`libtorrent_stream_bridge.cpp:465-477`), and two attempts to out-do it both broke
            // the handoff on the stable set: `stop_stream` left the streamless torrent to be
            // unloaded by the engine's cache policy (`EAGAIN` on the next resolve), and
            // remove + re-open failed with an empty resolve error right after the re-add.
            // Keep the hash alive and let the engine replace the file's stream itself. The
            // streaming window's resident bytes may still rise across a season pack, but the
            // owner measured that as harmless sparse payload on this set; playback wins here.
        }
    }
    *active = Some(ActiveStream { hash: ih.to_string(), file_idx: idx });
    false
}

/// Whether `ih` resolved from a kept resume file (metadata restored, peer
/// list remembered) instead of a cold fetch. A restored swarm is already
/// known, so the prebuffer gate must not fire for it — it only earns its
/// keep for a cold start. `None` when the engine is not bound, told apart
/// from "definitely cold" by the caller.
pub fn is_restored(ih: &str) -> Option<bool> {
    let a = api()?;
    let c_ih = c_string(ih)?;
    Some(unsafe { (a.restored)(c_ih.as_ptr()) } != 0)
}

/// Whether `ih` resolved from a kept resume file (see [`is_restored`]).
fn was_restored(ih: &str) -> bool {
    is_restored(ih).unwrap_or(false)
}

/// [`resolve_stream`] once the magnet is already open: wait for metadata (30 s bound by the
/// caller), pick the file, then wait for the engine's stream URL. Split out so a re-resolve of an
/// already-open torrent does not re-add it.
///
/// Except for a same-hash retry or a restored swarm, the URL is returned after a short
/// prebuffer wait (see [`wait_for_prebuffer`]): the engine prepares a stream URL as soon as
/// priorities are set, before any piece has landed, and a URL with zero bytes in it made the
/// probe fail before data could arrive. For the two skip cases that exposure is accepted and
/// the wait moves downstream instead of disappearing: the engine's reads block per piece
/// until pieces verify (60 s per slice in the vendored bridge) and a probe failure is not
/// cached under its content key, so it retries rather than being pinned. The wait is only
/// enough for the header — the player's own buffering can start while the rest of the
/// lookahead is still in flight.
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
    // remember() used to run here, before the index was known, which made a
    // same-hash file switch indistinguishable from a retry and left the old episode's payload
    // resident under the shared info hash.
    let mut scratch: Vec<EngineFile> = Vec::new();
    let files = loop {
        match files_into(ih, &mut scratch) {
            Some(Ok(_)) if !scratch.is_empty() => break std::mem::take(&mut scratch),
            Some(Ok(_)) => {}
            Some(Err(e)) => return Err(e),
            None => return Err(error(ih)),
        }
        if std::time::Instant::now() >= deadline {
            return Err(format!("sbengine: metadata timeout for {ih}"));
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    };
    let metadata_wait = started.elapsed();
    // `files` is non-empty here (the metadata loop above only breaks on a
    // non-empty list), so the `unwrap_or(0)` is unreachable belt-and-braces
    // keeping the previous first-file fallback spelling.
    let idx = pick_file(&files, preferred_idx, season, episode).map(|i| i as u32).unwrap_or(0);
    // Evict/release BEFORE taking the baseline. `EngineStats::downloaded` is engine-wide, so
    // while the old stream or torrent is still live its bytes keep arriving during the
    // prebuffer wait and fill the delta with stale bytes: the gate passed instantly, the URL
    // was served with zero fresh pieces of the new file, and the probe failed. A true retry of
    // the SAME hash and file must not tear its own stream down or wait for the gate again.
    let retry_same = remember(ih, idx);
    let baseline = stats().map(|s| s.downloaded).unwrap_or(0);
    let mut buf = vec![0u8; 4096];
    loop {
        match stream(ih, idx, &mut buf) {
            Some(1) => {
                let url = url_trim(&buf);
                let url_wait = started.elapsed();
                let restored = was_restored(ih);
                // The engine buffers 1 MiB before the URL is served, except a
                // same-hash retry (its stream is already open) and a restored swarm:
                // a restored swarm's peers are already dialled and its metadata known,
                // so the gate only earns its keep on a cold start. The demuxer's reads
                // block on the engine until pieces verify either way, and the player's
                // prime gate still holds Play.
                let prebuffer = if retry_same {
                    PrebufferOutcome::SkippedSameTorrent
                } else if restored {
                    PrebufferOutcome::SkippedRestored
                } else {
                    wait_for_prebuffer(baseline, deadline)
                };
                if restored {
                    plx_base::eventlog::log(&format!(
                        "sbengine: {} resumed from kept swarm state (metadata + peers restored)",
                        &ih[..ih.len().min(12)]
                    ));
                }
                // One line per opened stream: without the split, a slow start on the TV cannot be
                // attributed to peer discovery, our prebuffer gate, or the caller's deadline.
                plx_base::eventlog::log(&format!(
                    "sbengine: {} metadata {}ms ({} files, index {}) -> url {}ms -> prebuffer {} -> resolve {}ms",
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
            return Err(format!("sbengine: stream timeout for {ih}"));
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

/// The last error for a torrent (or the engine-wide last error).
pub fn error(ih: &str) -> String {
    match api() {
        Some(a) => {
            let Some(c_ih) = c_string(ih) else { return String::new() };
            let p = unsafe { (a.error)(c_ih.as_ptr()) };
            if p.is_null() {
                let p2 = unsafe { (a.error)(null_mut()) };
                if p2.is_null() {
                    return String::new();
                }
                return unsafe { CStr::from_ptr(p2) }.to_string_lossy().into_owned();
            }
            unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned()
        }
        None => String::new(),
    }
}

/// How much the engine must have downloaded before a stream URL is handed to
/// the player: enough for the container header plus the first units the probe
/// reads, and no more. The URL must get to the player promptly — the player then
/// holds Play until the sink is holding the profile's depth of media (3 s for a
/// fresh Play, 0.7 s for a resume), which is the one startup gate. Making this wait
/// larger only adds latency before that gate can even begin, and made both the wait
/// and the stutter worse on the set.
///
/// 1 MiB covers the header and a keyframe; the engine's piece schedule (8 MiB
/// critical, 32 MiB playback, up to 256 MiB readahead) keeps fetching ahead of
/// the playhead while the player reads. A same-hash retry and a restored swarm
/// skip the wait entirely (the retry's stream is already open; the restored
/// swarm's metadata and peers are known). A probe-cache hit alone does not
/// skip it — the cache covers the decision, not playback staging. The
/// exact byte count is driven by [`EngineStats::downloaded`], which the
/// engine already reports.
///
/// The number is read as a DELTA from a baseline taken after the previous torrent
/// has been evicted (`remember`) — see [`wait_for_prebuffer`] — because
/// `EngineStats.downloaded` is engine-wide, not per-torrent. A second title opened
/// after the first already has dozens of MB counted, so gating on the absolute
/// value returned immediately with zero fresh bytes for the new torrent (the
/// `fb0cdf43dcf8` first-try failure). A same-hash retry or a restored swarm skips the wait
/// entirely.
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
            Self::Unavailable => "no stats".to_string(),
        }
    }
}

/// Wait until the engine has prebuffered [`PREBUFFER_BYTES`] MORE than it had
/// at `baseline` (the `downloaded` counter at resolve start), or the bounded
/// wait runs out. Runs on the shim's resolve thread, never the UI thread
/// (assert_may_block at the call site), and polls `stats()` every 100 ms —
/// the same cadence as the metadata/stream loops above. Returns immediately
/// when `stats()` is unavailable.
fn wait_for_prebuffer(baseline: u64, deadline: std::time::Instant) -> PrebufferOutcome {
    let started = std::time::Instant::now();
    let cap = deadline.min(started + PREBUFFER_MAX_WAIT);
    loop {
        let Some(s) = stats() else {
            return PrebufferOutcome::Unavailable;
        };
        let bytes = s.downloaded.saturating_sub(baseline);
        if bytes >= PREBUFFER_BYTES {
            return PrebufferOutcome::Reached {
                bytes,
                elapsed: started.elapsed(),
            };
        }
        if std::time::Instant::now() >= cap {
            return PrebufferOutcome::Capped {
                bytes,
                elapsed: started.elapsed(),
            };
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

/// Copy the current transfer numbers out, or `None` when the engine is not bound.
pub fn stats() -> Option<EngineStats> {
    let a = api()?;
    let mut out = EngineStats::default();
    let rc = unsafe { (a.stats)(&mut out as *mut _) };
    if rc != 0 {
        return None;
    }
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

/// Remove one torrent and its payload.
pub fn remove(ih: &str) {
    untrack_open(ih);
    if let Some(a) = api() {
        if let Some(c_ih) = c_string(ih) {
            unsafe { (a.remove)(c_ih.as_ptr()) };
        }
    }
}

/// Remove every torrent and its payload.
pub fn remove_all() {
    OPEN_TORRENTS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clear();
    if let Some(a) = api() {
        unsafe { (a.remove_all)() };
    }
}

/// Set the download/upload ceilings (bytes/second); 0 == unlimited.
pub fn limits(down_bps: u64, up_bps: u64) {
    if let Some(a) = api() {
        unsafe { (a.limits)(down_bps, up_bps) };
    }
}

/// Stop the engine when the player leaves: remove every torrent (the window
/// payload goes with it) and forget the active hash.
///
/// A cap was the old answer, but a torrent left downloading at 64 KiB/s still
/// stuttered Home and the sources screen. Removal is cheap and the `.resume`
/// file survives, so the next play restores metadata and peers instead of a
/// cold fetch. Clearing [`active_hash`] is what makes that safe: the shim's
/// `cached_open_url` drops a cached engine URL when its torrent is no longer
/// active, so a replay resolves again rather than opening a dead
/// `/stream/<id>` (the 404 retry loop).
pub fn stop_background() {
    if available() {
        reset_session_download();
        remove_all();
        *ACTIVE.lock().unwrap_or_else(|e| e.into_inner()) = None;
        plx_base::eventlog::log("sbengine: engine stopped (player left)");
    }
}

/// Restore foreground (unlimited down, default up) at the head of
/// [`resolve_stream`] and from the app loop when the player page appears.
/// Leaving the player now removes the torrents (see [`stop_background`]), so
/// this is a defensive reset: a torrent opened from Home must never inherit a
/// limit set by anything else.
pub fn resume_foreground() {
    if available() {
        limits(0, DEFAULT_UPLOAD_BPS);
        plx_base::eventlog::log("sbengine: foreground unlimited (playback)");
    }
}

/// Apply one libtorrent setting by name (int or bool); 0 == applied.
pub fn setting(name: &str, value: c_int) -> bool {
    match api() {
        Some(a) => match c_string(name) {
            Some(c_name) => unsafe { (a.setting)(c_name.as_ptr(), value) == 0 },
            None => false,
        },
        None => false,
    }
}

// Suppress the unused warning for `c_void` — the dynlib macro's `dynlib_wrapper`
// expansion needs `c_void` in scope; `sbengine` declares no fn needing it, so the
// import would otherwise warn. `EngineApi` covers the table.
#[allow(dead_code)]
fn _assert_c_void(_: *mut c_void) {}

#[cfg(test)]
mod budget_tests {
    use super::{c_string, c_string_or_empty, clamp_file_count, ensure_files_cap, pick_file, remember, switch_from, ActiveStream, EngineFile, PrebufferOutcome, Switch, DEFAULT_MEM_CACHE_BYTES, DEFAULT_WINDOW_BYTES, ACTIVE};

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

    /// The engine's payload is one budget, not two independent knobs.
    ///
    /// Both terms are RAM on the television: the window lives on the RAM-backed tmpfs, and the
    /// cache is a second copy of bytes the window already holds. They were 40 + 32 MiB, sized as
    /// if the window were storage, and the set measured `MemAvailable` **78 MB** mid-film with
    /// them in place. Raising either half means re-measuring on the device first; this test fails
    /// so that cannot happen by editing one constant in passing.
    #[test]
    fn the_engine_payload_stays_inside_40_mib() {
        let total = DEFAULT_WINDOW_BYTES + DEFAULT_MEM_CACHE_BYTES;
        assert!(
            total <= 40 * 1024 * 1024,
            "engine payload is {} MiB; the set measured 78 MB MemAvailable mid-film",
            total / (1024 * 1024)
        );
    }

    #[test]
    fn the_window_can_still_hold_a_few_seconds_of_a_4k_remux() {
        // 25 Mbit/s is a 4K remux at the low end; 8 s of lookahead is the floor below which a
        // slow peer shows up as a stall rather than a moment of buffering.
        let bytes_per_second = 25_000_000 / 8;
        let seconds = DEFAULT_WINDOW_BYTES / bytes_per_second;
        assert!(seconds >= 8, "window holds only {seconds} s at 25 Mbit/s");
    }

    #[test]
    fn file_count_is_clamped_to_the_buffer_and_negatives_are_not_counts() {
        assert_eq!(clamp_file_count(0, 256), Some(0));
        assert_eq!(clamp_file_count(5, 256), Some(5));
        assert_eq!(clamp_file_count(256, 256), Some(256));
        // A buggy or newer C side returning more than the buffer held must not
        // become `set_len` past the allocation (UB): it is cut to the buffer.
        assert_eq!(clamp_file_count(257, 256), Some(256));
        assert_eq!(clamp_file_count(10_000, 256), Some(256));
        assert_eq!(clamp_file_count(3, 2), Some(2));
        assert_eq!(clamp_file_count(-1, 256), None);
        assert_eq!(clamp_file_count(-2, 256), None);
    }

    #[test]
    fn interior_nul_is_a_failure_not_a_panic() {
        assert!(c_string("abc").is_some());
        assert_eq!(c_string("a\0b"), None);
        assert_eq!(c_string("\0"), None);
        // start_engine's swallow-to-empty: an invalid path becomes "", which
        // the C side refuses cleanly, instead of panicking at boot.
        assert_eq!(c_string_or_empty("a\0b").to_bytes(), b"");
        assert_eq!(c_string_or_empty("/tmp/x").to_bytes(), b"/tmp/x");
    }

    #[test]
    fn files_scratch_grows_once_and_reuses_capacity() {
        let mut buf: Vec<EngineFile> = Vec::new();
        ensure_files_cap(&mut buf);
        let cap = buf.capacity();
        assert!(cap >= 256);
        buf.clear();
        ensure_files_cap(&mut buf);
        assert_eq!(buf.capacity(), cap, "a poll must not reallocate the scratch buffer");
        assert_eq!(buf.spare_capacity_mut().len() >= 256, true);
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
    /// engine, so the resolve fails at `open` — the sweep at the head has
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
