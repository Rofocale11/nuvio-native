//! NuvioNative's one durable store: a single `redb` file in the shim's data directory.
//!
//! Every record the fork owns lives here, and the upstream persistence layers reach the same
//! file through the in-process storage backend in `plx_os::storage::redb_backend`. There is no
//! second database and no DB8 record on the Nuvio path.
//!
//! This crate deliberately knows no application schema: a value is an opaque byte string. The
//! owner of a table decides its encoding, just as the owner of a DB8 object used to. All IO is
//! explicit — callers run it on a worker, never in a machine's `step`.

use plx_base::eventlog::log;
use plx_base::paths;
use redb::{Database, ReadableDatabase, ReadableTable, TableDefinition};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// TV-side profile PIN verifiers. Nuvio's public API has no PIN verification call, so a profile
/// is locked on this TV only when the viewer created a verifier here.
pub mod pins;
/// Local first-seen `addedAt` timestamps for addon content.
pub mod added_at;

/// the Nuvio half of Settings ▸ Privacy & data's "Delete all local data".
/// Upstream's sweep cannot see this file, so without this module an erase signed out but left
/// the watch state, addon config, key table and caches on the television.
pub mod erase;

/// the single store's soft budget (50 MiB). It is enforced by compacting at boot (redb's
/// copy-on-write pages are not live data) and by removing expired and then cheapest TTL cache
/// rows only while the live stored bytes exceed the budget — NEVER by truncating a live redb
/// file, which would destroy the durable records in it. If the non-cache rows alone exceed this,
/// the store is logged and left intact; no account data is sacrificed to hit a round number.
pub const BUDGET_BYTES: u64 = 50 * 1024 * 1024;

/// Boot compaction is skipped unless it can plausibly reclaim something: the
/// file was over budget (and was compacted before any shedding), this session
/// freed rows, or redb reports at least this much wasted space — at least a
/// quarter of the file — left by a previous session's deletions. The 1 MiB
/// floor keeps ordinary page slack in a small file from triggering a rewrite
/// on every launch; the ratio keeps "mostly live" files out even when they
/// are large.
const COMPACT_MIN_WASTED_BYTES: u64 = 1024 * 1024;

/// How many over-budget `cache_put`s may arrive between two full budget
/// enforcements. One put is one meta/enrich/catalog/subtitle insert, so 128
/// is one heavy browsing burst: a full purge+shed scan costs four table
/// scans and only returns pages for reuse (deletions never shrink the file;
/// boot compaction does), so rescanning per put once over budget bought
/// nothing. The bound this sets: newly expired rows are invisible to
/// `cache_get` either way and are shed at the next scan, at most 127
/// over-budget puts later.
const ENFORCE_PUT_INTERVAL: u64 = 128;

/// The TTL-enveloped tables. `ImdbTmdb` is deliberately absent: its rows never expire and are
/// expensive to rebuild, so they are durable data, not cache.
const CACHE_TABLES: [Table; 6] = [
    Table::MetaCache,
    Table::EnrichCache,
    Table::SubtitleCache,
    Table::CatalogCache,
    Table::TrailerCache,
    Table::CollectionCache,
];

/// The one file name. Kept here so boot, the shim and the in-process backend cannot disagree.
pub const FILE_NAME: &str = "nuvio.redb";

pub const HELPER_OBJECTS: TableDefinition<&str, &[u8]> = TableDefinition::new("helper_objects");
pub const HELPER_KEYS: TableDefinition<&str, &[u8]> = TableDefinition::new("helper_keys");
pub const LOCAL_SETTINGS: TableDefinition<&str, &[u8]> = TableDefinition::new("local_settings");
pub const WATCH: TableDefinition<&str, &[u8]> = TableDefinition::new("watch");
pub const KEYS: TableDefinition<&str, &[u8]> = TableDefinition::new("keys");
pub const ACCOUNT_SESSION: TableDefinition<&str, &[u8]> = TableDefinition::new("account_session");
pub const INSTALL_PREFS: TableDefinition<&str, &[u8]> = TableDefinition::new("install_prefs");
/// PBKDF2 verifiers for TV-side profile locks, keyed by profile slot ("profile-N").
pub const PROFILE_PINS: TableDefinition<&str, &[u8]> = TableDefinition::new("profile_pins");
// TMDB enrichment answers are durable app records, so they live in this one file
// beside the key table and watch state — never in a second JSONL cache beside it.
pub const META_CACHE: TableDefinition<&str, &[u8]> = TableDefinition::new("meta_cache");
pub const ENRICH_CACHE: TableDefinition<&str, &[u8]> = TableDefinition::new("enrich_cache");
// the IMDb -> TMDB id mapping never goes stale, so it is kept as a plain 8-byte
// big-endian u64 with NO TTL envelope (unlike `cache_put`). A `/find` answer is paid for once per
// title, not once per 15-minute cache window.
pub const IMDB_TMDB: TableDefinition<&str, &[u8]> = TableDefinition::new("imdb_tmdb");
// subtitle CANDIDATE lists (not the files, and never a provider fault) are a
// bounded, expiring cache in the one store, so a reopen of a title does not re-ask every addon.
pub const SUBTITLE_CACHE: TableDefinition<&str, &[u8]> = TableDefinition::new("subtitle_cache");
// catalog first pages are durable for one 15-minute window so a TV relaunch with
// an unchanged addon set does not re-fetch every Home shelf. Faults are never written here.
pub const CATALOG_CACHE: TableDefinition<&str, &[u8]> = TableDefinition::new("catalog_cache");
// Trailer resolution memory (age-gate blocked ids, title-search answers, per-tile
// substitutes) is a bounded TTL cache in the one store, so a restart does not re-pay
// the gated walk for every title again. The pmsshim trailer state owns the encoding.
pub const TRAILER_CACHE: TableDefinition<&str, &[u8]> = TableDefinition::new("trailer_cache");
/// Local first-seen timestamps for addon content; durable, not a cache.
pub const ADDED_AT: TableDefinition<&str, &[u8]> = TableDefinition::new("added_at");
/// Pending account-watch pushes that failed their immediate RPC and await a later drain,
/// one row per (family, profile, key) — the typed encoding is the shim watch store's, this
/// crate only holds the opaque bytes like every other table.
pub const WATCH_OUTBOX: TableDefinition<&str, &[u8]> = TableDefinition::new("watch_outbox");
/// Seedpipe torrent records + info dictionaries for `Engine::restore`, one row per
/// info hash (plus `kv:` values); the typed encoding is the torrent facade's, this
/// crate only holds the opaque bytes like every other table. Durable, not a cache:
/// rows survive until the facade removes the torrent.
pub const TORRENT_ENGINE: TableDefinition<&str, &[u8]> = TableDefinition::new("torrent_engine");
/// Per-profile Nuvio collections documents (deflated envelopes owned by `shim_collections`).
/// Durable user content, never a cache: profile deletion removes its row and budget shedding
/// never touches it.
pub const NUVIO_COLLECTIONS: TableDefinition<&str, &[u8]> = TableDefinition::new("nuvio_collections");
/// Nuvio collections folder-page answers, stale-while-revalidate like catalog pages and never a
/// provider fault. Owned by `shim_collections`.
pub const COLLECTION_CACHE: TableDefinition<&str, &[u8]> = TableDefinition::new("collection_cache");

/// The tables of the single file. A new feature that needs durable state adds one here rather
/// than a second file or a new DB8 kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Table {
    /// The in-process storage backend's DB8-shaped objects (session, consent, addons).
    HelperObjects,
    /// Keymanager key material used by that backend's credential envelopes.
    HelperKeys,
    LocalSettings,
    Watch,
    /// Failed account-watch pushes awaiting redelivery (see `WATCH_OUTBOX`).
    WatchOutbox,
    Keys,
    AccountSession,
    InstallPrefs,
    /// TV-side PIN verifiers, one per profile slot.
    ProfilePins,
    /// Local first-seen Unix seconds for addon content, keyed by stable title identity.
    AddedAt,
    MetaCache,
    EnrichCache,
    /// permanent IMDb -> TMDB id mapping (plain BE u64, no TTL envelope).
    ImdbTmdb,
    /// TTL-enveloped subtitle candidates, shed like the other cache rows.
    SubtitleCache,
    /// TTL-enveloped catalog pages; cleared when the addon set changes.
    CatalogCache,
    /// TTL-enveloped trailer resolution memory (blocked ids, search answers, substitutes).
    TrailerCache,
    /// Seedpipe `MetaStore` rows (records, info dicts, values) for torrent restore.
    TorrentEngine,
    /// Per-profile Nuvio collections documents, keyed by profile slot.
    NuvioCollections,
    /// TTL-enveloped Nuvio collections folder pages; a provider fault is never stored.
    CollectionCache,
}

/// the TTL-aware metadata caches. `cache_get` returns `None` on a miss or an
/// expired row, so callers never parse a stale envelope.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NuvioCache {
    Meta,
    Enrich,
    /// subtitle candidates; an empty answer gets a much shorter TTL than rows.
    Subtitles,
    /// catalog pages; one 15-minute window, never a provider fault.
    Catalogs,
    /// trailer resolution memory; each row carries its own TTL (blocked 6 h,
    /// search 30 min, substitutes 30 days), shed under budget like the others.
    Trailers,
    /// collections folder source pages; one 15-minute window, never a provider fault.
    CollectionPages,
}

impl Table {
    fn def(self) -> TableDefinition<'static, &'static str, &'static [u8]> {
        match self {
            Self::HelperObjects => HELPER_OBJECTS,
            Self::HelperKeys => HELPER_KEYS,
            Self::LocalSettings => LOCAL_SETTINGS,
            Self::Watch => WATCH,
            Self::WatchOutbox => WATCH_OUTBOX,
            Self::Keys => KEYS,
            Self::AccountSession => ACCOUNT_SESSION,
            Self::InstallPrefs => INSTALL_PREFS,
            Self::ProfilePins => PROFILE_PINS,
            Self::AddedAt => ADDED_AT,
            Self::MetaCache => META_CACHE,
            Self::EnrichCache => ENRICH_CACHE,
            Self::ImdbTmdb => IMDB_TMDB,
            Self::SubtitleCache => SUBTITLE_CACHE,
            Self::CatalogCache => CATALOG_CACHE,
            Self::TrailerCache => TRAILER_CACHE,
            Self::TorrentEngine => TORRENT_ENGINE,
            Self::NuvioCollections => NUVIO_COLLECTIONS,
            Self::CollectionCache => COLLECTION_CACHE,
        }
    }
}

/// A handle on the one file. `redb`'s database is `Sync`; every caller opens its own read or
/// write transaction, so no application lock is needed around it.
pub struct Store {
    db: Database,
    path: PathBuf,
    budget: u64,
    // First-seen `addedAt` values memoized in memory, keyed by the same stable
    // title identity as the `added_at` table. The values are immutable once
    // written, so a hit here must never pay a redb read: the shim asks per hub
    // row and per sort comparison. The memo lives on the `Store` (not a global)
    // so a reopened store starts cold and re-reads redb, and a different file
    // can never be answered from another file's memo. `added_at_write`
    // serializes first sightings only: it is held across the one redb
    // get/put for a new key so concurrent first sightings write at most once
    // and the memo can never diverge from the durable row, while memo hits
    // take only `added_at_memo` briefly and never wait on that IO (see
    // `added_at::first_seen`).
    pub(crate) added_at_memo: Mutex<HashMap<String, u64>>,
    pub(crate) added_at_write: Mutex<()>,
    // Budget-enforcement throttle, instance-scoped like the `addedAt` memo
    // above: it describes this handle's scans against this handle's file, so
    // a reopened store must start unthrottled against its own file.
    enforce: Mutex<EnforceState>,
}

/// Throttle state for [`Store::enforce_budget`]. `puts_since_run` counts only
/// puts that arrived while the file was already over budget; `running`
/// claims the one in-flight scan so concurrent puts skip instead of each
/// launching their own full scan.
#[derive(Default)]
struct EnforceState {
    puts_since_run: u64,
    runs: u64,
    running: bool,
    last_freed: usize,
}

impl Store {
    pub fn open_at(path: &Path) -> Result<Arc<Self>, String> {
        Self::open_at_with_budget(path, BUDGET_BYTES)
    }

    fn open_at_with_budget(path: &Path, budget: u64) -> Result<Arc<Self>, String> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| format!("cannot create store dir: {e}"))?;
        }
        let db = Database::create(path).map_err(|e| format!("cannot open {}: {e}", path.display()))?;
        Ok(Arc::new(Self {
            db,
            path: path.to_path_buf(),
            budget,
            added_at_memo: Mutex::new(HashMap::new()),
            added_at_write: Mutex::new(()),
            enforce: Mutex::new(EnforceState::default()),
        }))
    }

    /// The shipping path: the shim's data directory under the fork's data root. Maintenance is
    /// best effort — a TV with a full or read-only data directory must still boot — so its
    /// failure is logged, not propagated.
    pub fn open() -> Result<Arc<Self>, String> {
        let path = paths::nuvio_store_path();
        let maintained = if path.is_file() { Some(maintain(&path)) } else { None };
        match maintained {
            Some(Ok(report)) => log(&format!(
                "nuvio: store maintenance {:.1} -> {:.1} MiB (expired {}, shed {}, compacted {})",
                report.before as f64 / (1024.0 * 1024.0),
                report.after as f64 / (1024.0 * 1024.0),
                report.expired, report.shed, report.compacted,
            )),
            Some(Err(error)) => log(&format!("nuvio: store maintenance skipped: {error}")),
            None => (),
        }
        Self::open_at(&path)
    }

    /// Keep the file's live cache footprint under budget while the app is running. redb reuses
    /// freed pages, so removing rows here stops growth; only the boot pass can return the pages.
    ///
    /// A full purge+shed is a scan of every cache table, and deletions do not
    /// shrink the file — so once over budget, an unthrottled per-put scan
    /// would repeat forever even when the previous scan shed nothing. The
    /// first over-budget put scans at once; later scans wait for
    /// [`ENFORCE_PUT_INTERVAL`] further over-budget puts. Puts arriving
    /// during a scan skip it (a scan is already claimed) instead of queueing
    /// their own.
    fn enforce_budget(&self) {
        let Ok(len) = std::fs::metadata(&self.path).map(|m| m.len()) else { return };
        if len <= self.budget { return; }
        {
            let mut st = self.enforce.lock().unwrap_or_else(|e| e.into_inner());
            st.puts_since_run = st.puts_since_run.saturating_add(1);
            if st.running { return; }
            if st.runs > 0 && st.puts_since_run < ENFORCE_PUT_INTERVAL { return; }
            st.running = true;
            st.runs += 1;
            st.puts_since_run = 0;
        }
        let expired = purge_expired(&self.db);
        // Budget all live stored bytes (durable + cache), not the redb file length: a
        // copy-on-write file legitimately grows past the budget with free pages during a
        // session, while durable rows still count toward the same 50 MiB live budget.
        let live = live_bytes(&self.db)
            .unwrap_or_else(|| cache_rows(&self.db).iter().map(|row| row.3 as u64).sum());
        let shed = if live > self.budget { shed_oldest(&self.db, self.budget, live) } else { 0 };
        {
            let mut st = self.enforce.lock().unwrap_or_else(|e| e.into_inner());
            st.running = false;
            st.last_freed = expired + shed;
        }
        if expired + shed > 0 {
            log(&format!("nuvio: store over budget ({len} bytes), purged {expired} expired and shed {shed} cache rows"));
        }
    }

    /// Full budget enforcements this handle has run; tests pin the throttle.
    #[cfg(test)]
    fn enforce_runs(&self) -> u64 {
        self.enforce.lock().unwrap_or_else(|e| e.into_inner()).runs
    }

    /// read a cached value that has not passed its TTL. The envelope is an
    /// 8-byte big-endian expiry (Unix millis) followed by the owner's opaque bytes.
    pub fn cache_get(&self, kind: NuvioCache, key: &str) -> Option<Vec<u8>> {
        let table = match kind {
            NuvioCache::Meta => Table::MetaCache,
            NuvioCache::Enrich => Table::EnrichCache,
            NuvioCache::Subtitles => Table::SubtitleCache,
            NuvioCache::Catalogs => Table::CatalogCache,
            NuvioCache::Trailers => Table::TrailerCache,
            NuvioCache::CollectionPages => Table::CollectionCache,
        };
        let bytes = self.get(table, key)?;
        let (expiry, value) = bytes.split_at_checked(8)?;
        let expiry = u64::from_be_bytes(expiry.try_into().ok()?);
        let now = SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_millis() as u64;
        (now < expiry).then(|| value.to_vec())
    }

    pub fn cache_put(&self, kind: NuvioCache, key: &str, ttl: Duration, value: &[u8]) -> Result<(), String> {
        self.enforce_budget();
        let table = match kind {
            NuvioCache::Meta => Table::MetaCache,
            NuvioCache::Enrich => Table::EnrichCache,
            NuvioCache::Subtitles => Table::SubtitleCache,
            NuvioCache::Catalogs => Table::CatalogCache,
            NuvioCache::Trailers => Table::TrailerCache,
            NuvioCache::CollectionPages => Table::CollectionCache,
        };
        let now = SystemTime::now().duration_since(UNIX_EPOCH).map_err(|e| e.to_string())?.as_millis() as u64;
        let expiry = now.saturating_add(ttl.as_millis() as u64).to_be_bytes();
        let mut envelope = Vec::with_capacity(8 + value.len());
        envelope.extend_from_slice(&expiry);
        envelope.extend_from_slice(value);
        self.put(table, key, &envelope)
    }

    pub fn get(&self, table: Table, key: &str) -> Option<Vec<u8>> {
        let read = self.db.begin_read().ok()?;
        let t = read.open_table(table.def()).ok()?;
        let value = t.get(key).ok()??;
        Some(value.value().to_vec())
    }

    pub fn put(&self, table: Table, key: &str, value: &[u8]) -> Result<(), String> {
        let write = self.db.begin_write().map_err(|e| e.to_string())?;
        {
            let mut t = write.open_table(table.def()).map_err(|e| e.to_string())?;
            t.insert(key, value).map_err(|e| e.to_string())?;
        }
        write.commit().map_err(|e| e.to_string())
    }

    /// Write several rows (and optionally remove others) in ONE transaction.
    /// Used by the key table's one-time migration from its legacy whole-table
    /// row to per-key rows: the new rows and the removal of the legacy row
    /// must land atomically, or a death mid-migration could leave a partial
    /// per-key table shadowing the complete legacy one.
    pub fn put_many(&self, table: Table, rows: &[(String, Vec<u8>)], remove: &[&str]) -> Result<(), String> {
        let write = self.db.begin_write().map_err(|e| e.to_string())?;
        {
            let mut t = write.open_table(table.def()).map_err(|e| e.to_string())?;
            for (key, value) in rows {
                t.insert(key.as_str(), value.as_slice()).map_err(|e| e.to_string())?;
            }
            for key in remove {
                t.remove(*key).map_err(|e| e.to_string())?;
            }
        }
        write.commit().map_err(|e| e.to_string())
    }

    pub fn remove(&self, table: Table, key: &str) -> Result<(), String> {
        let write = self.db.begin_write().map_err(|e| e.to_string())?;
        {
            let mut t = write.open_table(table.def()).map_err(|e| e.to_string())?;
            t.remove(key).map_err(|e| e.to_string())?;
        }
        write.commit().map_err(|e| e.to_string())
    }

    /// Every row of a table, in key order. Used by the watches table's restart rebuild.
    pub fn list(&self, table: Table) -> Vec<(String, Vec<u8>)> {
        let Ok(read) = self.db.begin_read() else { return Vec::new() };
        let Ok(t) = read.open_table(table.def()) else { return Vec::new() };
        let Ok(iter) = t.iter() else { return Vec::new() };
        iter
            .flatten()
            .map(|(k, v)| (k.value().to_string(), v.value().to_vec()))
            .collect()
    }
}

fn file_len(path: &Path) -> u64 {
    std::fs::metadata(path).map(|m| m.len()).unwrap_or(0)
}

fn expiry_of(value: &[u8]) -> Option<u64> {
    let (head, _) = value.split_at_checked(8)?;
    Some(u64::from_be_bytes(head.try_into().ok()?))
}

fn unix_millis() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(u64::MAX)
}

/// Remove TTL cache rows whose envelope has expired. `cache_get` only ignores them; this pass
/// returns their pages to redb. Durable tables are never touched.
///
/// `MetaCache` is exempt: its rows carry their own `at` clock and a hard
/// retention longer than some legacy envelopes (series rows written by a
/// build whose envelope was 6 h against a 30-day retention), so purging on
/// envelope alone at boot would delete live rows before the meta cache's
/// boot pass can re-envelope them to `at + hard TTL`. The meta cache deletes
/// its expired rows itself, by the row clock, at boot and on read; budget
/// shedding (`shed_oldest`) still covers `MetaCache` like every cache table.
///
/// The remaining cache tables are purged in ONE write transaction (each table is
/// scoped in turn, since a table handle cannot be held across collecting the
/// next table's keys) instead of one transaction per table. A pass that
/// finds nothing expired commits nothing, so a clean store's file is left
/// byte-identical.
fn purge_expired(db: &Database) -> usize {
    let now = unix_millis();
    let Ok(write) = db.begin_write() else { return 0 };
    let mut removed = 0;
    for table in CACHE_TABLES {
        if table == Table::MetaCache {
            continue;
        }
        let expired: Vec<String> = {
            let Ok(t) = write.open_table(table.def()) else { continue };
            let Ok(iter) = t.iter() else { continue };
            iter.flatten().filter_map(|(k, v)| {
                (expiry_of(v.value()).is_some_and(|e| now >= e)).then(|| k.value().to_string())
            }).collect()
        };
        if expired.is_empty() { continue; }
        if let Ok(mut t) = write.open_table(table.def()) {
            for key in &expired {
                if t.remove(key.as_str()).is_ok() { removed += 1; }
            }
        }
    }
    if removed == 0 { return 0; }
    match write.commit() {
        Ok(()) => removed,
        Err(_) => 0,
    }
}

/// Oldest-first cache rows, ordered by expiry. Pure data collection, so the caller can decide
/// how much to shed without holding a transaction open while it reads metadata.
fn cache_rows(db: &Database) -> Vec<(u64, Table, String, usize)> {
    let Ok(read) = db.begin_read() else { return Vec::new() };
    let mut rows = Vec::new();
    for table in CACHE_TABLES {
        let Ok(t) = read.open_table(table.def()) else { continue };
        let Ok(iter) = t.iter() else { continue };
        for entry in iter.flatten() {
            let (key, value) = entry;
            let bytes = value.value();
            rows.push((expiry_of(bytes).unwrap_or(0), table, key.value().to_string(), bytes.len()));
        }
    }
    rows
}

/// Which live cache rows to sacrifice first when the live store is over budget.
/// Cheapest-to-rebuild tables go first; `CatalogCache` and `EnrichCache` are small
/// and carry the instant-launch and instant-detail paths, so they are protected
/// behind the bulky `MetaCache` rows. Series metas (full episode lists, often
/// ~1 MiB each) are shed before movie metas.
fn shed_priority(table: Table, key: &str) -> u8 {
    match table {
        Table::TrailerCache => 0,
        Table::SubtitleCache => 1,
        Table::MetaCache if key.starts_with("series\t") => 2,
        Table::MetaCache => 3,
        Table::EnrichCache => 4,
        Table::CatalogCache => 5,
        Table::CollectionCache => 5,
        _ => 6,
    }
}

/// Drop cache rows until the live footprint fits the budget. Rows whose envelope has
/// already expired go first regardless of table (`purge_expired` exempts `MetaCache`,
/// so its dead rows — and expired facts stamps — are removed here rather than letting
/// priority delete fresh trailer/catalog rows); the rest go by shed priority, then
/// oldest expiry. Legacy raw-JSON rows have no real envelope (their leading JSON bytes
/// read as a far-future expiry), so they are never mistaken for expired.
fn shed_oldest(db: &Database, budget: u64, len: u64) -> usize {
    if len <= budget { return 0; }
    let now = unix_millis();
    let need = (len - budget) as usize;
    let mut rows = cache_rows(db);
    rows.sort_by_key(|row| {
        let expired = row.0 <= now;
        (if expired { 0 } else { 1 }, if expired { 0 } else { shed_priority(row.1, &row.2) }, row.0)
    });
    let mut keys: Vec<(Table, String)> = Vec::new();
    let mut freed = 0usize;
    for (_, table, key, bytes) in rows {
        if freed >= need { break; }
        freed += bytes;
        keys.push((table, key));
    }
    let mut removed = 0;
    for table in CACHE_TABLES {
        let selected: Vec<&String> = keys.iter().filter(|(t, _)| *t == table).map(|(_, k)| k).collect();
        if selected.is_empty() { continue; }
        let Ok(write) = db.begin_write() else { continue };
        let mut table_removed = 0;
        if let Ok(mut t) = write.open_table(table.def()) {
            for key in selected {
                if t.remove(key.as_str()).is_ok() { table_removed += 1; }
            }
        }
        if write.commit().is_ok() {
            removed += table_removed;
        }
    }
    removed
}

/// The result of a boot-time maintenance pass, for the log line and the tests.
pub struct Maintenance {
    pub before: u64,
    pub after: u64,
    pub expired: usize,
    pub shed: usize,
    pub compacted: bool,
}

/// Purge, shed and compact a store that is NOT yet open by this process. Called from [`Store::open`]
/// before the file is installed, when no transactions or second handle can block compaction.
pub fn maintain(path: &Path) -> Result<Maintenance, String> {
    maintain_with_budget(path, BUDGET_BYTES)
}

/// Whether boot maintenance should compact a file that was NOT compacted
/// earlier in the pass. Compacting rewrites the whole file (up to the 50 MiB
/// budget), so it runs only when it can reclaim space: this pass freed rows,
/// the file is still over budget after shedding, or redb reports heavy
/// fragmentation from a previous session's deletions (see
/// [`COMPACT_MIN_WASTED_BYTES`]). Skipping is never a deletion — every live
/// row stays exactly where it is.
///
/// `wasted` is redb's `fragmented_bytes` (free pages plus in-page slack,
/// from the pinned redb 4.6 `DatabaseStats`), fetched only when the cheaper
/// rules do not already fire.
fn should_compact(freed: usize, file_len: u64, budget: u64, wasted: Option<u64>) -> bool {
    if freed > 0 || file_len > budget { return true; }
    wasted.is_some_and(|w| w >= COMPACT_MIN_WASTED_BYTES && w >= file_len / 4)
}

/// Live stored bytes across every table (durable and cache), via a write
/// transaction's `stats()`, aborted without committing so the query itself
/// writes nothing. This is the in-session budget base; the physical redb file
/// may be larger from copy-on-write free pages.
fn live_bytes(db: &Database) -> Option<u64> {
    let write = db.begin_write().ok()?;
    let stored = write.stats().ok().map(|s| s.stored_bytes());
    drop(write);
    stored
}

/// redb's wasted-space figure for this database, via a write transaction's
/// `stats()` (redb 4.6 exposes stats only there), aborted without committing
/// so the query itself writes nothing. `None` — the caller then falls back
/// to the freed/over-budget rules alone — if the stats cannot be read.
fn wasted_bytes(db: &Database) -> Option<u64> {
    let write = db.begin_write().ok()?;
    let wasted = write.stats().ok().map(|s| s.fragmented_bytes());
    drop(write);
    wasted
}

/// Compact the file and report whether it made progress or shrank. redb can
/// drain trailing free pages while returning `false` from `compact()`, so a
/// smaller file still counts as compacted (and must not be compacted again).
fn compact_file(db: &mut Database, path: &Path) -> (bool, u64) {
    let before = file_len(path);
    let progress = db.compact().unwrap_or(false);
    let after = file_len(path);
    (progress || after < before, after)
}

fn maintain_with_budget(path: &Path, budget: u64) -> Result<Maintenance, String> {
    let before = file_len(path);
    let mut db = Database::open(path).map_err(|e| format!("cannot open {}: {e}", path.display()))?;
    let expired = purge_expired(&db);
    // Compact FIRST when the raw file is over budget. redb's copy-on-write free pages
    // inflate file length during a session; letting that length alone trigger shedding
    // deleted live detail/catalog rows for an artifact compaction reclaims for free.
    // Only a file that is STILL over budget after compaction owns real excess live data.
    let mut len_now = file_len(path);
    let mut compacted = false;
    if len_now > budget {
        let (did_compact, after) = compact_file(&mut db, path);
        compacted = did_compact;
        len_now = after;
    }
    let mut shed = 0usize;
    while len_now > budget {
        let removed = shed_oldest(&db, budget, len_now);
        if removed == 0 {
            break;
        }
        shed += removed;
        let (did_compact, after) = compact_file(&mut db, path);
        compacted |= did_compact;
        let shrank = after < len_now;
        len_now = after;
        if !shrank {
            break;
        }
    }
    let freed = expired + shed;
    if len_now <= budget && !compacted {
        // Fragmentation stats are only needed when nothing was freed and the
        // file fits the budget: that is exactly the previous-session case.
        let wasted = if freed == 0 { wasted_bytes(&db) } else { None };
        if should_compact(freed, len_now, budget, wasted) {
            let (did_compact, _) = compact_file(&mut db, path);
            compacted |= did_compact;
        }
    }
    drop(db);
    let after = file_len(path);
    if after > budget {
        log(&format!(
            "nuvio: store is {after} bytes after maintenance, above the {budget}-byte budget; \
             durable records were kept intact"
        ));
    }
    Ok(Maintenance { before, after, expired, shed, compacted })
}

/// the privacy sweep clears every table before unlinking the file, so a
/// read-only rung that cannot be removed still holds no record. Factored out of `clear_table`
/// so both callers answer the same question about a row and a failed clear is reportable.
pub fn clear_table_in(store: &Store, table: Table) -> Result<(), String> {
    let write = store.db.begin_write().map_err(|e| e.to_string())?;
    {
        let mut t = write.open_table(table.def()).map_err(|e| e.to_string())?;
        let keys: Vec<String> = t.iter()
            .map_err(|e| e.to_string())?
            .flatten()
            .map(|(k, _)| k.value().to_string())
            .collect();
        for k in keys {
            t.remove(k.as_str()).map_err(|e| e.to_string())?;
        }
    }
    write.commit().map_err(|e| e.to_string())?;
    // The in-memory `addedAt` memo must not resurrect rows the privacy sweep
    // just deleted: a cleared table reads as first sightings again.
    if table == Table::AddedAt {
        if let Ok(mut memo) = store.added_at_memo.lock() {
            memo.clear();
        }
    }
    Ok(())
}

/// drop every row of a table. The addon-set change invalidates the meta and
/// enrichment caches wholesale; this keeps that operation inside the one store.
pub fn clear_table(table: Table) {
    if let Some(store) = get() {
        let _ = clear_table_in(&store, table);
    }
}

/// The process-wide handle, installed once before any persistence call. Host tests that do not
/// boot the app use `open_at` directly and leave this empty.
static STORE: OnceLock<Arc<Store>> = OnceLock::new();
/// a synthetic debug boot overrides ALL reads and writes with a private empty
/// store, even if the shipping file was installed earlier in boot (the platform's storage seams
/// can do that before the app's boot gate runs). `get`/`get_arc` consult this first.
static EPHEMERAL: OnceLock<Arc<Store>> = OnceLock::new();

pub fn install(store: Arc<Store>) -> Result<(), Arc<Store>> {
    STORE.set(store)
}

pub fn get() -> Option<&'static Store> {
    EPHEMERAL.get().or_else(|| STORE.get()).map(|s| s.as_ref())
}

/// The owning handle, for components that need to keep the store alive (`redb_backend`).
pub fn get_arc() -> Option<Arc<Store>> {
    EPHEMERAL.get().or_else(|| STORE.get()).cloned()
}

/// Open the shipping file and publish it. Called once from Nuvio boot, before the shim starts, and
/// lazily from the in-process storage backend if a persistence call arrives first.
pub fn install_default() -> Result<Arc<Store>, String> {
    if let Some(store) = get_arc() {
        return Ok(store);
    }
    let store = Store::open()?;
    let _ = install(store.clone());
    Ok(store)
}

/// a synthetic debug boot installs a PRIVATE, empty store before anything reads
/// the session. It is a separate redb file in this install's runtime root, deleted at every
/// synthetic boot; the shipping `nuvio.redb` is never opened, so no household watch history,
/// account session, key table, PIN or cache can be read or written by a headless run.
pub fn install_ephemeral() -> Result<Arc<Store>, String> {
    if let Some(store) = EPHEMERAL.get() {
        return Ok(store.clone());
    }
    let path = paths::runtime_dir().join("nuvio-synthetic.redb");
    let _ = std::fs::remove_file(&path);
    let store = Store::open_at(&path)?;
    let _ = EPHEMERAL.set(store.clone());
    Ok(store)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> Arc<Store> {
        static STORE: OnceLock<Arc<Store>> = OnceLock::new();
        STORE.get_or_init(|| {
            // the shared process_dir registers an atexit cleanup, so the cache
            // fixture no longer leaves a directory behind for cargo-test-parallel's TMPDIR check.
            let dir = plx_base::testscratch::process_dir("nuvio-cache-test");
            Store::open_at(&dir.join("cache.redb")).unwrap()
        }).clone()
    }

    /// the synthetic store must be empty even when this machine's shipping
    /// `nuvio.redb` holds a real account, and must never be that file.
    #[test]
    fn synthetic_store_starts_empty_and_is_not_the_shipping_file() {
        // Plant a "household" record in an ordinary store FIRST: the override must still hide it.
        let real = Store::open_at(
            &plx_base::testscratch::process_dir("nuvio-synthetic-override-test").join("real.redb"),
        ).expect("real store");
        let _ = install(real.clone());
        let _ = real.put(Table::AccountSession, "session", b"household-session");
        let _ = real.put(Table::Watch, "state:1", b"household-watch");

        let store = install_ephemeral().expect("private synthetic store");
        assert!(get().expect("store").get(Table::AccountSession, "session").is_none());
        assert!(get().expect("store").get(Table::Watch, "state:1").is_none());
        assert!(store.get(Table::Watch, "state:1").is_none());
        assert!(store.get(Table::AccountSession, "session").is_none());
        assert_ne!(store.path, paths::nuvio_store_path());
        let _ = store.put(Table::Watch, "state:1", b"this-boot-only");
        assert_eq!(store.get(Table::Watch, "state:1").as_deref(), Some(&b"this-boot-only"[..]));
    }

    #[test]
    fn cache_rows_round_trip_and_expire() {
        let store = store();
        store.cache_put(NuvioCache::Enrich, "movie:tt1", Duration::from_secs(60), b"payload").unwrap();
        assert_eq!(store.cache_get(NuvioCache::Enrich, "movie:tt1").unwrap(), b"payload");
        store.cache_put(NuvioCache::Enrich, "movie:tt1", Duration::ZERO, b"payload").unwrap();
        assert_eq!(store.cache_get(NuvioCache::Enrich, "movie:tt1"), None);
    }

    #[test]
    fn expired_cache_rows_are_purged_but_durable_rows_survive() {
        let dir = plx_base::testscratch::process_dir("nuvio-store-purge");
        let path = dir.join("purge.redb");
        let budget = 64 * 1024 * 1024;
        let store = Store::open_at_with_budget(&path, budget).unwrap();
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis() as u64;
        store.put(Table::EnrichCache, "old", &(now - 10).to_be_bytes()).unwrap();
        store.put(Table::EnrichCache, "fresh", &(now + 600_000).to_be_bytes()).unwrap();
        store.put(Table::ImdbTmdb, "movie:tt1", &603u64.to_be_bytes()).unwrap();
        store.put(Table::AccountSession, "session", b"token").unwrap();
        drop(store);

        let report = maintain_with_budget(&path, budget).unwrap();
        assert_eq!(report.expired, 1, "only the expired row should be purged");

        let store = Store::open_at_with_budget(&path, budget).unwrap();
        assert!(store.get(Table::EnrichCache, "old").is_none());
        assert!(store.get(Table::EnrichCache, "fresh").is_some());
        assert_eq!(store.get(Table::ImdbTmdb, "movie:tt1").unwrap(), 603u64.to_be_bytes());
        assert_eq!(store.get(Table::AccountSession, "session").unwrap(), b"token");
    }

    #[test]
    fn an_over_budget_store_is_shed_and_compacted_without_touching_durable_rows() {
        const BUDGET: u64 = 2 * 1024 * 1024;
        let dir = plx_base::testscratch::process_dir("nuvio-store-budget");
        let path = dir.join("budget.redb");
        let store = Store::open_at_with_budget(&path, BUDGET).unwrap();
        let future = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis() as u64 + 3_600_000;
        let payload = vec![7u8; 512 * 1024];
        for i in 0..8 {
            let mut envelope = future.to_be_bytes().to_vec();
            envelope.extend_from_slice(&payload);
            store.put(Table::EnrichCache, &format!("movie:tt{i}"), &envelope).unwrap();
        }
        store.put(Table::ImdbTmdb, "movie:tt1", &603u64.to_be_bytes()).unwrap();
        store.put(Table::Watch, "w1", b"watch").unwrap();
        let before = file_len(&path);
        assert!(before > BUDGET, "fixture should exceed the budget: {before}");
        drop(store);

        let report = maintain_with_budget(&path, BUDGET).unwrap();
        assert!(report.shed > 0, "the oldest cache rows must be shed");
        assert!(report.after < before, "compaction must return pages: {before} -> {}", report.after);
        assert!(report.after <= BUDGET + 1024 * 1024, "still too large: {}", report.after);

        let store = Store::open_at_with_budget(&path, BUDGET).unwrap();
        assert_eq!(store.get(Table::ImdbTmdb, "movie:tt1").unwrap(), 603u64.to_be_bytes());
        assert_eq!(store.get(Table::Watch, "w1").unwrap(), b"watch");
    }

    #[test]
    fn imdb_tmdb_rows_are_plain_be_u64_without_a_ttl_envelope() {
        let store = store();
        // Eight bytes exactly: a ninth byte would mean someone wrapped it in a TTL envelope.
        store.put(Table::ImdbTmdb, "movie:tt0133093", &603u64.to_be_bytes()).unwrap();
        let raw = store.get(Table::ImdbTmdb, "movie:tt0133093").unwrap();
        assert_eq!(raw.len(), 8);
        assert_eq!(u64::from_be_bytes(raw.try_into().unwrap()), 603);
        // A movie and a show with the same IMDb id are different keys.
        store.put(Table::ImdbTmdb, "show:tt0133093", &7u64.to_be_bytes()).unwrap();
        assert_eq!(store.get(Table::ImdbTmdb, "show:tt0133093").unwrap(), 7u64.to_be_bytes());
        assert_eq!(u64::from_be_bytes(store.get(Table::ImdbTmdb, "movie:tt0133093").unwrap().try_into().unwrap()), 603);
        assert_eq!(store.get(Table::ImdbTmdb, "movie:tt0944947"), None);
        // No expiry: the row outlives every TTL the envelope caches use.
        std::thread::sleep(Duration::from_millis(1));
        assert_eq!(store.get(Table::ImdbTmdb, "movie:tt0133093").unwrap(), 603u64.to_be_bytes());
    }

    fn now_ms() -> u64 {
        SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis() as u64
    }

    fn enveloped(expiry: u64, payload: &[u8]) -> Vec<u8> {
        let mut row = expiry.to_be_bytes().to_vec();
        row.extend_from_slice(payload);
        row
    }

    #[test]
    fn clean_store_boot_skips_compaction_and_leaves_the_file_unchanged() {
        let dir = plx_base::testscratch::process_dir("nuvio-store-clean-maintain");
        let path = dir.join("clean.redb");
        let budget = 64 * 1024 * 1024;
        let store = Store::open_at_with_budget(&path, budget).unwrap();
        store.put(Table::AccountSession, "session", b"token").unwrap();
        store.cache_put(NuvioCache::Meta, "movie:tt1", Duration::from_secs(3600), b"fresh").unwrap();
        drop(store);
        let before = file_len(&path);

        let report = maintain_with_budget(&path, budget).unwrap();
        assert_eq!((report.expired, report.shed), (0, 0));
        assert!(!report.compacted, "a clean boot must not rewrite the file");
        // Length, not bytes: merely opening a redb file stamps its session
        // token, with or without compaction.
        assert_eq!(file_len(&path), before, "file size unchanged");
        assert_eq!(report.after, report.before);

        let store = Store::open_at_with_budget(&path, budget).unwrap();
        assert_eq!(store.get(Table::AccountSession, "session").unwrap(), b"token");
        assert_eq!(store.cache_get(NuvioCache::Meta, "movie:tt1").unwrap(), b"fresh");
    }

    #[test]
    fn expired_rows_boot_compacts_and_keeps_durable_and_fresh_rows() {
        let dir = plx_base::testscratch::process_dir("nuvio-store-expired-maintain");
        let path = dir.join("expired.redb");
        let budget = 64 * 1024 * 1024;
        let store = Store::open_at_with_budget(&path, budget).unwrap();
        store.put(Table::AccountSession, "session", b"token").unwrap();
        store.put(Table::MetaCache, "fresh", &enveloped(now_ms() + 600_000, b"fresh")).unwrap();
        // Large expired rows last, so their pages trail the file and
        // compaction can return them.
        let payload = vec![7u8; 512 * 1024];
        for i in 0..6 {
            store.put(Table::EnrichCache, &format!("movie:tt{i}"), &enveloped(now_ms() - 1000, &payload)).unwrap();
        }
        let before = file_len(&path);
        drop(store);

        let report = maintain_with_budget(&path, budget).unwrap();
        assert_eq!(report.expired, 6);
        assert!(report.compacted, "freed rows must trigger compaction");
        assert!(report.after < before, "compaction returns pages: {} -> {}", before, report.after);

        let store = Store::open_at_with_budget(&path, budget).unwrap();
        assert_eq!(store.get(Table::AccountSession, "session").unwrap(), b"token");
        assert!(store.get(Table::MetaCache, "fresh").is_some());
        for i in 0..6 {
            assert!(store.get(Table::EnrichCache, &format!("movie:tt{i}")).is_none());
        }
    }

    #[test]
    fn previous_session_deletions_compact_by_fragmentation_without_freeing_anything() {
        let dir = plx_base::testscratch::process_dir("nuvio-store-fragmented-maintain");
        let path = dir.join("fragmented.redb");
        let budget = 64 * 1024 * 1024;
        let store = Store::open_at_with_budget(&path, budget).unwrap();
        store.put(Table::AccountSession, "session", b"token").unwrap();
        let payload = vec![3u8; 512 * 1024];
        let future = now_ms() + 3_600_000;
        for i in 0..8 {
            store.put(Table::EnrichCache, &format!("movie:tt{i}"), &enveloped(future, &payload)).unwrap();
        }
        // The previous session's deletions: no rows expire and nothing is
        // shed at the next boot, but most of the file is now free pages.
        for i in 2..8 {
            store.remove(Table::EnrichCache, &format!("movie:tt{i}")).unwrap();
        }
        let before = file_len(&path);
        assert!(before <= budget, "fixture fits the budget: {before}");
        let wasted_before = wasted_bytes(&store.db);
        drop(store);
        assert!(should_compact(0, before, budget, wasted_before), "the rule fires: before={before} wasted={wasted_before:?}");
        assert!(!should_compact(0, before, budget, Some(1024)), "trivial slack must not fire it");

        let report = maintain_with_budget(&path, budget).unwrap();
        assert_eq!((report.expired, report.shed), (0, 0), "nothing frees at this boot");
        // `compacted` keeps redb's meaning (its page-compaction pass made
        // progress); draining free trailing pages can shrink the file while
        // redb still reports false, so the reclaim itself is the assertion.
        assert!(report.after < before, "fragmentation reclaimed: {} -> {}", before, report.after);
        assert!(report.after < before, "{} -> {}", before, report.after);

        let store = Store::open_at_with_budget(&path, budget).unwrap();
        assert_eq!(store.get(Table::AccountSession, "session").unwrap(), b"token");
        assert!(store.get(Table::EnrichCache, "movie:tt0").is_some());
        assert!(store.get(Table::EnrichCache, "movie:tt1").is_some());
        assert!(store.get(Table::EnrichCache, "movie:tt7").is_none());
    }

    #[test]
    fn a_fragmented_file_over_budget_compacts_before_shedding_live_rows() {
        const BUDGET: u64 = 16 * 1024 * 1024;
        let dir = plx_base::testscratch::process_dir("nuvio-store-fragmented-over-budget");
        let path = dir.join("fragmented-over.redb");
        let store = Store::open_at_with_budget(&path, BUDGET).unwrap();
        let payload = vec![4u8; 512 * 1024];
        let future = now_ms() + 3_600_000;
        for i in 0..32 {
            store.put(Table::EnrichCache, &format!("movie:tt{i}"), &enveloped(future, &payload)).unwrap();
        }
        // Leave ~1 MiB live but a much larger file from freed COW pages.
        for i in 2..32 {
            store.remove(Table::EnrichCache, &format!("movie:tt{i}")).unwrap();
        }
        let before = file_len(&path);
        assert!(before > BUDGET, "fixture file length must exceed the budget: {before}");
        drop(store);

        let report = maintain_with_budget(&path, BUDGET).unwrap();
        assert_eq!(report.expired, 0);
        assert_eq!(report.shed, 0, "live cache payload fits: compaction must not shed rows");
        assert!(report.after < before, "compaction reclaims free pages: {before} -> {}", report.after);
        assert!(report.after <= BUDGET, "compaction alone should fit the budget: {}", report.after);

        let store = Store::open_at_with_budget(&path, BUDGET).unwrap();
        assert!(store.get(Table::EnrichCache, "movie:tt0").is_some());
        assert!(store.get(Table::EnrichCache, "movie:tt1").is_some());
    }

    #[test]
    fn an_over_budget_file_with_small_live_cache_sheds_nothing_mid_session() {
        const BUDGET: u64 = 4 * 1024 * 1024;
        let dir = plx_base::testscratch::process_dir("nuvio-store-live-budget");
        let path = dir.join("live-budget.redb");
        let store = Store::open_at_with_budget(&path, BUDGET).unwrap();
        let payload = vec![8u8; 512 * 1024];
        let future = now_ms() + 3_600_000;
        for i in 0..24 {
            store.put(Table::EnrichCache, &format!("movie:tt{i}"), &enveloped(future, &payload)).unwrap();
        }
        // Delete most rows through `put`/`remove` (which do not enforce): the
        // file stays large from COW pages while the live cache is ~1 MiB.
        for i in 2..24 {
            store.remove(Table::EnrichCache, &format!("movie:tt{i}")).unwrap();
        }
        assert!(file_len(&path) > BUDGET);
        store.cache_put(NuvioCache::Enrich, "movie:tiny", Duration::from_secs(60), b"v").unwrap();
        assert_eq!(store.enforce_runs(), 1, "the over-budget put ran one scan");
        assert!(store.get(Table::EnrichCache, "movie:tt0").is_some(), "live rows fit the budget");
        assert!(store.get(Table::EnrichCache, "movie:tt1").is_some());
        assert!(store.cache_get(NuvioCache::Enrich, "movie:tiny").is_some());
    }

    #[test]
    fn expired_meta_rows_are_shed_before_live_lower_priority_rows() {
        let dir = plx_base::testscratch::process_dir("nuvio-store-expired-first");
        let path = dir.join("expired-first.redb");
        let store = Store::open_at_with_budget(&path, 64 * 1024 * 1024).unwrap();
        let payload = vec![3u8; 64 * 1024];
        let now = now_ms();
        // MetaCache is exempt from purge_expired, so an expired series meta is
        // still here; it must go before a fresh trailer row (priority 0).
        store.put(Table::MetaCache, "series\ttt-old", &enveloped(now - 60_000, &payload)).unwrap();
        store.put(Table::TrailerCache, "trailer", &enveloped(now + 3_600_000, &payload)).unwrap();
        let live: u64 = cache_rows(&store.db).iter().map(|row| row.3 as u64).sum();
        let removed = shed_oldest(&store.db, live - 60_000, live);
        assert_eq!(removed, 1);
        assert!(store.get(Table::MetaCache, "series\ttt-old").is_none());
        assert!(store.get(Table::TrailerCache, "trailer").is_some());
    }

    #[test]
    fn over_budget_mid_session_shedding_follows_priority() {
        const BUDGET: u64 = 128 * 1024;
        let dir = plx_base::testscratch::process_dir("nuvio-store-mid-priority");
        let path = dir.join("mid-priority.redb");
        let store = Store::open_at_with_budget(&path, BUDGET).unwrap();
        let payload = vec![2u8; 40 * 1024];
        let future = now_ms() + 3_600_000;
        store.put(Table::TrailerCache, "trailer", &enveloped(future, &payload)).unwrap();
        store.put(Table::MetaCache, "series\ttt1", &enveloped(future, &payload)).unwrap();
        store.put(Table::EnrichCache, "movie:tt1", &enveloped(future, &payload)).unwrap();
        store.put(Table::CatalogCache, "catalog", &enveloped(future, &payload)).unwrap();
        assert!(file_len(&path) > BUDGET);
        store.cache_put(NuvioCache::Subtitles, "tiny", Duration::from_secs(60), b"v").unwrap();
        assert_eq!(store.enforce_runs(), 1);
        assert!(store.get(Table::TrailerCache, "trailer").is_none(), "cheap trailer row goes first");
        assert!(store.get(Table::MetaCache, "series\ttt1").is_some());
        assert!(store.get(Table::EnrichCache, "movie:tt1").is_some());
        assert!(store.get(Table::CatalogCache, "catalog").is_some());
    }

    #[test]
    fn a_durable_only_over_budget_store_keeps_every_row_and_sheds_nothing() {
        const BUDGET: u64 = 2 * 1024 * 1024;
        let dir = plx_base::testscratch::process_dir("nuvio-store-durable-over");
        let path = dir.join("durable-over.redb");
        let store = Store::open_at_with_budget(&path, BUDGET).unwrap();
        let payload = vec![1u8; 512 * 1024];
        for i in 0..8 {
            store.put(Table::Watch, &format!("w{i}"), &payload).unwrap();
        }
        drop(store);
        let report = maintain_with_budget(&path, BUDGET).unwrap();
        assert_eq!(report.shed, 0, "no cache rows exist to shed");
        assert!(report.after > BUDGET, "durable rows are kept intact over budget");
        let store = Store::open_at_with_budget(&path, BUDGET).unwrap();
        for i in 0..8 {
            assert_eq!(store.get(Table::Watch, &format!("w{i}")).unwrap().len(), payload.len());
        }
    }

    #[test]
    fn shedding_prefers_cheap_tables_before_enrichment_and_catalogs() {
        let dir = plx_base::testscratch::process_dir("nuvio-store-shed-priority");
        let path = dir.join("priority.redb");
        let store = Store::open_at_with_budget(&path, 64 * 1024 * 1024).unwrap();
        let payload = vec![6u8; 64 * 1024];
        let now = now_ms();
        store.put(Table::TrailerCache, "trailer", &enveloped(now + 3_600_000, &payload)).unwrap();
        store.put(Table::MetaCache, "series\ttt1", &enveloped(now + 120_000, &payload)).unwrap();
        store.put(Table::EnrichCache, "movie:tt-enrich", &enveloped(now + 60_000, &payload)).unwrap();
        store.put(Table::CatalogCache, "catalog", &enveloped(now + 30_000, &payload)).unwrap();
        let live: u64 = cache_rows(&store.db).iter().map(|row| row.3 as u64).sum();
        // Need ~100 KiB: the trailer and the series meta go, despite having later expiries
        // than the enrichment and catalog rows.
        let removed = shed_oldest(&store.db, live - 100_000, live);
        assert_eq!(removed, 2);
        assert!(store.get(Table::TrailerCache, "trailer").is_none());
        assert!(store.get(Table::MetaCache, "series\ttt1").is_none());
        assert!(store.get(Table::EnrichCache, "movie:tt-enrich").is_some());
        assert!(store.get(Table::CatalogCache, "catalog").is_some());
    }

    #[test]
    fn purge_expired_removes_exactly_the_expired_rows_from_every_purged_cache_table() {
        let dir = plx_base::testscratch::process_dir("nuvio-store-purge-all");
        let path = dir.join("purge.redb");
        let store = Store::open_at_with_budget(&path, 64 * 1024 * 1024).unwrap();
        for table in CACHE_TABLES {
            store.put(table, "old", &enveloped(now_ms() - 1000, b"stale")).unwrap();
            store.put(table, "fresh", &enveloped(now_ms() + 600_000, b"fresh")).unwrap();
        }
        // Durable even though its bytes would read as an old expiry: not a cache table.
        let durable = (now_ms() - 1000).to_be_bytes();
        store.put(Table::ImdbTmdb, "movie:tt1", &durable).unwrap();

        // MetaCache is exempt (see purge_expired): its boot pass owns expiry
        // by the row clock and re-envelopes legacy short envelopes, so the
        // purge must leave even an envelope-expired meta row for it.
        assert_eq!(purge_expired(&store.db), CACHE_TABLES.len() - 1);
        for table in CACHE_TABLES {
            if table == Table::MetaCache {
                assert!(store.get(table, "old").is_some(), "meta rows are exempt from envelope purge");
            } else {
                assert!(store.get(table, "old").is_none(), "{table:?} expired row gone");
            }
            assert!(store.get(table, "fresh").is_some(), "{table:?} fresh row kept");
        }
        assert_eq!(store.get(Table::ImdbTmdb, "movie:tt1").unwrap(), durable);
        assert_eq!(purge_expired(&store.db), 0, "a second pass finds nothing");
    }

    #[test]
    fn over_budget_puts_do_not_rescan_every_put() {
        let dir = plx_base::testscratch::process_dir("nuvio-store-throttle");
        let path = dir.join("throttle.redb");
        let budget = 64 * 1024;
        let store = Store::open_at_with_budget(&path, budget).unwrap();
        // Over budget on durable rows alone: nothing cache-side can be shed
        // to fit, which is exactly the old every-put rescan loop.
        let filler = vec![9u8; 64 * 1024];
        for i in 0..8 {
            store.put(Table::Watch, &format!("filler-{i}"), &filler).unwrap();
        }
        assert!(file_len(&path) > budget);
        assert_eq!(store.enforce_runs(), 0);

        for i in 0..200 {
            store.cache_put(NuvioCache::Enrich, &format!("k{i}"), Duration::from_secs(60), b"v").unwrap();
        }
        assert_eq!(store.enforce_runs(), 2, "first over-budget put + one interval scan, not 200");

        for i in 200..300 {
            store.cache_put(NuvioCache::Enrich, &format!("k{i}"), Duration::from_secs(60), b"v").unwrap();
        }
        assert_eq!(store.enforce_runs(), 3, "the next interval scan runs again");
        assert_eq!(store.get(Table::Watch, "filler-0").unwrap().len(), filler.len());
    }

    #[test]
    fn shed_oldest_drops_oldest_expiry_first_and_spares_durable_rows() {
        let dir = plx_base::testscratch::process_dir("nuvio-store-shed-order");
        let path = dir.join("shed.redb");
        let store = Store::open_at_with_budget(&path, 64 * 1024 * 1024).unwrap();
        let payload = vec![5u8; 64 * 1024];
        // Inserted newest-first: shedding follows expiry, not insertion.
        store.put(Table::EnrichCache, "newest", &enveloped(now_ms() + 3_600_000, &payload)).unwrap();
        store.put(Table::EnrichCache, "middle", &enveloped(now_ms() + 1_800_000, &payload)).unwrap();
        store.put(Table::EnrichCache, "oldest", &enveloped(now_ms() + 60_000, &payload)).unwrap();
        store.put(Table::Watch, "durable", b"keep").unwrap();
        let len = file_len(&path);

        // Need a little more than one row's bytes: exactly the two oldest go.
        let removed = shed_oldest(&store.db, len - 100_000, len);
        assert_eq!(removed, 2);
        assert!(store.get(Table::EnrichCache, "oldest").is_none());
        assert!(store.get(Table::EnrichCache, "middle").is_none());
        assert!(store.get(Table::EnrichCache, "newest").is_some());
        assert_eq!(store.get(Table::Watch, "durable").unwrap(), b"keep");
    }
}
