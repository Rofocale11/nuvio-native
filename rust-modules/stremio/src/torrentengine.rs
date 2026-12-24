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
//!   directory and no per-torrent resume file. Torrent records (metadata,
//!   trackers, saved peers, resume marks) persist through a `MetaStore`
//!   backed by one table in the fork's single `nuvio.redb`, and
//!   `Engine::restore` reloads them (unloaded) at start — the `.resume` file's
//!   successor, inside the one-store rule rather than beside it. Removing a
//!   torrent deletes its record, as `remove` always has.
//! - `stream()` no longer waits for a C++ "prepared stream": once metadata is
//!   in, the URL is seedpipe's `/stream/{info_hash}/{file}` on our ephemeral
//!   loopback port, and a reader exists only when the demuxer actually GETs.
//!   Starting the download ahead of the probe is a seedpipe prebuffer
//!   session, opened in `resolve_open`; the URL is then served immediately
//!   and the session keeps warming in the background;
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

use seedpipe_engine::{
    AddOptions, Engine, EngineConfig, Encryption, Id20, Link, MemStore, MetaStore, Restored,
    Resume, StoredFile, StoreError, TorrentCategory, TorrentDetails, TorrentHandle, TorrentRecord,
    Watched,
};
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
    // Kill actors promptly, keep records: seedpipe's idle sweeper unloads a
    // torrent back to its stored record once it has been idle (no reader, no
    // live prebuffer) for this long, instead of our player-leave /
    // source-switch paths deleting the record. A minute keeps a warmed
    // swarm loaded through a normal detail-page dwell (its peers also need
    // ~10 s to be saved as known peers) while still bounding how long
    // dormant actors linger; peers disconnect at sleep (~3 s) regardless.
    cfg.idle_unload = Some(std::time::Duration::from_secs(60));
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
    /// Bytes delivered to readers since the current playback/seek began, excluding readers
    /// that existed before the last reset.
    pub session_delivered: u64,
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

// ---------------------------------------------------------------------------
// The seedpipe MetaStore over the one durable store (`nuvio.redb`, table
// `torrent_engine`): records, info dictionaries and named values under
// `rec:`/`info:`/`kv:` keys. The record byte format is upstream
// persist-redb's (Apache-2.0): a version byte then little-endian fields,
// strings and lists u32-length-prefixed. We always encode the current
// version (6: watched files included) and decode 1..=6, so an upstream
// format bump is a decode-side sync in this one place. Malformed rows are
// skipped and counted (`Restored.skipped`), never fatal — the same posture
// as the store's own quarantine of unreadable records.
// ---------------------------------------------------------------------------

struct EngineStore {
    store: Arc<plx_nuvio_store::Store>,
}

/// Stored torrent records kept in `nuvio.redb`: the newest this many by
/// `added_at`. Older records (and their info dictionaries) are dropped on
/// save; a dropped torrent simply fetches metadata cold if played again.
/// Retirement keeps records, so without a bound the table would grow by one
/// record per title ever opened, past the store's 50 MiB soft budget (which
/// sheds only TTL cache tables, never durable rows).
const MAX_STORED_TORRENTS: usize = 256;

fn rec_key(ih: &Id20) -> String { format!("rec:{}", ih.as_string()) }
fn info_key(ih: &Id20) -> String { format!("info:{}", ih.as_string()) }

fn store_err(e: String) -> StoreError {
    StoreError(e)
}

impl EngineStore {
    /// Drop the oldest records (by `added_at`) beyond `keep`, with their
    /// info dictionaries. Best effort: a prune failure is logged, never
    /// failed into the save that triggered it.
    fn prune_to(&self, keep: usize) {
        let mut rows: Vec<(u64, String)> = Vec::new();
        for (key, value) in self.store.list(plx_nuvio_store::Table::TorrentEngine) {
            let Some(hex) = key.strip_prefix("rec:") else { continue };
            // added_at sits at offset 21 (version byte + info hash) in the
            // record format; unparseable rows sort as oldest.
            let added_at = record_added_at(&value).unwrap_or(0);
            rows.push((added_at, hex.to_string()));
        }
        if rows.len() <= keep {
            return;
        }
        rows.sort();
        let remove: Vec<String> = rows
            .iter()
            .take(rows.len() - keep)
            .flat_map(|(_, hex)| {
                [
                    format!("rec:{hex}"),
                    format!("info:{hex}"),
                    // The engine's known-peers row for this hash (its
                    // `peers/<hash>` value key) goes with the record.
                    format!("kv:peers/{hex}"),
                ]
            })
            .collect();
        let refs: Vec<&str> = remove.iter().map(String::as_str).collect();
        if let Err(e) = self
            .store
            .put_many(plx_nuvio_store::Table::TorrentEngine, &[], &refs)
        {
            plx_base::eventlog::log(&format!("torrentengine: record prune failed: {e}"));
        }
    }

}

impl MetaStore for EngineStore {
    fn load_all(&self) -> Result<Restored, StoreError> {
        // Prune here, at restore time, before the engine registers any of
        // these records: deleting rows from save_meta instead would strand
        // loaded torrents whose in-memory record still says persisted.
        self.prune_to(MAX_STORED_TORRENTS);
        let mut out = Restored::default();
        for (key, value) in self.store.list(plx_nuvio_store::Table::TorrentEngine) {
            let Some(hex) = key.strip_prefix("rec:") else { continue };
            match decode_record(&value) {
                Some(rec) if rec.info_hash.as_string() == hex => out.torrents.push(rec),
                _ => out.skipped += 1,
            }
        }
        out.torrents.sort_by_key(|r| r.added_at);
        Ok(out)
    }

    fn load_info(&self, ih: &Id20) -> Result<Option<Vec<u8>>, StoreError> {
        Ok(self.store.get(plx_nuvio_store::Table::TorrentEngine, &info_key(ih)))
    }

    fn save_meta(&self, rec: &TorrentRecord, info: &[u8]) -> Result<(), StoreError> {
        self.store
            .put_many(
                plx_nuvio_store::Table::TorrentEngine,
                &[
                    (rec_key(&rec.info_hash), encode_record(rec)),
                    (info_key(&rec.info_hash), info.to_vec()),
                ],
                &[],
            )
            .map_err(store_err)?;
        Ok(())
    }

    fn save_record(&self, rec: &TorrentRecord) -> Result<(), StoreError> {
        // Update only: a record removed meanwhile stays removed.
        let key = rec_key(&rec.info_hash);
        if self.store.get(plx_nuvio_store::Table::TorrentEngine, &key).is_some() {
            self.store
                .put(plx_nuvio_store::Table::TorrentEngine, &key, &encode_record(rec))
                .map_err(store_err)?;
        }
        Ok(())
    }

    fn save_record_durable(&self, record: &TorrentRecord) -> Result<(), StoreError> {
        // Update-only like save_record: every put here already commits, and
        // the trait default (load_info + save_meta) would rewrite the whole
        // info dictionary for a resume-position tick.
        self.save_record(record)
    }

    fn remove(&self, ih: &Id20) -> Result<(), StoreError> {
        let rec = rec_key(ih);
        let info = info_key(ih);
        self.store
            .put_many(plx_nuvio_store::Table::TorrentEngine, &[], &[&rec, &info])
            .map_err(store_err)
    }

    fn get_values(&self, keys: &[&str]) -> Result<Vec<Option<Vec<u8>>>, StoreError> {
        Ok(keys
            .iter()
            .map(|key| {
                self.store
                    .get(plx_nuvio_store::Table::TorrentEngine, &format!("kv:{key}"))
            })
            .collect())
    }

    fn put_values(&self, values: &[(&str, &[u8])]) -> Result<(), StoreError> {
        let rows: Vec<(String, Vec<u8>)> = values
            .iter()
            .map(|(key, value)| (format!("kv:{key}"), value.to_vec()))
            .collect();
        self.store
            .put_many(plx_nuvio_store::Table::TorrentEngine, &rows, &[])
            .map_err(store_err)
    }

    fn get_value(&self, key: &str) -> Result<Option<Vec<u8>>, StoreError> {
        Ok(self.store.get(plx_nuvio_store::Table::TorrentEngine, &format!("kv:{key}")))
    }

    fn put_value(&self, key: &str, value: &[u8]) -> Result<(), StoreError> {
        self.store
            .put(plx_nuvio_store::Table::TorrentEngine, &format!("kv:{key}"), value)
            .map_err(store_err)
    }

    fn flush(&self) -> Result<(), StoreError> {
        // Every put above commits its own transaction; nothing is buffered.
        Ok(())
    }
}

const RECORD_V1: u8 = 1;
const RECORD_V6: u8 = 6;

/// `added_at` out of an encoded record (offset 21: version + info hash),
/// without decoding the whole record for a prune decision.
fn record_added_at(b: &[u8]) -> Option<u64> {
    b.get(21..29)?.try_into().ok().map(u64::from_le_bytes)
}

fn encode_record(r: &TorrentRecord) -> Vec<u8> {
    let mut b = Vec::with_capacity(64 + r.name.len() + r.files.len() * 48);
    b.push(RECORD_V6);
    b.extend_from_slice(&r.info_hash.0);
    b.extend_from_slice(&r.added_at.to_le_bytes());
    b.extend_from_slice(&r.piece_len.to_le_bytes());
    b.extend_from_slice(&r.pieces.to_le_bytes());
    put_str(&mut b, &r.name);
    put_len(&mut b, r.trackers.len());
    for t in &r.trackers {
        put_str(&mut b, t);
    }
    put_len(&mut b, r.files.len());
    for f in &r.files {
        put_len(&mut b, f.path.len());
        for c in &f.path {
            put_str(&mut b, c);
        }
        b.extend_from_slice(&f.len.to_le_bytes());
        b.push(u8::from(f.padding));
    }
    put_len(&mut b, r.resume.len());
    for x in &r.resume {
        b.extend_from_slice(&x.file.to_le_bytes());
        b.extend_from_slice(&x.offset.to_le_bytes());
        b.extend_from_slice(&x.at.to_le_bytes());
    }
    for field in [
        &r.details.title,
        &r.details.original_title,
        &r.details.poster_url,
        &r.details.description_url,
    ] {
        b.push(u8::from(field.is_some()));
        if let Some(value) = field {
            put_str(&mut b, value);
        }
    }
    put_str(&mut b, r.details.category.as_str());
    for x in &r.resume {
        b.push(
            u8::from(x.position_ms.is_some())
                | u8::from(x.duration_ms.is_some()) << 1
                | u8::from(x.container_duration_ms.is_some()) << 2,
        );
        for ms in [x.position_ms, x.duration_ms, x.container_duration_ms]
            .into_iter()
            .flatten()
        {
            b.extend_from_slice(&ms.to_le_bytes());
        }
    }
    put_len(&mut b, r.watched.len());
    for w in &r.watched {
        b.extend_from_slice(&w.file.to_le_bytes());
        b.extend_from_slice(&w.at.to_le_bytes());
    }
    b
}

fn decode_record(b: &[u8]) -> Option<TorrentRecord> {
    let mut d = Dec(b);
    let version = d.u8()?;
    if !(RECORD_V1..=RECORD_V6).contains(&version) {
        return None;
    }
    let info_hash = Id20::new(d.take(20)?.try_into().ok()?);
    let added_at = d.u64()?;
    let piece_len = d.u32()?;
    let pieces = d.u32()?;
    let name = d.str()?;
    let trackers = (0..d.len()?).map(|_| d.str()).collect::<Option<Vec<_>>>()?;
    let files = (0..d.len()?)
        .map(|_| {
            let path = (0..d.len()?).map(|_| d.str()).collect::<Option<Vec<_>>>()?;
            let len = d.u64()?;
            let padding = d.u8()? != 0;
            Some(StoredFile { path, len, padding })
        })
        .collect::<Option<Vec<_>>>()?;
    let resume = (0..d.len()?)
        .map(|_| {
            Some(Resume {
                file: d.u32()?,
                offset: d.u64()?,
                at: d.u64()?,
                ..Resume::default()
            })
        })
        .collect::<Option<Vec<Resume>>>()?;
    let mut details = if version >= 2 {
        let mut optional_string = || match d.u8()? {
            0 => Some(None),
            1 => Some(Some(d.str()?)),
            _ => None,
        };
        TorrentDetails {
            category: TorrentCategory::None,
            title: optional_string()?,
            original_title: optional_string()?,
            poster_url: optional_string()?,
            description_url: optional_string()?,
        }
    } else {
        TorrentDetails::default()
    };
    if version >= 3 {
        use std::str::FromStr;
        details.category = TorrentCategory::from_str(&d.str()?).ok()?;
    }
    let mut resume = resume;
    if version >= 4 {
        for x in &mut resume {
            let flags = d.u8()?;
            let known = if version >= 5 { 0b111 } else { 0b11 };
            if flags & !known != 0 {
                return None;
            }
            x.position_ms = if flags & 1 != 0 { Some(d.u64()?) } else { None };
            x.duration_ms = if flags & 2 != 0 { Some(d.u64()?) } else { None };
            x.container_duration_ms = if flags & 4 != 0 { Some(d.u64()?) } else { None };
        }
    }
    let watched = if version >= RECORD_V6 {
        (0..d.len()?)
            .map(|_| {
                Some(Watched {
                    file: d.u32()?,
                    at: d.u64()?,
                })
            })
            .collect::<Option<Vec<_>>>()?
    } else {
        Vec::new()
    };
    d.0.is_empty().then_some(TorrentRecord {
        info_hash,
        name,
        details,
        added_at,
        trackers,
        piece_len,
        pieces,
        files,
        resume,
        watched,
    })
}

fn put_len(b: &mut Vec<u8>, n: usize) {
    b.extend_from_slice(&u32::try_from(n).unwrap_or(u32::MAX).to_le_bytes());
}

fn put_str(b: &mut Vec<u8>, s: &str) {
    put_len(b, s.len());
    b.extend_from_slice(s.as_bytes());
}

struct Dec<'a>(&'a [u8]);

impl Dec<'_> {
    fn take(&mut self, n: usize) -> Option<&[u8]> {
        if self.0.len() < n {
            return None;
        }
        let (a, rest) = self.0.split_at(n);
        self.0 = rest;
        Some(a)
    }
    fn u8(&mut self) -> Option<u8> {
        self.take(1).map(|b| b[0])
    }
    fn u32(&mut self) -> Option<u32> {
        self.take(4)?.try_into().ok().map(u32::from_le_bytes)
    }
    fn u64(&mut self) -> Option<u64> {
        self.take(8)?.try_into().ok().map(u64::from_le_bytes)
    }
    fn len(&mut self) -> Option<usize> {
        let n = self.u32()? as usize;
        (n <= self.0.len()).then_some(n)
    }
    fn str(&mut self) -> Option<String> {
        let n = self.u32()? as usize;
        String::from_utf8(self.take(n)?.to_vec()).ok()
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

/// Start the engine and its loopback HTTP server. Payload lives in
/// seedpipe's RAM slab pool; durable records go through the MetaStore
/// (see the module doc). Idempotent: a second call while running answers true.
pub fn start_engine() -> bool {
    start_engine_with_config(tv_config())
}

/// Start with an explicit engine configuration: production always passes
/// [`tv_config`], while the loopback proof in the tests turns off discovery
/// and the listener so the test talks to one local seeder and nothing else.
fn start_engine_with_config(config: EngineConfig) -> bool {
    // Serialize builders: two concurrent starts must not build two engines
    // and leak the first runtime under a later STATE write.
    static START_GUARD: Mutex<()> = Mutex::new(());
    let _start_guard = START_GUARD.lock().unwrap_or_else(|e| e.into_inner());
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
    // Durable when the app store is installed (the television); seedpipe's
    // own in-memory MemStore otherwise (host tests), which still gives the
    // engine its persistent-mode behaviour (idle unload + reload) for the
    // process's lifetime. `restore` registers stored records unloaded;
    // `add_link` loads them on demand.
    let meta_store: Arc<dyn MetaStore> = match plx_nuvio_store::get_arc() {
        Some(store) => Arc::new(EngineStore { store }),
        None => {
            plx_base::eventlog::log(
                "torrentengine: no app store installed; torrent records kept in memory only",
            );
            Arc::new(MemStore::default())
        }
    };
    let started = runtime.block_on(async {
        let engine = Engine::start_with_store(config, meta_store).await;
        match engine.restore().await {
            Ok(0) => {}
            Ok(n) => plx_base::eventlog::log(&format!(
                "torrentengine: restored {n} stored torrents"
            )),
            Err(e) => plx_base::eventlog::log(&format!(
                "torrentengine: restore failed ({e}); starting cold"
            )),
        }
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
/// connection ramp. A warmed swarm stays warm for the process's lifetime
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
    let (runtime, engine, port) = running()?;
    let id = parse_id20(ih)?;
    let Some(handle) = engine.get(&id) else {
        if engine.is_resolving(&id) {
            return Some(0);
        }
        // Stored but unloaded (idle-unloaded since files were listed):
        // kick the load and report preparing, rather than failing the
        // resolve for a torrent that is one load away from ready.
        if matches!(engine.entry(&id), Some(seedpipe_engine::Entry::Stored(_))) {
            let engine = engine.clone();
            runtime.spawn(async move {
                let _ = engine.torrent(&id).await;
            });
            return Some(0);
        }
        return Some(-1);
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
fn start_prebuffer(ih: &str, idx: u32) {
    let Some(handle) = handle_for(ih) else { return };
    let Some(real) = real_file_index(&handle, idx) else { return };
    if let Err(e) = handle.prebuffer(FileIdx(real), 0, seedpipe_engine::DEFAULT_PREBUFFER_SECS) {
        plx_base::eventlog::log(&format!("torrentengine: prebuffer refused for {ih}: {e}"));
    }
}

/// Retire a torrent's live work without deleting its record: cancel its
/// prebuffer sessions (the only seedpipe pulling that can outlive the
/// player) on every file. Readers belong to the player and end with it;
/// what remains sleeps, disconnects its peers, and idle-unloads to the
/// stored record.
fn retire_handle(ih: &str) {
    let Some(handle) = handle_for(ih) else { return };
    for i in 0..handle.meta().files.len() {
        handle.cancel_prebuffer(FileIdx(i as u32));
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
    resolve_stream_with_season(magnet, ih, preferred_idx, None, None, timeout_ms)
}

/// `resolve_stream`, threading the wanted episode into the file pick:
/// `season`/`episode` name the episode in a season pack (the caller's `i64`
/// pair; negative values name nothing), so [`pick_file`] can choose that
/// episode's file instead of the largest. `(None, None)` — what the older
/// entries pass — is exactly the previous largest-file behaviour.
pub fn resolve_stream_with_season(
    magnet: &str,
    ih: &str,
    preferred_idx: Option<u32>,
    season: Option<i64>,
    episode: Option<i64>,
    timeout_ms: u64,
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
    resolve_open(ih, preferred_idx, season, episode, timeout_ms)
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

/// Tracks bytes served since the last reset. A seek closes the old range reader and opens a new
/// one, so a plain cumulative baseline would either keep counting the old reader or subtract bytes
/// a fresh reader never delivered. Keeping the last observed per-reader totals lets a reset mark
/// the old readers as excluded while new readers start from zero.
#[derive(Default)]
struct DeliveryTracker {
    last: std::collections::HashSet<u64>,
    excluded: std::collections::HashSet<u64>,
}

impl DeliveryTracker {
    fn reset(&mut self) {
        self.excluded = self.last.clone();
    }

    fn observe(&mut self, streams: &[(u64, u64)]) -> u64 {
        let mut delivered = 0u64;
        let mut current = std::collections::HashSet::with_capacity(streams.len());
        for &(id, served) in streams {
            current.insert(id);
            if !self.excluded.contains(&id) {
                delivered = delivered.saturating_add(served);
            }
        }
        self.last = current;
        let last = &self.last;
        self.excluded.retain(|id| last.contains(id));
        delivered
    }
}

fn delivery_tracker() -> &'static Mutex<DeliveryTracker> {
    static TRACKER: OnceLock<Mutex<DeliveryTracker>> = OnceLock::new();
    TRACKER.get_or_init(|| Mutex::new(DeliveryTracker::default()))
}

fn reset_session_download() {
    SESSION_DOWNLOAD_BASE.store(u64::MAX, std::sync::atomic::Ordering::Release);
    delivery_tracker().lock().unwrap_or_else(|e| e.into_inner()).reset();
}

/// Reset the torrent diagnostics counters (got/delivered) for a new playback or a seek.
pub fn reset_session_stats() {
    reset_session_download();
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
/// switch: `remember` retires only the previously active hash, and every
/// other open torrent keeps dialling — and its pool pieces stay charged —
/// through the next title's Preparing, competing for the same bandwidth
/// and RAM. Tracking here is advisory (the engine registry is the truth);
/// it exists so the play head can retire every other open torrent by hash
/// (cancel its prebuffers; the actor idle-unloads to its stored record).
/// One 40-byte entry per opened title,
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

/// Untrack every torrent except `keep` (case-insensitive), leaving only
/// `keep` tracked when it was open. Called at the head of the play resolve —
/// when this title's Preparing begins — so the previous title and every swarm
/// warmed while browsing stop competing before the new metadata wait, not
/// after it. The torrents are retired, not removed: seedpipe sleeps and
/// idle-unloads them back to their stored records (see `tv_config`), so they
/// hold no peers or pool charge while keeping metadata and saved peers for
/// the next use. `remember` retires the previously ACTIVE hash the same way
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
    // If the sweep retired the torrent `ACTIVE` still names, clear it now:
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
        retire_handle(&other);
        plx_base::eventlog::log(&format!(
            "torrentengine: released background torrent {} at play start (record kept)",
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
/// retry of the SAME hash and file (the caller skips starting a new prebuffer; the stream is
/// already open).
///
/// A season-pack file switch needs no explicit cleanup here: the URL names
/// the file index, so the next episode's reads open their own reader, the
/// previous file's prebuffer session leases out on its own, and the shared
/// pool evicts pieces nobody is reading. (With the C++ engine the
/// equivalent instinct — stopping the old stream or removing the torrent —
/// broke the handoff twice on the stable set; with seedpipe there is no
/// per-file stream object to stop in the first place.) A different hash
/// retires the previous torrent outright — untracked here, actor
/// idle-unloaded back to its stored record by the engine — before the new
/// title's prebuffer session starts.
fn remember(ih: &str, idx: u32) -> bool {
    let mut active = ACTIVE.lock().unwrap_or_else(|e| e.into_inner());
    let decision = switch_from(active.as_ref(), ih, idx);
    match decision {
        Switch::Retry => return true,
        Switch::Fresh => {}
        Switch::Torrent(previous) => {
            reset_session_download();
            untrack_open(&previous);
            retire_handle(&previous);
            plx_base::eventlog::log(&format!(
                "torrentengine: released previous torrent {} (record kept)",
                &previous[..previous.len().min(12)]
            ));
        }
        Switch::File(_) => {}
    }
    *active = Some(ActiveStream { hash: ih.to_string(), file_idx: idx });
    false
}

/// [`resolve_stream`] once the magnet is already open: wait for metadata (30 s bound by the
/// caller), pick the file, start its prebuffer session, then take its URL.
///
/// The URL is returned as soon as metadata is in: seedpipe's reads block per piece until pieces
/// verify, so waiting for a byte threshold before serving the URL only delays the probe and the
/// player, and a threshold below the torrent's piece size can never fire before a full piece
/// lands anyway. The prebuffer session opened here starts the scheduler pulling straight away
/// and keeps warming in the background while the probe and player open their readers.
fn resolve_open(
    ih: &str,
    preferred_idx: Option<u32>,
    season: Option<i64>,
    episode: Option<i64>,
    timeout_ms: u64,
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
    // peers and pool while the new file's prebuffer session pulls. A true
    // retry of the SAME hash and file must not tear its own stream down or
    // start a second prebuffer session.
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
                // One line per opened stream: the metadata/url split keeps a slow start on the
                // TV attributable to peer discovery or the caller's deadline.
                plx_base::eventlog::log(&format!(
                    "torrentengine: {} metadata {}ms ({} files, index {}) -> url {}ms -> resolve {}ms",
                    &ih[..ih.len().min(12)],
                    metadata_wait.as_millis(),
                    files.len(),
                    idx,
                    url_wait.as_millis(),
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
    let mut delivered_streams: Vec<(u64, u64)> = Vec::new();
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
        if is_active || out.piece_bytes == 0 {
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
            delivered_streams.push((stream.id.0, stream.served));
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
    out.session_delivered = delivery_tracker()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .observe(&delivered_streams);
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
    let hashes: Vec<String> = engine
        .entries()
        .iter()
        .map(|e| match e {
            seedpipe_engine::Entry::Active(h) => h.info_hash().as_string(),
            seedpipe_engine::Entry::Stored(rec) => rec.info_hash.as_string(),
        })
        .collect();
    for ih in hashes {
        remove(&ih);
    }
}

/// Set the download/upload ceilings (bytes/second); 0 == unlimited.
pub fn limits(down_bps: u64, up_bps: u64) {
    if let Some((_, engine, _)) = running() {
        engine.set_rate_limits(down_bps, up_bps);
    }
}

/// Stop the engine's background pulling when the player leaves: forget the
/// active hash and untrack every torrent, but keep their stored records.
///
/// Under the C++ engine this removed every torrent: libtorrent kept pulling
/// its window at any cap (even 64 KiB/s stuttered Home), and removal was
/// cheap because the `.resume` file survived. Seedpipe pulls only for a
/// reader or a prebuffer session, so retirement is enough now: with no
/// reader the torrent sleeps (peers disconnect), then the engine's idle
/// sweeper unloads it back to its durable record (`idle_unload` grace in
/// `tv_config`), freeing its pool charge while keeping metadata and saved
/// peers for the next play — including across a restart. Clearing
/// [`active_hash`] is what makes that safe: the shim's `cached_open_url`
/// drops a cached engine URL when its torrent is no longer active, so a
/// replay reloads from the record rather than opening a dead
/// `/stream/<id>` (the 404 retry loop).
pub fn stop_background() {
    if running().is_some() {
        reset_session_download();
        let tracked: Vec<String> = {
            let mut held = OPEN_TORRENTS.lock().unwrap_or_else(|e| e.into_inner());
            std::mem::take(&mut *held)
        };
        for ih in &tracked {
            retire_handle(ih);
        }
        add_errors().lock().unwrap_or_else(|e| e.into_inner()).clear();
        *ACTIVE.lock().unwrap_or_else(|e| e.into_inner()) = None;
        plx_base::eventlog::log("torrentengine: engine idle (player left; records kept)");
    }
}

/// Restore foreground (unlimited down, default up) at the head of
/// [`resolve_stream`] and from the app loop when the player page appears.
/// Leaving the player now retires the torrents (see [`stop_background`]), so
/// this is a defensive reset: a torrent opened from Home must never inherit a
/// limit set by anything else.
pub fn resume_foreground() {
    if running().is_some() {
        limits(0, DEFAULT_UPLOAD_BPS);
        plx_base::eventlog::log("torrentengine: foreground unlimited (playback)");
    }
}

#[cfg(test)]
mod budget_tests {
    use super::{pick_file, remember, switch_from, ActiveStream, EngineFile, Switch, ACTIVE};

    /// A seek resets the delivered counter: bytes served by readers that existed at the reset are
    /// not counted, and a reader opened afterwards starts from zero even when the old reader lingers.
    #[test]
    fn a_stats_reset_zeroes_old_delivery_and_starts_a_new_stream_at_zero() {
        let mut tracker = super::DeliveryTracker::default();
        assert_eq!(tracker.observe(&[(1, 50)]), 50, "premise: the live reader is counted");
        tracker.reset();
        assert_eq!(tracker.observe(&[(1, 80)]), 0, "the old reader's bytes after the reset are ignored");
        assert_eq!(tracker.observe(&[(1, 80), (2, 10)]), 10, "a new reader starts from zero");
        assert_eq!(tracker.observe(&[(2, 25)]), 25, "the old reader closing does not zero the new reader");
    }

    /// The facade owns one process-wide engine slot; tests that start it take this lock.
    static ENGINE_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    struct StopEngineOnDrop;
    impl Drop for StopEngineOnDrop {
        fn drop(&mut self) {
            super::stop_engine();
        }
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
        assert_eq!(
            cfg.idle_unload,
            Some(std::time::Duration::from_secs(60)),
            "idle torrents unload back to their records after a warm-length grace (kill actor, keep record)"
        );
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
        let _serial = ENGINE_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        assert!(super::start_engine(), "the engine refused to start");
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

    fn write_peer_frame(stream: &mut std::net::TcpStream, body: &[u8]) -> std::io::Result<()> {
        use std::io::Write;
        let len = u32::try_from(body.len()).unwrap_or(u32::MAX);
        stream.write_all(&len.to_be_bytes())?;
        stream.write_all(body)?;
        stream.flush()
    }

    fn read_peer_frame(stream: &mut std::net::TcpStream) -> Option<Vec<u8>> {
        use std::io::Read;
        let mut len = [0u8; 4];
        stream.read_exact(&mut len).ok()?;
        let len = u32::from_be_bytes(len) as usize;
        if len == 0 {
            return Some(Vec::new());
        }
        if len > 2 * 1024 * 1024 {
            return None;
        }
        let mut body = vec![0u8; len];
        stream.read_exact(&mut body).ok()?;
        Some(body)
    }

    fn bencode_int_after(buf: &[u8], key: &[u8]) -> Option<u32> {
        let at = buf.windows(key.len()).position(|w| w == key)?;
        let rest = &buf[at + key.len()..];
        let end = rest.iter().position(|&b| b == b'e')?;
        std::str::from_utf8(&rest[..end]).ok()?.parse().ok()
    }

    /// A minimal plaintext BitTorrent peer that serves one private-fixture info dictionary
    /// over ut_metadata and then answers piece requests from memory. It advertises only the
    /// extended capability; the facade's `Prefer` dials MSE first, sees this server hang up,
    /// and redials in plaintext as it does for a real plaintext-only peer.
    fn serve_loopback_peer(
        mut stream: std::net::TcpStream,
        info: std::sync::Arc<Vec<u8>>,
        payload: std::sync::Arc<Vec<u8>>,
        piece_len: u32,
        info_hash: [u8; 20],
    ) {
        use std::io::{Read, Write};
        let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(10)));
        let mut header = [0u8; 20];
        if stream.read_exact(&mut header).is_err() || header != *b"\x13BitTorrent protocol" {
            return;
        }
        let mut rest = [0u8; 48];
        if stream.read_exact(&mut rest).is_err() {
            return;
        }
        let mut response = Vec::with_capacity(68);
        response.push(19);
        response.extend_from_slice(b"BitTorrent protocol");
        response.extend_from_slice(&[0, 0, 0, 0, 0, 0x10, 0, 0]);
        response.extend_from_slice(&info_hash);
        response.extend_from_slice(b"-PL1000-loopseed0001");
        if stream.write_all(&response).is_err() {
            return;
        }
        // `PeerExtendedMessageIds` has no serde default on its fields, so both
        // `ut_metadata` and `ut_pex` must be present in the `m` dictionary.
        let hello = format!(
            "d1:md11:ut_metadatai1e6:ut_pexi2ee13:metadata_sizei{}e4:reqqi64ee",
            info.len()
        );
        let mut frame = vec![20, 0];
        frame.extend_from_slice(hello.as_bytes());
        if write_peer_frame(&mut stream, &frame).is_err() {
            return;
        }
        let pieces = payload.len().div_ceil(piece_len as usize);
        let mut bits = vec![0u8; pieces.div_ceil(8)];
        for i in 0..pieces {
            bits[i / 8] |= 0x80 >> (i % 8);
        }
        let mut bitfield = vec![5];
        bitfield.extend_from_slice(&bits);
        if write_peer_frame(&mut stream, &bitfield).is_err()
            || write_peer_frame(&mut stream, &[1]).is_err()
        {
            return;
        }
        // The engine's own ut_metadata extension id, learned from its handshake; 3 is
        // librqbit's `MY_EXTENDED_UT_METADATA` fallback.
        let mut peer_ut_metadata = 3u8;
        while let Some(body) = read_peer_frame(&mut stream) {
            let Some(&id) = body.first() else { continue };
            match id {
                20 if body.len() >= 2 => {
                    let ext = body[1];
                    let payload_bytes = &body[2..];
                    if ext == 0 {
                        if let Some(value) = bencode_int_after(payload_bytes, b"11:ut_metadatai") {
                            if let Ok(value) = u8::try_from(value) {
                                peer_ut_metadata = value;
                            }
                        }
                    } else if ext == 1
                        && bencode_int_after(payload_bytes, b"8:msg_typei") == Some(0)
                    {
                        let Some(piece) = bencode_int_after(payload_bytes, b"5:piecei") else {
                            continue;
                        };
                        let start = piece as usize * 16384;
                        let end = (start + 16384).min(info.len());
                        if start > end {
                            continue;
                        }
                        let header = format!(
                            "d8:msg_typei1e5:piecei{piece}e10:total_sizei{}ee",
                            info.len()
                        );
                        let mut out = vec![20, peer_ut_metadata];
                        out.extend_from_slice(header.as_bytes());
                        out.extend_from_slice(&info[start..end]);
                        if write_peer_frame(&mut stream, &out).is_err() {
                            return;
                        }
                    }
                }
                6 if body.len() >= 13 => {
                    let index = u32::from_be_bytes(body[1..5].try_into().unwrap()) as usize;
                    let begin = u32::from_be_bytes(body[5..9].try_into().unwrap()) as usize;
                    let length = u32::from_be_bytes(body[9..13].try_into().unwrap()) as usize;
                    let start = index.saturating_mul(piece_len as usize).saturating_add(begin);
                    let Some(end) = start.checked_add(length) else { continue };
                    if end > payload.len() {
                        continue;
                    }
                    let mut out = Vec::with_capacity(9 + length);
                    out.push(7);
                    out.extend_from_slice(&body[1..9]);
                    out.extend_from_slice(&payload[start..end]);
                    if write_peer_frame(&mut stream, &out).is_err() {
                        return;
                    }
                }
                _ => {}
            }
        }
    }

    /// **The payload-through-facade loopback proof.** A local HTTP tracker answers the
    /// magnet and names a local raw peer; the peer serves the private fixture's metadata
    /// and piece bytes; `start_engine` / `resolve_stream` are the production facade calls;
    /// the returned loopback HTTP URL is fetched and compared byte-for-byte with the
    /// fixture payload. Discovery and the peer listener are off, and the torrent is private,
    /// so no public network is touched.
    #[test]
    fn a_loopback_peer_serves_payload_through_the_facade() {
        use std::io::{Read, Write};
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;
        let _serial = ENGINE_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let payload: Vec<u8> = (0usize..96 * 1024)
            .map(|i| (i.wrapping_mul(31).wrapping_add(i >> 8) & 0xff) as u8)
            .collect();
        let piece_len = 32 * 1024u32;
        let mut hashes = Vec::new();
        for chunk in payload.chunks(piece_len as usize) {
            hashes.extend_from_slice(&plx_base::sha1::sha1(chunk));
        }
        let mut info = Vec::new();
        let mut head = format!(
            "d6:lengthi{}e4:name11:fixture.bin12:piece lengthi{}e6:pieces{}:",
            payload.len(),
            piece_len,
            hashes.len()
        )
        .into_bytes();
        info.append(&mut head);
        info.extend_from_slice(&hashes);
        info.extend_from_slice(b"7:privatei1ee");
        let digest = plx_base::sha1::sha1(&info);
        let info_hash = digest;
        let ih: String = digest.iter().map(|b| format!("{b:02x}")).collect();
        let info = Arc::new(info);
        let payload = Arc::new(payload);

        let seeder_listener = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("seeder bind");
        let seeder_port = seeder_listener.local_addr().unwrap().port();
        let tracker_listener = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("tracker bind");
        let tracker_port = tracker_listener.local_addr().unwrap().port();
        let stop = Arc::new(AtomicBool::new(false));

        let seeder_stop = Arc::clone(&stop);
        let seeder_info = Arc::clone(&info);
        let seeder_payload = Arc::clone(&payload);
        let seeder_thread = std::thread::spawn(move || {
            let _ = seeder_listener.set_nonblocking(true);
            while !seeder_stop.load(Ordering::Relaxed) {
                match seeder_listener.accept() {
                    Ok((stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let info = Arc::clone(&seeder_info);
                        let payload = Arc::clone(&seeder_payload);
                        std::thread::spawn(move || {
                            serve_loopback_peer(stream, info, payload, piece_len, info_hash)
                        });
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(std::time::Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        let tracker_stop = Arc::clone(&stop);
        let tracker_thread = std::thread::spawn(move || {
            let _ = tracker_listener.set_nonblocking(true);
            let mut body = b"d8:intervali1800e5:peers6:".to_vec();
            body.extend_from_slice(&[127, 0, 0, 1]);
            body.extend_from_slice(&seeder_port.to_be_bytes());
            body.push(b'e');
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            while !tracker_stop.load(Ordering::Relaxed) {
                match tracker_listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(2)));
                        let mut req = [0u8; 2048];
                        let _ = stream.read(&mut req);
                        let _ = stream.write_all(response.as_bytes());
                        let _ = stream.write_all(&body);
                        let _ = stream.flush();
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(std::time::Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        let _stop_engine = StopEngineOnDrop;
        let mut cfg = super::tv_config();
        cfg.dht = false;
        cfg.public_trackers = false;
        cfg.listen = None;
        cfg.upnp = false;
        cfg.natpmp = false;
        cfg.lsd = false;
        assert!(super::start_engine_with_config(cfg), "the loopback engine refused to start");

        let magnet = format!(
            "magnet:?xt=urn:btih:{ih}&dn=fixture&tr=http%3A%2F%2F127.0.0.1%3A{tracker_port}%2Fannounce"
        );
        let url = super::resolve_stream(&magnet, &ih, None, 20_000)
            .expect("the facade must resolve the loopback torrent");
        let rest = url.strip_prefix("http://").expect("loopback URL");
        let (authority, path) = rest.split_once('/').expect("URL path");
        let mut stream = std::net::TcpStream::connect(authority).expect("connect stream route");
        let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(20)));
        let request = format!(
            "GET /{path} HTTP/1.1\r\nHost: {authority}\r\nConnection: close\r\n\r\n"
        );
        stream.write_all(request.as_bytes()).expect("write stream request");
        let mut response = Vec::new();
        stream.read_to_end(&mut response).expect("read stream response");
        let split = response
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .expect("HTTP response header terminator");
        let head = String::from_utf8_lossy(&response[..split]);
        assert!(head.starts_with("HTTP/1.1 200"), "stream status: {head}");
        let body = &response[split + 4..];
        assert_eq!(body.len(), payload.len(), "payload length through the HTTP facade");
        assert_eq!(body, &payload[..], "payload bytes through the HTTP facade");

        let stats = super::stats().expect("stats while the engine is running");
        assert!(stats.downloaded >= payload.len() as u64, "the engine downloaded the payload: {stats:?}");

        super::remove_all();
        stop.store(true, Ordering::Relaxed);
        let _ = tracker_thread.join();
        let _ = seeder_thread.join();
    }

    /// The MetaStore round-trips a record + info dict through the one
    /// store's torrent table, updates in place, and forgets on remove.
    #[test]
    fn the_engine_store_roundtrips_a_record() {
        use seedpipe_engine::{Id20, MetaStore as _, Resume, StoredFile, Watched};
        let dir = std::env::temp_dir().join(format!(
            "torrentengine-store-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let store = plx_nuvio_store::Store::open_at(&dir.join("nuvio.redb")).expect("open store");
        let engine_store = super::EngineStore { store };
        let rec = seedpipe_engine::TorrentRecord {
            info_hash: Id20::new([7u8; 20]),
            name: "Movie".into(),
            details: seedpipe_engine::TorrentDetails {
                category: seedpipe_engine::TorrentCategory::Movie,
                title: Some("Title".into()),
                original_title: Some("Orig".into()),
                poster_url: Some("http://x/p.jpg".into()),
                description_url: None,
            },
            added_at: 42,
            trackers: vec!["udp://t:6969".into()],
            piece_len: 262_144,
            pieces: 3,
            files: vec![StoredFile {
                path: vec!["Movie".into(), "f.mkv".into()],
                len: 99,
                padding: false,
            }],
            resume: vec![Resume {
                file: 0,
                offset: 5,
                at: 9,
                position_ms: Some(1_000),
                duration_ms: Some(6_000),
                container_duration_ms: Some(0),
            }],
            watched: vec![Watched { file: 1, at: 10 }],
        };
        engine_store.save_meta(&rec, b"info-bytes").expect("save_meta");
        assert_eq!(
            engine_store.load_info(&rec.info_hash).expect("load_info").as_deref(),
            Some(b"info-bytes".as_slice())
        );
        let restored = engine_store.load_all().expect("load_all");
        assert_eq!(restored.torrents, vec![rec.clone()]);
        assert_eq!(restored.skipped, 0);

        let mut updated = rec.clone();
        updated.name = "Renamed".into();
        engine_store.save_record(&updated).expect("save_record");
        assert_eq!(
            engine_store.load_all().expect("load_all").torrents[0].name,
            "Renamed"
        );

        engine_store.put_value("k", b"v").expect("put_value");
        assert_eq!(
            engine_store.get_value("k").expect("get_value").as_deref(),
            Some(b"v".as_slice())
        );

        // Pruning keeps the newest `keep` records by added_at.
        let mut older = rec.clone();
        older.info_hash = Id20::new([8u8; 20]);
        older.added_at = 1;
        engine_store.save_meta(&older, b"old-info").expect("save older");
        engine_store.prune_to(1);
        let kept = engine_store.load_all().expect("load_all after prune");
        assert_eq!(kept.torrents.len(), 1);
        assert_eq!(kept.torrents[0].info_hash, rec.info_hash, "newest record survives");
        assert!(
            engine_store.load_info(&older.info_hash).expect("load_info").is_none(),
            "pruned record's info goes with it"
        );

        engine_store.remove(&rec.info_hash).expect("remove");
        assert!(engine_store.load_all().expect("load_all").torrents.is_empty());
        assert!(engine_store.load_info(&rec.info_hash).expect("load_info").is_none());

        // Update-only save must not resurrect a removed record.
        engine_store.save_record(&updated).expect("save after remove");
        assert!(
            engine_store.load_all().expect("load_all").torrents.is_empty(),
            "save_record after remove does not resurrect"
        );

        // A corrupt stored row is skipped and counted, never trusted.
        engine_store
            .store
            .put(
                plx_nuvio_store::Table::TorrentEngine,
                "rec:0000000000000000000000000000000000000000",
                b"garbage",
            )
            .expect("put garbage");
        let after_garbage = engine_store.load_all().expect("load_all");
        assert_eq!(after_garbage.skipped, 1);
        assert!(after_garbage.torrents.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }


    /// Golden bytes for every upstream record version (1..=6), generated
    /// from upstream persist-redb's published layout (encode in
    /// seedpipe's `modules/persist-redb`): our decoder must read what
    /// upstream writes, per version, and reject truncation.
    #[test]
    fn decode_record_reads_upstream_golden_versions() {
        fn bytes(hex: &str) -> Vec<u8> {
            (0..hex.len())
                .step_by(2)
                .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).expect("hex"))
                .collect()
        }
        fn base() -> seedpipe_engine::TorrentRecord {
            seedpipe_engine::TorrentRecord {
                info_hash: seedpipe_engine::Id20::new([7u8; 20]),
                name: "Movie".into(),
                details: Default::default(),
                added_at: 42,
                trackers: vec!["udp://t:6969".into()],
                piece_len: 262_144,
                pieces: 3,
                files: vec![seedpipe_engine::StoredFile {
                    path: vec!["Movie".into(), "f.mkv".into()],
                    len: 99,
                    padding: false,
                }],
                resume: vec![seedpipe_engine::Resume {
                    file: 0,
                    offset: 5,
                    at: 9,
                    position_ms: None,
                    duration_ms: None,
                    container_duration_ms: None,
                }],
                watched: Vec::new(),
            }
        }
        let v1 = "0107070707070707070707070707070707070707072a000000000000000000040003000000050000004d6f766965010000000c0000007564703a2f2f743a363936390100000002000000050000004d6f76696505000000662e6d6b76630000000000000000010000000000000005000000000000000900000000000000";
        assert_eq!(super::decode_record(&bytes(v1)), Some(base()));

        let v2 = "0207070707070707070707070707070707070707072a000000000000000000040003000000050000004d6f766965010000000c0000007564703a2f2f743a363936390100000002000000050000004d6f76696505000000662e6d6b7663000000000000000001000000000000000500000000000000090000000000000001050000005469746c65000000";
        let mut want = base();
        want.details.title = Some("Title".into());
        assert_eq!(super::decode_record(&bytes(v2)), Some(want));

        let v3 = "0307070707070707070707070707070707070707072a000000000000000000040003000000050000004d6f766965010000000c0000007564703a2f2f743a363936390100000002000000050000004d6f76696505000000662e6d6b7663000000000000000001000000000000000500000000000000090000000000000000000000050000006d6f766965";
        let mut want = base();
        want.details.category = seedpipe_engine::TorrentCategory::Movie;
        assert_eq!(super::decode_record(&bytes(v3)), Some(want));

        let v4 = "0407070707070707070707070707070707070707072a000000000000000000040003000000050000004d6f766965010000000c0000007564703a2f2f743a363936390100000002000000050000004d6f76696505000000662e6d6b7663000000000000000001000000000000000500000000000000090000000000000000000000040000006e6f6e6501e803000000000000";
        let mut want = base();
        want.resume[0].position_ms = Some(1_000);
        assert_eq!(super::decode_record(&bytes(v4)), Some(want));

        let v5 = "0507070707070707070707070707070707070707072a000000000000000000040003000000050000004d6f766965010000000c0000007564703a2f2f743a363936390100000002000000050000004d6f76696505000000662e6d6b7663000000000000000001000000000000000500000000000000090000000000000000000000040000006e6f6e65047017000000000000";
        let mut want = base();
        want.resume[0].container_duration_ms = Some(6_000);
        assert_eq!(super::decode_record(&bytes(v5)), Some(want));

        let v6 = "0607070707070707070707070707070707070707072a000000000000000000040003000000050000004d6f766965010000000c0000007564703a2f2f743a363936390100000002000000050000004d6f76696505000000662e6d6b7663000000000000000001000000000000000500000000000000090000000000000000000000040000006e6f6e6507e8030000000000007017000000000000000000000000000001000000010000000a00000000000000";
        let mut want = base();
        want.resume[0].position_ms = Some(1_000);
        want.resume[0].duration_ms = Some(6_000);
        want.resume[0].container_duration_ms = Some(0);
        want.watched = vec![seedpipe_engine::Watched { file: 1, at: 10 }];
        assert_eq!(super::decode_record(&bytes(v6)), Some(want));

        assert!(
            super::decode_record(&bytes(v6)[..10]).is_none(),
            "truncated record decodes to None, never a partial trust"
        );
    }

    /// End-to-end through a real engine on our store: add a torrent, watch
    /// it idle-unload back to its stored record, reload it, shut down,
    /// then a fresh engine over the same file restores it unloaded and
    /// loads it again by info hash.
    #[test]
    fn a_stored_torrent_unloads_reloads_and_restores() {
        use seedpipe_engine::{AddOptions, Engine, EngineConfig, Entry, Meta, MetaStore as _};
        let payload = vec![7u8; 16_384];
        let digest = plx_base::sha1::sha1(&payload);
        let mut info = Vec::new();
        info.extend_from_slice(b"d6:lengthi16384e12:piece lengthi16384e4:name4:test6:pieces20:");
        info.extend_from_slice(&digest);
        info.extend_from_slice(b"e");
        let mut torrent = Vec::new();
        torrent.extend_from_slice(b"d4:info");
        torrent.extend_from_slice(&info);
        torrent.extend_from_slice(b"e");
        let meta = Meta::from_torrent(&torrent).expect("meta");
        let ih = meta.info_hash;

        let dir = std::env::temp_dir().join(format!(
            "torrentengine-restore-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let store_path = dir.join("nuvio.redb");
        let cfg = || EngineConfig {
            cache_bytes: 1 << 20,
            hash_threads: Some(1),
            dht: false,
            listen: None,
            upnp: false,
            natpmp: false,
            lsd: false,
            idle_unload: Some(std::time::Duration::from_secs(1)),
            sleep_after: std::time::Duration::from_millis(50),
            ..EngineConfig::default()
        };

        {
            let store = plx_nuvio_store::Store::open_at(&store_path).expect("open store");
            let check_store = store.clone();
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .expect("runtime");
            runtime.block_on(async {
                let engine = Engine::start_with_store(
                    cfg(),
                    std::sync::Arc::new(super::EngineStore { store }),
                )
                .await;
                // The add_link path registers the durable record; the direct
                // add(meta) API deliberately bypasses persistence upstream.
                let bytes = torrent.clone();
                engine
                    .add_link(&seedpipe_engine::Link::Torrent(bytes), AddOptions::default())
                    .await
                    .expect("add_link");
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
                loop {
                    if matches!(engine.entry(&ih), Some(Entry::Stored(_))) {
                        break;
                    }
                    assert!(
                        std::time::Instant::now() < deadline,
                        "torrent never idle-unloaded; persisted={:?} stored={} entry={:?}",
                        engine.persisted(&ih),
                        super::EngineStore { store: check_store.clone() }
                            .load_all()
                            .map(|r| r.torrents.len())
                            .unwrap_or(999),
                        match engine.entry(&ih) {
                            Some(Entry::Active(h)) => format!(
                                "active asleep={} streams={} failure={:?}",
                                h.status().asleep,
                                h.status().streams.len(),
                                h.failure()
                            ),
                            Some(Entry::Stored(_)) => "stored".into(),
                            None => "none".into(),
                        }
                    );
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                }
                let handle = engine.torrent(&ih).await.expect("reload after unload");
                assert_eq!(handle.meta().name, "test");
                engine.shutdown().await;
            });
        }

        {
            let store = plx_nuvio_store::Store::open_at(&store_path).expect("reopen store");
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .expect("runtime");
            runtime.block_on(async {
                let engine = Engine::start_with_store(
                    cfg(),
                    std::sync::Arc::new(super::EngineStore { store }),
                )
                .await;
                assert_eq!(engine.restore().await.expect("restore"), 1);
                assert!(matches!(engine.entry(&ih), Some(Entry::Stored(_))));
                let handle = engine.torrent(&ih).await.expect("load restored");
                assert_eq!(handle.meta().name, "test");
                engine.shutdown().await;
            });
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

}
