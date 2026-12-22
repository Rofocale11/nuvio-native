//! Nuvio collections: durable per-profile documents, account pull/push workers, the addon source
//! resolver cache and the `/nuvio/collections` HTTP routes.
//!
//! The document is user content, not a cache: rows survive budget shedding and are removed when
//! the profile is deleted or local data is erased. A legacy plain-JSON row (from before the
//! deflate envelope) is still readable and is repacked on first read.

use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use flate2::read::ZlibDecoder;
use flate2::write::ZlibEncoder;
use flate2::Compression;
use plx_nuvio_store::{Store, Table};
use plx_stremio::addons_tmdb::TmdbClient;
use plx_stremio::collections::{
    self, AddonSource, Collection, CollectionFolder, CollectionSource, MediaType, TmdbFilters,
    TmdbSource, TmdbSourceType, TraktSource,
};
use plx_stremio::model::MetaPreview;
use plx_stremio::trakt::TraktClient;
use serde_json::{json, Value};

use crate::shim_http::{pct_decode, pct_encode, Request, Response};
use crate::shim_pms::Shim;

/// Envelope format byte. `0x01` is a zlib-compressed canonical collections JSON document.
/// Anything else is either legacy plain JSON (leading whitespace, `[` or `{`) or unreadable.
pub const FORMAT_DEFLATE: u8 = 1;

/// The row key for one profile slot.
pub fn collections_key(profile: u32) -> String {
    format!("profile:{profile}")
}

fn profile_ok(profile: u32) -> Result<(), String> {
    if profile == 0 {
        return Err("invalid collections profile".into());
    }
    Ok(())
}

/// Wrap canonical JSON in the deflate envelope. Kept public for tests and future storage
/// migrations so the format has exactly one encoder.
pub fn encode_collections(collections: &[Collection]) -> Result<Vec<u8>, String> {
    let plain = collections::canonical_json(collections).map_err(|e| e.to_string())?;
    let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(plain.as_bytes()).map_err(|e| e.to_string())?;
    let compressed = encoder.finish().map_err(|e| e.to_string())?;
    let mut out = Vec::with_capacity(1 + compressed.len());
    out.push(FORMAT_DEFLATE);
    out.extend_from_slice(&compressed);
    Ok(out)
}

/// One decoded row and whether it was stored in the legacy plain form.
pub struct DecodedCollections {
    pub collections: Vec<Collection>,
    pub legacy_plain: bool,
}

/// Decode a stored row. Unknown format bytes, corrupt compressed data and invalid JSON are errors
/// so a caller never mistakes corruption for an empty collection list.
pub fn decode_collections(bytes: &[u8]) -> Result<DecodedCollections, String> {
    if bytes.is_empty() {
        return Err("empty collections row".into());
    }
    if bytes[0] == FORMAT_DEFLATE {
        let mut decoder = ZlibDecoder::new(&bytes[1..]);
        let mut plain = String::new();
        decoder.read_to_string(&mut plain).map_err(|e| format!("collections inflate failed: {e}"))?;
        let collections = collections::try_parse_json(&plain)
            .map_err(|e| format!("collections JSON is invalid: {e}"))?;
        return Ok(DecodedCollections { collections, legacy_plain: false });
    }
    let first = bytes.iter().copied().find(|b| !b.is_ascii_whitespace());
    if matches!(first, Some(b'[') | Some(b'{')) {
        let plain = std::str::from_utf8(bytes).map_err(|e| format!("collections plain row is not UTF-8: {e}"))?;
        let collections = collections::try_parse_json(plain)
            .map_err(|e| format!("collections JSON is invalid: {e}"))?;
        return Ok(DecodedCollections { collections, legacy_plain: true });
    }
    Err("unknown collections envelope format".into())
}

/// Write one profile's collections and verify the row reads back exactly. A failed write or a
/// failed verification restores the previous row (or removes the new one), so callers never report
/// "saved" for a write that did not land.
pub fn save_collections(store: &Store, profile: u32, collections: &[Collection]) -> Result<(), String> {
    profile_ok(profile)?;
    let key = collections_key(profile);
    let bytes = encode_collections(collections)?;
    let previous = store.get(Table::NuvioCollections, &key);
    store.put(Table::NuvioCollections, &key, &bytes)?;
    if store.get(Table::NuvioCollections, &key).as_deref() != Some(bytes.as_slice()) {
        match previous {
            Some(prev) => {
                let _ = store.put(Table::NuvioCollections, &key, &prev);
            }
            None => {
                let _ = store.remove(Table::NuvioCollections, &key);
            }
        }
        return Err("collections write did not verify".into());
    }
    Ok(())
}

/// Read one profile's collections. Missing is `Ok(None)` — it never inherits another profile's
/// slot. A legacy plain row is repacked after a successful read; if that best-effort migration
/// write fails, the already-read value is still returned.
pub fn load_collections(store: &Store, profile: u32) -> Result<Option<Vec<Collection>>, String> {
    profile_ok(profile)?;
    let key = collections_key(profile);
    let Some(bytes) = store.get(Table::NuvioCollections, &key) else {
        return Ok(None);
    };
    let decoded = decode_collections(&bytes)?;
    if decoded.legacy_plain {
        match encode_collections(&decoded.collections) {
            Ok(packed) => {
                if let Err(error) = store.put(Table::NuvioCollections, &key, &packed) {
                    plx_base::eventlog::log(&format!("nuvio collections: legacy repack failed: {error}"));
                }
            }
            Err(error) => {
                plx_base::eventlog::log(&format!("nuvio collections: legacy repack encode failed: {error}"));
            }
        }
    }
    Ok(Some(decoded.collections))
}

/// Remove one profile's durable collections row. Used when a profile slot is deleted.
pub fn delete_collections(store: &Store, profile: u32) -> Result<(), String> {
    profile_ok(profile)?;
    store.remove(Table::NuvioCollections, &collections_key(profile))
}


/// How long a source page counts as fresh. Past this age the cached answer is still served while
/// a background worker revalidates it (stale-while-revalidate), matching `CatalogCache`.
pub const SOURCE_TTL: Duration = Duration::from_secs(15 * 60);
const SOURCE_DURABLE_TTL: Duration = Duration::from_secs(30 * 24 * 60 * 60);

/// How long a successful account collections pull stays useful for passive relaunches.
const PULL_TTL_SECS: i64 = 15 * 60;
/// Official push debounce for local collection edits.
const PUSH_DEBOUNCE: Duration = Duration::from_millis(500);
const OUTBOX_BACKOFF_BASE_MS: i64 = 60_000;
const OUTBOX_BACKOFF_CEILING_MS: i64 = 30 * 60 * 1000;
/// In-memory source-page window; past it the oldest entry is dropped, durable rows remain.
const CACHED_SOURCE_ENTRIES: usize = 256;

/// One cached source page. `at` travels with the durable row so a restart keeps the age honest.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct SourcePage {
    pub items: Vec<MetaPreview>,
    pub has_more: bool,
    pub next_skip: u32,
    pub skip_step: u32,
    pub supports_skip: bool,
    pub at: i64,
    pub label: String,
}

/// Durable marker for one profile's pending collections push.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CollectionsOutbox {
    pub pending: bool,
    pub attempts: u32,
    pub next_attempt_ms: i64,
    pub revision: u64,
}

#[derive(Default)]
struct ProfileCollections {
    collections: Vec<Collection>,
    loaded: bool,
    revision: u64,
    generation: u64,
    pulling: bool,
}

#[derive(Default)]
struct Inner {
    profiles: HashMap<u32, ProfileCollections>,
    pages: HashMap<String, (u64, SourcePage)>,
    next_seq: u64,
    push_seq: HashMap<u32, u64>,
    refreshing: HashSet<String>,
}

/// Per-shim collections service state (in-memory documents, source-page cache, push sequences).
/// The durable documents and cache rows live in the injected redb store.
pub struct CollectionsState {
    store: Option<Arc<Store>>,
    inner: Mutex<Inner>,
    /// Serialises durable mutation sequences (local save vs pull apply) so memory and redb can
    /// never disagree about which document won.
    io_lock: Mutex<()>,
}

impl CollectionsState {
    pub fn open(store: Option<Arc<Store>>) -> CollectionsState {
        CollectionsState { store, inner: Mutex::new(Inner::default()), io_lock: Mutex::new(()) }
    }

    fn cache_get(&self, key: &str) -> Option<SourcePage> {
        {
            let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if let Some((_, page)) = g.pages.get(key) {
                return Some(page.clone());
            }
        }
        let store = self.store.as_deref()?;
        let bytes = store.cache_get(plx_nuvio_store::NuvioCache::CollectionPages, key)?;
        let page: SourcePage = serde_json::from_slice(&bytes).ok()?;
        self.cache_insert(key.to_string(), page.clone());
        Some(page)
    }

    fn cache_put(&self, key: &str, page: SourcePage) {
        if let Ok(bytes) = serde_json::to_vec(&page) {
            if let Some(store) = self.store.as_deref() {
                let _ = store.cache_put(
                    plx_nuvio_store::NuvioCache::CollectionPages,
                    key,
                    SOURCE_DURABLE_TTL,
                    &bytes,
                );
            }
        }
        self.cache_insert(key.to_string(), page);
    }

    fn cache_insert(&self, key: String, page: SourcePage) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if !g.pages.contains_key(&key) && g.pages.len() >= CACHED_SOURCE_ENTRIES {
            if let Some(oldest) =
                g.pages.iter().min_by_key(|(_, (seq, _))| *seq).map(|(k, _)| k.clone())
            {
                g.pages.remove(&oldest);
            }
        }
        let seq = g.next_seq;
        g.next_seq += 1;
        g.pages.insert(key, (seq, page));
    }

    fn remove_cached_prefix(&self, prefix: &str) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.pages.retain(|key, _| !key.starts_with(prefix));
        g.refreshing.retain(|key| !key.starts_with(prefix));
    }
}

fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

fn outbox_key(profile: u32) -> String {
    format!("profile_collections_outbox:{profile}")
}

fn pull_stamp_key(profile: u32) -> String {
    format!("account_collections_pulled_at:{profile}")
}

/// Exponential push retry delay: one minute, doubling, capped at thirty minutes.
pub fn push_backoff_ms(attempts: u32) -> i64 {
    let shift = attempts.saturating_sub(1).min(10);
    OUTBOX_BACKOFF_BASE_MS
        .saturating_mul(1i64 << shift)
        .min(OUTBOX_BACKOFF_CEILING_MS)
}

fn read_outbox(store: &Store, profile: u32) -> Option<CollectionsOutbox> {
    store
        .get(Table::InstallPrefs, &outbox_key(profile))
        .and_then(|bytes| serde_json::from_slice::<CollectionsOutbox>(&bytes).ok())
}

fn write_outbox(store: &Store, profile: u32, record: &CollectionsOutbox) -> Result<(), String> {
    let bytes = serde_json::to_vec(record).map_err(|e| e.to_string())?;
    store.put(Table::InstallPrefs, &outbox_key(profile), &bytes)
}

fn write_pull_stamp(store: Option<&Store>, profile: u32, at: i64) {
    if let Some(store) = store {
        let _ = store.put(Table::InstallPrefs, &pull_stamp_key(profile), at.to_string().as_bytes());
    }
}

fn read_pull_stamp(store: Option<&Store>, profile: u32) -> Option<i64> {
    store?
        .get(Table::InstallPrefs, &pull_stamp_key(profile))
        .and_then(|b| String::from_utf8(b).ok())
        .and_then(|s| s.parse::<i64>().ok())
}

fn safe_account_error(error: &plx_stremio::model::Error) -> String {
    match error {
        plx_stremio::model::Error::Network => "network error".into(),
        plx_stremio::model::Error::Status(code) => format!("status {code}"),
        plx_stremio::model::Error::Parse(_) => "invalid response".into(),
        plx_stremio::model::Error::NoAddon => "not available".into(),
    }
}

/// One profile's in-memory collections, loading the durable row on first access.
pub fn collections_for_profile(shim: &Shim, profile: u32) -> Vec<Collection> {
    if profile == 0 {
        return Vec::new();
    }
    {
        let inner = shim.collections.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = inner.profiles.get(&profile).filter(|entry| entry.loaded) {
            return entry.collections.clone();
        }
    }
    let loaded = match shim.store() {
        Some(store) => match load_collections(store, profile) {
            Ok(Some(docs)) => docs,
            Ok(None) => Vec::new(),
            Err(error) => {
                plx_base::eventlog::log(&format!(
                    "nuvio collections: durable row for profile {profile} could not be read: {error}"
                ));
                Vec::new()
            }
        },
        None => Vec::new(),
    };
    let mut inner = shim.collections.inner.lock().unwrap_or_else(|e| e.into_inner());
    let entry = inner.profiles.entry(profile).or_default();
    if !entry.loaded {
        entry.loaded = true;
        entry.collections = loaded;
    }
    entry.collections.clone()
}

fn profile_snapshot(shim: &Shim, profile: u32) -> (Vec<Collection>, u64, u64) {
    collections_for_profile(shim, profile);
    let inner = shim.collections.inner.lock().unwrap_or_else(|e| e.into_inner());
    match inner.profiles.get(&profile) {
        Some(entry) => (entry.collections.clone(), entry.revision, entry.generation),
        None => (Vec::new(), 0, 0),
    }
}

/// The stable Home prefs key for a collection row.
pub fn collection_home_key(collection_id: &str) -> String {
    format!("collection_{collection_id}")
}

/// Active-profile collection rows that Settings > Home catalogues lists alongside addon
/// catalogues: `(key, title, addon label)` for non-empty collections.
pub fn home_collection_rows(shim: &Shim, profile: u32) -> Vec<(String, String, String)> {
    collections_for_profile(shim, profile)
        .into_iter()
        .filter(|collection| !collection.folders.is_empty())
        .map(|collection| {
            (collection_home_key(&collection.id), collection.title, "Collections".to_string())
        })
        .collect()
}

// ---- account sync workers ---------------------------------------------------------------------

/// Install a profile's collections on load/switch and run the background outbox drain + pull.
pub fn profile_loaded(shim: &Arc<Shim>, profile: u32) {
    let _ = collections_for_profile(shim, profile);
    if shim.is_synthetic() || !shim.account.signed_in() {
        return;
    }
    let me = shim.clone();
    let spawned = std::thread::Builder::new()
        .name("pmsshim-collections".into())
        .spawn(move || {
            let _guard = me.worker_guard();
            drain_outbox(&me, profile);
            pull_profile(&me, profile, false);
        });
    if spawned.is_err() {
        plx_base::eventlog::log("nuvio collections: profile worker spawn refused");
    }
}

/// Foreground revalidation: replay a due outbox op, then force a pull so edits made on another
/// device land without waiting out the passive pull window.
pub fn foreground(shim: &Arc<Shim>) {
    if shim.is_synthetic() || !shim.account.signed_in() {
        return;
    }
    let profile = shim.account.active_index();
    let _ = collections_for_profile(shim, profile);
    let me = shim.clone();
    let spawned = std::thread::Builder::new()
        .name("pmsshim-collections-fg".into())
        .spawn(move || {
            let _guard = me.worker_guard();
            drain_outbox(&me, profile);
            pull_profile(&me, profile, true);
        });
    if spawned.is_err() {
        plx_base::eventlog::log("nuvio collections: foreground worker spawn refused");
    }
}

/// Persist a local edit with write + read-back verification, update the profile's in-memory
/// revision, record the durable push outbox and schedule the debounced push.
pub fn save_local(
    shim: &Arc<Shim>,
    profile: u32,
    docs: Vec<Collection>,
) -> Result<(), String> {
    if profile == 0 {
        return Err("invalid collections profile".into());
    }
    let _io = shim.collections.io_lock.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(store) = shim.store() {
        save_collections(store, profile, &docs)?;
    }
    let revision = {
        let mut inner = shim.collections.inner.lock().unwrap_or_else(|e| e.into_inner());
        let entry = inner.profiles.entry(profile).or_default();
        entry.loaded = true;
        entry.collections = docs;
        entry.revision += 1;
        entry.generation += 1;
        entry.revision
    };
    if let Some(store) = shim.store() {
        let record = CollectionsOutbox {
            pending: true,
            attempts: 0,
            next_attempt_ms: 0,
            revision,
        };
        if let Err(error) = write_outbox(store, profile, &record) {
            plx_base::eventlog::log(&format!(
                "nuvio collections: outbox write failed for profile {profile}: {error}"
            ));
        }
    }
    drop(_io);
    shim.bump_content();
    shim.notify_collections_changed();
    if !shim.is_synthetic() && shim.account.signed_in() {
        schedule_debounced_push(shim, profile);
    }
    Ok(())
}

fn schedule_debounced_push(shim: &Arc<Shim>, profile: u32) {
    let token = {
        let mut inner = shim.collections.inner.lock().unwrap_or_else(|e| e.into_inner());
        let seq = inner.push_seq.entry(profile).or_insert(0);
        *seq += 1;
        *seq
    };
    let me = shim.clone();
    let spawned = std::thread::Builder::new()
        .name("pmsshim-collections-push".into())
        .spawn(move || {
            let _guard = me.worker_guard();
            std::thread::sleep(PUSH_DEBOUNCE);
            let current = {
                let inner = me.collections.inner.lock().unwrap_or_else(|e| e.into_inner());
                inner.push_seq.get(&profile).copied() == Some(token)
            };
            if current {
                let _ = do_push(&me, profile);
            }
        });
    if spawned.is_err() {
        plx_base::eventlog::log("nuvio collections: push worker spawn refused");
    }
}

fn drain_outbox(shim: &Arc<Shim>, profile: u32) -> bool {
    if shim.is_synthetic() || !shim.account.signed_in() {
        return false;
    }
    let Some(store) = shim.store() else { return false };
    let Some(record) = read_outbox(store, profile) else { return false };
    if !record.pending || now_ms() < record.next_attempt_ms {
        return false;
    }
    do_push(shim, profile)
}

fn clear_outbox_after_success(store: &Store, profile: u32, pushed_revision: u64) {
    let newer = read_outbox(store, profile).is_some_and(|record| record.revision > pushed_revision);
    if !newer {
        if let Err(error) = store.remove(Table::InstallPrefs, &outbox_key(profile)) {
            plx_base::eventlog::log(&format!(
                "nuvio collections: outbox clear failed for profile {profile}: {error}"
            ));
        }
    }
}

fn record_push_failure(store: &Store, profile: u32, revision: u64, now_ms: i64) {
    let mut record = read_outbox(store, profile).unwrap_or(CollectionsOutbox {
        pending: true,
        attempts: 0,
        next_attempt_ms: 0,
        revision,
    });
    record.pending = true;
    record.attempts = record.attempts.saturating_add(1);
    record.next_attempt_ms = now_ms.saturating_add(push_backoff_ms(record.attempts));
    record.revision = record.revision.max(revision);
    if let Err(write_error) = write_outbox(store, profile, &record) {
        plx_base::eventlog::log(&format!(
            "nuvio collections: outbox update failed for profile {profile}: {write_error}"
        ));
    }
}

fn do_push(shim: &Arc<Shim>, profile: u32) -> bool {
    if shim.is_synthetic() || !shim.account.signed_in() {
        return false;
    }
    let Some(session) = shim.account.session() else { return false };
    let store = shim.store();
    if let Some(store) = store {
        if !read_outbox(store, profile).is_some_and(|record| record.pending) {
            return false;
        }
    }
    let (docs, revision, _) = profile_snapshot(shim, profile);
    match plx_stremio::nuvio::push_collections(&session, &profile.to_string(), &docs) {
        Ok(()) => {
            if let Some(store) = store {
                clear_outbox_after_success(store, profile, revision);
            }
            plx_base::eventlog::log(&format!("nuvio collections: push landed for profile {profile}"));
            true
        }
        Err(error) => {
            if let Some(store) = store {
                record_push_failure(store, profile, revision, now_ms());
            }
            plx_base::eventlog::log(&format!(
                "nuvio collections: push failed for profile {profile}: {}",
                safe_account_error(&error)
            ));
            false
        }
    }
}

fn pull_profile(shim: &Arc<Shim>, profile: u32, force: bool) -> bool {
    if shim.is_synthetic() || !shim.account.signed_in() {
        return false;
    }
    let Some(session) = shim.account.session() else { return false };
    let _ = collections_for_profile(shim, profile);
    {
        let mut inner = shim.collections.inner.lock().unwrap_or_else(|e| e.into_inner());
        let entry = inner.profiles.entry(profile).or_default();
        if entry.pulling {
            return false;
        }
        entry.pulling = true;
    }
    let result = pull_profile_inner(shim, profile, force, &session);
    {
        let mut inner = shim.collections.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = inner.profiles.get_mut(&profile) {
            entry.pulling = false;
        }
    }
    result
}

fn pull_profile_inner(
    shim: &Arc<Shim>,
    profile: u32,
    force: bool,
    session: &plx_stremio::nuvio::Session,
) -> bool {
    let store = shim.store();
    let now = crate::shim_store::now_secs();
    let last = read_pull_stamp(store, profile);
    if !force && last.is_some_and(|at| now.saturating_sub(at) < PULL_TTL_SECS) {
        return false;
    }
    if store.is_some_and(|store| read_outbox(store, profile).is_some_and(|record| record.pending)) {
        // Local edits are still in flight: never apply a remote document over them.
        return false;
    }
    let (_, _, generation) = profile_snapshot(shim, profile);
    let remote = match plx_stremio::nuvio::pull_collections(session, &profile.to_string()) {
        Ok(Some(remote)) => remote,
        Ok(None) => {
            write_pull_stamp(store, profile, now);
            return false;
        }
        Err(error) => {
            plx_base::eventlog::log(&format!(
                "nuvio collections: pull failed for profile {profile}: {}",
                safe_account_error(&error)
            ));
            return false;
        }
    };
    let local = collections_for_profile(shim, profile);
    if remote.is_empty() && !local.is_empty() {
        // Empty remote never wipes a non-empty local set.
        write_pull_stamp(store, profile, now);
        return false;
    }
    if remote == local {
        write_pull_stamp(store, profile, now);
        return false;
    }
    let _io = shim.collections.io_lock.lock().unwrap_or_else(|e| e.into_inner());
    let still_current = {
        let inner = shim.collections.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.profiles.get(&profile).is_none_or(|entry| entry.generation == generation)
    };
    let pending = store
        .and_then(|store| read_outbox(store, profile))
        .is_some_and(|record| record.pending);
    if !still_current || pending {
        return false;
    }
    if let Some(store) = store {
        if let Err(error) = save_collections(store, profile, &remote) {
            plx_base::eventlog::log(&format!(
                "nuvio collections: pulled document could not be saved for profile {profile}: {error}"
            ));
            return false;
        }
    }
    {
        let mut inner = shim.collections.inner.lock().unwrap_or_else(|e| e.into_inner());
        let entry = inner.profiles.entry(profile).or_default();
        entry.loaded = true;
        entry.collections = remote.clone();
        entry.revision += 1;
        entry.generation += 1;
    }
    write_pull_stamp(store, profile, now);
    drop(_io);
    shim.bump_content();
    shim.notify_collections_changed();
    plx_base::eventlog::log(&format!(
        "nuvio collections: pulled {} collection(s) for profile {profile}",
        remote.len()
    ));
    true
}

/// Drop one deleted profile's in-memory state, durable document, outbox, stamp and cached pages.
pub fn forget_profile(shim: &Shim, profile: u32) {
    {
        let mut inner = shim.collections.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.profiles.remove(&profile);
        inner.push_seq.remove(&profile);
    }
    let prefix = format!("{profile}\u{0}");
    shim.collections.remove_cached_prefix(&prefix);
    if let Some(store) = shim.store() {
        let _ = delete_collections(store, profile);
        let _ = store.remove(Table::InstallPrefs, &outbox_key(profile));
        let _ = store.remove(Table::InstallPrefs, &pull_stamp_key(profile));
        for (key, _) in store.list(Table::CollectionCache) {
            if key.starts_with(&prefix) {
                let _ = store.remove(Table::CollectionCache, &key);
            }
        }
    }
}

// ---- manager / editor control seam (fork-owned) ----------------------------------------------

/// The manager/editor snapshot for the active profile: canonical collections array, revision,
/// durable outbox state and the enabled installed addon catalogs for the addon picker.
pub fn manager_snapshot(shim: &Shim) -> Value {
    let profile = shim.account.active_index();
    let (docs, revision, _) = profile_snapshot(shim, profile);
    let pending_push = shim
        .store()
        .and_then(|store| read_outbox(store, profile))
        .is_some_and(|record| record.pending);
    let pulled_at = read_pull_stamp(shim.store(), profile);
    let catalogs: Vec<Value> = shim
        .addon_backend()
        .collection_addon_catalogs()
        .into_iter()
        .map(|row| {
            json!({
                "addonId": row.addon_id,
                "addonName": row.addon_name,
                "addonBaseUrl": row.addon_base_url,
                "type": row.type_,
                "catalogId": row.catalog_id,
                "catalogName": row.catalog_name,
                "genres": row.genres,
            })
        })
        .collect();
    json!({
        "profile": profile,
        "revision": revision,
        "pendingPush": pending_push,
        "pulledAt": pulled_at,
        "collections": collections::canonical_value(&docs),
        "catalogs": catalogs,
    })
}

/// Save one collection from the editor (append when `index` is `None`, replace otherwise). The
/// document is validated with the Android editor contract before any durable write; existing
/// unknown fields survive because the draft is the raw JSON object being edited.
pub fn manager_save(shim: &Arc<Shim>, index: Option<usize>, value: Value) -> Result<(), String> {
    let profile = shim.account.active_index();
    profile_ok(profile)?;
    let parsed = collections::validate_collections_value(&json!([value]))?;
    let collection = parsed
        .into_iter()
        .next()
        .ok_or_else(|| "Collection is invalid".to_string())?;
    let mut docs = collections_for_profile(shim, profile);
    match index {
        Some(slot) => {
            if slot >= docs.len() {
                return Err("Collection not found".into());
            }
            if docs
                .iter()
                .enumerate()
                .any(|(i, other)| i != slot && other.id == collection.id)
            {
                return Err(format!("Collection id '{}' is already in use", collection.id));
            }
            docs[slot] = collection;
        }
        None => {
            if docs.iter().any(|other| other.id == collection.id) {
                return Err(format!("Collection id '{}' is already in use", collection.id));
            }
            docs.push(collection);
        }
    }
    save_local(shim, profile, docs)
}

/// Delete one collection from the active profile's document.
pub fn manager_delete(shim: &Arc<Shim>, index: usize) -> Result<(), String> {
    let profile = shim.account.active_index();
    let mut docs = collections_for_profile(shim, profile);
    if index >= docs.len() {
        return Err("Collection not found".into());
    }
    docs.remove(index);
    save_local(shim, profile, docs)
}

/// Reorder one collection inside the active profile's document (moving `from` to `to`).
pub fn manager_reorder(shim: &Arc<Shim>, from: usize, to: usize) -> Result<(), String> {
    let profile = shim.account.active_index();
    let mut docs = collections_for_profile(shim, profile);
    if from >= docs.len() || to >= docs.len() {
        return Err("Collection not found".into());
    }
    if from != to {
        let item = docs.remove(from);
        docs.insert(to, item);
    }
    save_local(shim, profile, docs)
}

/// Replace the active profile's document with a JSON import validated by the Android contract.
pub fn manager_import_json(shim: &Arc<Shim>, json: &str) -> Result<(), String> {
    let profile = shim.account.active_index();
    let docs = collections::validate_collections_json(json)?;
    save_local(shim, profile, docs)
}

/// Opening the editor takes a fresh pull when the last pull is stale, unless local edits are still
/// in flight in the outbox. Runs on a control worker, never the frame thread.
pub fn edit_open(shim: &Arc<Shim>) {
    if shim.is_synthetic() || !shim.account.signed_in() {
        return;
    }
    let profile = shim.account.active_index();
    let _ = collections_for_profile(shim, profile);
    let _ = drain_outbox(shim, profile);
    let _ = pull_profile(shim, profile, true);
}

fn tmdb_lookup_error(error: plx_stremio::model::Error) -> String {
    match error {
        plx_stremio::model::Error::NoAddon => "TMDB source is not available".into(),
        other => format!("TMDB lookup failed: {other}"),
    }
}

fn trakt_lookup_error(error: plx_stremio::model::Error) -> String {
    match error {
        plx_stremio::model::Error::NoAddon => "Trakt source is not available".into(),
        other => trakt_fetch_error(&other),
    }
}

fn lookup_row(id: impl ToString, title: impl Into<String>, subtitle: impl Into<String>, image: Option<String>) -> Value {
    json!({
        "id": id.to_string(),
        "title": title.into(),
        "subtitle": subtitle.into(),
        "imageUrl": image.unwrap_or_default(),
    })
}

fn tmdb_image_path(path: Option<&str>, size: &str) -> Option<String> {
    let path = path?.trim();
    if !path.starts_with('/') {
        return None;
    }
    Some(format!(
        "{}/{size}{path}",
        plx_stremio::addons_tmdb::tmdb_image_base().trim_end_matches('/')
    ))
}

fn tmdb_import_title(
    client: &TmdbClient,
    source_type: &str,
    query: &str,
    lang: &str,
) -> Result<Vec<Value>, String> {
    use plx_stremio::collections::TmdbSourceType;
    let kind = TmdbSourceType::parse(source_type)
        .ok_or_else(|| "Invalid TMDB source type".to_string())?;
    let parsed_id = collections::parse_tmdb_id(query)
        .filter(|value| *value > 0)
        .ok_or_else(|| "Enter a TMDB ID or URL".to_string())?;
    let row = match kind {
        TmdbSourceType::List => {
            let list = client.list_details(parsed_id as u64, lang, 1).map_err(tmdb_lookup_error)?;
            lookup_row(
                parsed_id,
                list.name.unwrap_or_else(|| format!("List {parsed_id}")),
                "TMDB list",
                None,
            )
        }
        TmdbSourceType::Collection => {
            let c = client
                .collection_details_language(parsed_id as u64, lang)
                .map_err(tmdb_lookup_error)?;
            lookup_row(
                parsed_id,
                if c.name.trim().is_empty() { format!("Collection {parsed_id}") } else { c.name },
                "TMDB collection",
                tmdb_image_path(c.poster_path.as_deref(), "w500"),
            )
        }
        TmdbSourceType::Person | TmdbSourceType::Director => {
            let p = client
                .person_details_language(parsed_id as u64, lang)
                .map_err(tmdb_lookup_error)?;
            lookup_row(
                parsed_id,
                if p.name.trim().is_empty() { format!("Person {parsed_id}") } else { p.name },
                if kind == TmdbSourceType::Director { "TMDB director" } else { "TMDB person" },
                tmdb_image_path(p.profile_path.as_deref(), "w185"),
            )
        }
        TmdbSourceType::Company => {
            let c = client.company_details(parsed_id as u64).map_err(tmdb_lookup_error)?;
            lookup_row(
                parsed_id,
                c.name.unwrap_or_else(|| format!("Company {parsed_id}")),
                "TMDB company",
                tmdb_image_path(c.logo_path.as_deref(), "w300"),
            )
        }
        TmdbSourceType::Network => {
            let n = client.network_details(parsed_id as u64).map_err(tmdb_lookup_error)?;
            lookup_row(
                parsed_id,
                n.name.unwrap_or_else(|| format!("Network {parsed_id}")),
                "TMDB network",
                tmdb_image_path(n.logo_path.as_deref(), "w300"),
            )
        }
        TmdbSourceType::Discover => {
            return Err("Discover sources have no TMDB ID to import".into());
        }
    };
    Ok(vec![row])
}

fn tmdb_lookup_with(
    client: &TmdbClient,
    language: &str,
    kind: &str,
    query: &str,
) -> Result<Vec<Value>, String> {
    use plx_stremio::collections::MediaType;
    match kind {
        "tmdb:search:company" => client
            .search_companies(query)
            .map(|rows| {
                rows.into_iter()
                    .map(|r| {
                        lookup_row(
                            r.id,
                            r.name.unwrap_or_else(|| format!("Company {}", r.id)),
                            "TMDB company",
                            tmdb_image_path(r.logo_path.as_deref(), "w300"),
                        )
                    })
                    .collect()
            })
            .map_err(tmdb_lookup_error),
        "tmdb:search:collection" => client
            .search_collections(query, language)
            .map(|rows| {
                rows.into_iter()
                    .map(|r| {
                        lookup_row(
                            r.id,
                            r.name.unwrap_or_else(|| format!("Collection {}", r.id)),
                            "TMDB collection",
                            tmdb_image_path(r.poster_path.as_deref(), "w500"),
                        )
                    })
                    .collect()
            })
            .map_err(tmdb_lookup_error),
        "tmdb:search:keyword" => client
            .search_keywords(query)
            .map(|rows| {
                rows.into_iter()
                    .map(|r| {
                        let title = r.name.unwrap_or_default();
                        let title = if title.trim().is_empty() {
                            format!("Keyword {}", r.id)
                        } else {
                            title
                        };
                        lookup_row(r.id, title, "TMDB keyword", None)
                    })
                    .collect()
            })
            .map_err(tmdb_lookup_error),
        "tmdb:search:person" => client
            .search_people(query, language)
            .map(|rows| {
                rows.into_iter()
                    .map(|r| {
                        lookup_row(
                            r.id,
                            if r.name.trim().is_empty() { format!("Person {}", r.id) } else { r.name },
                            "TMDB person",
                            tmdb_image_path(r.profile_path.as_deref(), "w185"),
                        )
                    })
                    .collect()
            })
            .map_err(tmdb_lookup_error),
        "tmdb:genres:movie" | "tmdb:genres:tv" => {
            let media_type = if kind.ends_with(":tv") { MediaType::Tv } else { MediaType::Movie };
            client
                .genres(media_type, language)
                .map(|rows| {
                    rows.into_iter()
                        .map(|g| lookup_row(g.id, g.name, "TMDB genre", None))
                        .collect()
                })
                .map_err(tmdb_lookup_error)
        }
        other if other.starts_with("tmdb:import:") => {
            let source_type = other.trim_start_matches("tmdb:import:");
            tmdb_import_title(client, source_type, query, language)
        }
        _ => Err("Unsupported TMDB lookup".into()),
    }
}

fn trakt_lookup_with(client: &TraktClient, kind: &str, query: &str) -> Result<Vec<Value>, String> {
    let rows = match kind {
        "trakt:search" => client.search_lists(query),
        "trakt:trending" => client.trending_lists(),
        "trakt:popular" => client.popular_lists(),
        "trakt:import" => client.list_import_metadata(query).map(|meta| {
            vec![plx_stremio::trakt::TraktListSearchResult {
                trakt_list_id: meta.trakt_list_id,
                title: meta.title.unwrap_or_else(|| format!("List {}", meta.trakt_list_id)),
                subtitle: "Trakt public list".into(),
                cover_image_url: meta.cover_image_url,
                sort_by: None,
                sort_how: None,
            }]
        }),
        _ => return Err("Unsupported Trakt lookup".into()),
    }
    .map_err(trakt_lookup_error)?;
    Ok(rows
        .into_iter()
        .map(|row| {
            let subtitle = if row.subtitle.trim().is_empty() {
                "Trakt public list".to_string()
            } else {
                row.subtitle
            };
            lookup_row(row.trakt_list_id, row.title, subtitle, row.cover_image_url)
        })
        .collect())
}

/// Editor metadata/search lookup over TMDB or Trakt. Synchronous: the application runs it on a
/// worker and publishes the answer into the picker's cached view.
pub fn editor_lookup(shim: &Shim, kind: &str, query: &str) -> Result<Vec<Value>, String> {
    if kind.starts_with("tmdb:") {
        let Some(client) = TmdbClient::from_env() else {
            return Err("TMDB source is not available".into());
        };
        tmdb_lookup_with(&client, &shim.account.tmdb_language(), kind, query)
    } else if kind.starts_with("trakt:") {
        let Some(client) = TraktClient::from_env() else {
            return Err("Trakt source is not available".into());
        };
        trakt_lookup_with(&client, kind, query)
    } else {
        Err("Unsupported lookup".into())
    }
}

// ---- source resolution, cache and folder paging ----------------------------------------------

fn addon_fingerprint_key(shim: &Shim) -> String {
    let fp = shim.addon_backend().addons_fingerprint();
    let mut hash: u64 = 0xcbf29ce484222325;
    for (url, enabled) in fp {
        for byte in url.as_bytes().iter().chain(std::iter::once(&u8::from(enabled))) {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x100000001b3);
        }
    }
    format!("{hash:016x}")
}

/// Official tab label: addon catalog name (or source title/name/id fallbacks) plus ` · genre`.
pub fn source_label(source: &CollectionSource, catalog_name: Option<&str>) -> String {
    match source {
        CollectionSource::Addon(addon) => {
            let base = catalog_name
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .or_else(|| addon.catalog_name.as_deref().map(str::trim).filter(|name| !name.is_empty()))
                .or_else(|| Some(addon.title.trim()).filter(|title| !title.is_empty()))
                .or_else(|| Some(addon.catalog_id.trim()).filter(|id| !id.is_empty()))
                .unwrap_or("Catalog");
            match addon.genre.as_deref().map(str::trim).filter(|genre| !genre.is_empty()) {
                Some(genre) => format!("{base} · {genre}"),
                None => base.to_string(),
            }
        }
        CollectionSource::Tmdb(tmdb) => {
            if tmdb.title.trim().is_empty() {
                tmdb.source_type.default_title().to_string()
            } else {
                tmdb.title.trim().to_string()
            }
        }
        CollectionSource::Trakt(trakt) => {
            if trakt.title.trim().is_empty() {
                format!("List {}", trakt.trakt_list_id)
            } else {
                trakt.title.trim().to_string()
            }
        }
    }
}

#[derive(Clone)]
struct SourceAnswer {
    label: String,
    page: Option<SourcePage>,
    error: Option<String>,
}

fn fetch_source_uncached(
    shim: &Shim,
    source: &CollectionSource,
    page: u32,
) -> Result<SourcePage, (String, String)> {
    match source {
        CollectionSource::Addon(addon) => {
            match shim.addon_backend().collection_addon_page(
                &addon.addon_id,
                addon.addon_base_url.as_deref(),
                &addon.type_,
                &addon.catalog_id,
                addon.genre.as_deref(),
                page,
            ) {
                Ok(resolved) => {
                    let label = source_label(source, resolved.catalog_name.as_deref());
                    let skip_step = if resolved.skip_step > 0 { resolved.skip_step } else { 100 };
                    let skip = page.max(1).saturating_sub(1).saturating_mul(skip_step);
                    let has_more = resolved.supports_skip && !resolved.items.is_empty();
                    let next_skip = if has_more {
                        skip.saturating_add(resolved.items.len() as u32)
                    } else {
                        skip
                    };
                    Ok(SourcePage {
                        items: resolved.items,
                        has_more,
                        next_skip,
                        skip_step,
                        supports_skip: resolved.supports_skip,
                        at: crate::shim_store::now_secs(),
                        label,
                    })
                }
                Err(error) => {
                    if matches!(error.as_str(), "Addon not found" | "Catalog not found") {
                        if let Some(plan) = native_tmdb_plan(addon) {
                            return match fetch_native_tmdb_source_page(shim, &plan, page) {
                                Ok(page) => Ok(page),
                                Err(fallback_error) => Err((source_label(source, None), fallback_error)),
                            };
                        }
                    }
                    Err((source_label(source, None), error))
                }
            }
        }
        CollectionSource::Tmdb(tmdb) => {
            fetch_tmdb_source_page(shim, tmdb, page).map_err(|error| (source_label(source, None), error))
        }
        CollectionSource::Trakt(trakt) => {
            fetch_trakt_source_page(trakt, page)
                .map_err(|error| (source_label(source, None), error))
        }
    }
}

/// Calendar date (`YYYY-MM-DD`) for a number of days since the Unix epoch. Pure, so the network
/// source's upper date bound is testable without a clock.
fn utc_date_from_days(days: i64) -> String {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}-{m:02}-{d:02}")
}

fn current_utc_date() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0);
    utc_date_from_days(secs.div_euclid(86_400))
}

fn tmdb_source_label(source: &TmdbSource) -> String {
    source_label(&CollectionSource::Tmdb(source.clone()), None)
}

fn tmdb_missing_id_message(source_type: TmdbSourceType) -> String {
    match source_type {
        TmdbSourceType::List => "TMDB list id is missing",
        TmdbSourceType::Collection => "TMDB collection id is missing",
        TmdbSourceType::Person | TmdbSourceType::Director => "TMDB person id is missing",
        TmdbSourceType::Company => "TMDB company id is missing",
        TmdbSourceType::Network => "TMDB network id is missing",
        TmdbSourceType::Discover => "TMDB discover source has no id",
    }
    .to_string()
}

fn tmdb_fetch_error(error: impl std::fmt::Display) -> String {
    format!("Could not load TMDB source: {error}")
}

fn tmdb_source_page(
    source: &TmdbSource,
    page_number: u32,
    has_more: bool,
    items: Vec<MetaPreview>,
) -> SourcePage {
    let page = page_number.max(1);
    let skip_step = 20u32;
    let skip = page.saturating_sub(1).saturating_mul(skip_step);
    let next_skip = if has_more { skip.saturating_add(skip_step) } else { skip };
    SourcePage {
        items,
        has_more,
        next_skip,
        skip_step,
        supports_skip: has_more,
        at: crate::shim_store::now_secs(),
        label: tmdb_source_label(source),
    }
}

/// Resolve one TMDB collection source page against an explicit client/language/today, so the
/// resolver can be graded with a local fixture and a fixed date.
fn fetch_tmdb_page_with(
    client: &TmdbClient,
    source: &TmdbSource,
    page: u32,
    language: &str,
    today: &str,
) -> Result<SourcePage, String> {
    let page = page.max(1);
    match source.source_type {
        TmdbSourceType::List => {
            let id = source.tmdb_id.filter(|id| *id > 0).ok_or_else(|| {
                tmdb_missing_id_message(TmdbSourceType::List)
            })?;
            let response = client
                .list_details(id as u64, language, page)
                .map_err(tmdb_fetch_error)?;
            let current = response.page.unwrap_or(page);
            let total = response.total_pages.unwrap_or(current);
            let has_more = current < total;
            let items = collections::tmdb_list_previews(&response, source);
            Ok(tmdb_source_page(source, current, has_more, items))
        }
        TmdbSourceType::Collection => {
            let id = source.tmdb_id.filter(|id| *id > 0).ok_or_else(|| {
                tmdb_missing_id_message(TmdbSourceType::Collection)
            })?;
            let collection = client
                .collection_details_language(id as u64, language)
                .map_err(tmdb_fetch_error)?;
            let items = collections::tmdb_collection_previews(&collection, source);
            Ok(tmdb_source_page(source, 1, false, items))
        }
        TmdbSourceType::Person | TmdbSourceType::Director => {
            let id = source.tmdb_id.filter(|id| *id > 0).ok_or_else(|| {
                tmdb_missing_id_message(source.source_type)
            })?;
            let credits = client
                .person_career_language(id as u64, language)
                .map_err(tmdb_fetch_error)?;
            let items = collections::tmdb_person_previews(&credits, source);
            Ok(tmdb_source_page(source, 1, false, items))
        }
        TmdbSourceType::Company | TmdbSourceType::Network | TmdbSourceType::Discover => {
            if matches!(source.source_type, TmdbSourceType::Company | TmdbSourceType::Network)
                && source.tmdb_id.is_none_or(|id| id <= 0)
            {
                return Err(tmdb_missing_id_message(source.source_type));
            }
            let media_type = collections::tmdb_discover_media_type(source);
            let params = collections::tmdb_discover_params(source, language, page, today);
            let response = client.discover(media_type, &params).map_err(tmdb_fetch_error)?;
            let current = response.page.unwrap_or(page);
            let total = response.total_pages.unwrap_or(current);
            let items = collections::tmdb_discover_previews(&response, source);
            let has_more = current < total && !items.is_empty();
            Ok(tmdb_source_page(source, current, has_more, items))
        }
    }
}

fn fetch_tmdb_source_page(shim: &Shim, source: &TmdbSource, page: u32) -> Result<SourcePage, String> {
    let Some(client) = TmdbClient::from_env() else {
        return Err("TMDB source is not available".into());
    };
    let language = shim.account.tmdb_language();
    let today = current_utc_date();
    fetch_tmdb_page_with(&client, source, page, &language, &today)
}

/// Native TMDB fallback for AIO Metadata catalog sources (`tmdb.*`, the pack's `trakt.*`
/// recommendations and `mal.*` anime rails) when the addon is not installed or does not expose
/// the catalog. These catalogue ids encode their discover filter in the id itself; mapping them
/// to the existing TMDB client lets collection folders keep working without AIO Metadata.
#[derive(Clone)]
enum NativeTmdbEndpoint {
    Discover,
    Trending,
}

#[derive(Clone)]
struct NativeTmdbPlan {
    media_type: MediaType,
    source: TmdbSource,
    endpoint: NativeTmdbEndpoint,
    /// Extra discover parameters not represented by `TmdbFilters` (runtime bounds).
    extra_params: Vec<(&'static str, String)>,
}

fn title_from_slug(slug: &str) -> String {
    let special = |s: &str| -> Option<String> {
        Some(match s {
            "netflix" => "Netflix",
            "disney-plus" => "Disney Plus",
            "prime-video" => "Prime Video",
            "apple-tv" => "Apple TV",
            "hbo-max" => "HBO Max",
            "jiohotstar" => "JioHotstar",
            "k-drama" => "K-Drama",
            "tv-movie" => "TV Movie",
            "sci-fi-fantasy" => "Sci-Fi & Fantasy",
            "action-adventure" => "Action & Adventure",
            "war-politics" => "War & Politics",
            "coming-of-age" => "Coming of Age",
            "romantic-comedy" => "Romantic Comedy",
            "time-travel" => "Time Travel",
            "martial-arts" => "Martial Arts",
            "treasure-hunt" => "Treasure Hunt",
            _ => return None,
        }
        .to_string())
    };
    if let Some(text) = special(slug) {
        return text;
    }
    slug.split(['-', '_'])
        .filter(|part| !part.is_empty())
        .map(|part| {
            let mut chars = part.chars();
            match chars.next() {
                Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

struct NativeProviderRule {
    movie_id: &'static str,
    series_id: &'static str,
    region: &'static str,
    movie_votes: i64,
    series_votes: i64,
}

fn native_provider(slug: &str) -> Option<NativeProviderRule> {
    Some(match slug {
        "netflix" => NativeProviderRule { movie_id: "8|1796|175", series_id: "8|1796|175", region: "US", movie_votes: 50, series_votes: 25 },
        "disney-plus" => NativeProviderRule { movie_id: "337", series_id: "337", region: "US", movie_votes: 50, series_votes: 25 },
        "prime-video" => NativeProviderRule { movie_id: "9|613|2100", series_id: "9|613|2100", region: "US", movie_votes: 50, series_votes: 25 },
        "apple-tv" => NativeProviderRule { movie_id: "350|2243", series_id: "350|2243", region: "US", movie_votes: 25, series_votes: 10 },
        "hbo-max" => NativeProviderRule { movie_id: "1899|1825", series_id: "1899|1825", region: "US", movie_votes: 50, series_votes: 25 },
        "hulu" => NativeProviderRule { movie_id: "15", series_id: "15", region: "US", movie_votes: 50, series_votes: 25 },
        "paramount-plus" => NativeProviderRule { movie_id: "2303|2616|582|633", series_id: "2303|2616|582|633|1853", region: "US", movie_votes: 50, series_votes: 25 },
        "peacock" => NativeProviderRule { movie_id: "386|387", series_id: "386|387", region: "US", movie_votes: 25, series_votes: 10 },
        "crunchyroll" => NativeProviderRule { movie_id: "283|1968", series_id: "283|1968", region: "US", movie_votes: 25, series_votes: 10 },
        "discovery-plus" => NativeProviderRule { movie_id: "520|584", series_id: "520|584", region: "US", movie_votes: 0, series_votes: 0 },
        "curiosity-stream" => NativeProviderRule { movie_id: "190|603|2060", series_id: "190|603|2060", region: "US", movie_votes: 0, series_votes: 0 },
        "jiohotstar" => NativeProviderRule { movie_id: "2336", series_id: "2336", region: "IN", movie_votes: 25, series_votes: 10 },
        "starz" => NativeProviderRule { movie_id: "43|1794|1855|634", series_id: "43|1794|1855|634", region: "US", movie_votes: 25, series_votes: 10 },
        "shudder" => NativeProviderRule { movie_id: "99|204|2049", series_id: "99|204|2049", region: "US", movie_votes: 10, series_votes: 0 },
        _ => return None,
    })
}

fn native_genre(media_type: MediaType, slug: &str) -> Option<(&'static str, i64, Option<f64>)> {
    Some(match (media_type, slug) {
        (MediaType::Movie, "action") => ("28", 50, None),
        (MediaType::Movie, "adventure") => ("12", 50, None),
        (MediaType::Movie, "animation") => ("16", 50, None),
        (MediaType::Movie, "comedy") => ("35", 50, None),
        (MediaType::Movie, "crime") => ("80", 50, None),
        (MediaType::Movie, "documentary") => ("99", 25, None),
        (MediaType::Movie, "drama") => ("18", 50, None),
        (MediaType::Movie, "family") => ("10751", 50, None),
        (MediaType::Movie, "fantasy") => ("14", 50, None),
        (MediaType::Movie, "history") => ("36", 25, None),
        (MediaType::Movie, "horror") => ("27", 50, None),
        (MediaType::Movie, "music") => ("10402", 25, None),
        (MediaType::Movie, "mystery") => ("9648", 50, None),
        (MediaType::Movie, "romance") => ("10749", 50, None),
        (MediaType::Movie, "science-fiction") => ("878", 50, None),
        (MediaType::Movie, "thriller") => ("53", 50, None),
        (MediaType::Movie, "tv-movie") => ("10770", 0, Some(5.0)),
        (MediaType::Movie, "war") => ("10752", 25, None),
        (MediaType::Movie, "western") => ("37", 25, None),
        (MediaType::Tv, "action-adventure") => ("10759", 25, None),
        (MediaType::Tv, "animation") => ("16", 25, None),
        (MediaType::Tv, "comedy") => ("35", 25, None),
        (MediaType::Tv, "crime") => ("80", 25, None),
        (MediaType::Tv, "documentary") => ("99", 10, None),
        (MediaType::Tv, "drama") => ("18", 25, None),
        (MediaType::Tv, "family") => ("10751", 25, None),
        (MediaType::Tv, "kids") => ("10762", 10, None),
        (MediaType::Tv, "mystery") => ("9648", 25, None),
        (MediaType::Tv, "news") => ("10763", 10, Some(5.0)),
        (MediaType::Tv, "reality") => ("10764", 10, None),
        (MediaType::Tv, "sci-fi-fantasy") => ("10765", 25, None),
        (MediaType::Tv, "soap") => ("10766", 10, Some(5.0)),
        (MediaType::Tv, "talk") => ("10767", 10, Some(5.0)),
        (MediaType::Tv, "war-politics") => ("10768", 10, None),
        (MediaType::Tv, "western") => ("37", 10, None),
        _ => return None,
    })
}

fn native_company(media_type: MediaType, slug: &str) -> Option<(&'static str, i64)> {
    Some(match (media_type, slug) {
        (MediaType::Movie, "cartoon-network") => ("176067|7899|274991", 10),
        (MediaType::Tv, "cartoon-network") => ("176067|7899|67225", 5),
        (MediaType::Movie, "dc") => ("184898|9993|429", 10),
        (MediaType::Tv, "dc") => ("184898|9993|429", 5),
        (MediaType::Movie, "dreamworks") => ("521", 10),
        (MediaType::Tv, "dreamworks") => ("42141", 5),
        (MediaType::Movie, "ghibli") => ("10342", 10),
        (MediaType::Tv, "ghibli") => ("10342", 1),
        (MediaType::Movie, "lucasfilm") => ("1|108270", 1),
        (MediaType::Tv, "lucasfilm") => ("1|108270", 1),
        (MediaType::Movie, "marvel") => ("420|13252|7505", 10),
        (MediaType::Tv, "marvel") => ("420|38679|13252|7505", 5),
        (MediaType::Movie, "nickelodeon") => ("2348|4859|5371", 5),
        (MediaType::Tv, "nickelodeon") => ("4859|5371|287101", 5),
        (MediaType::Movie, "pixar") => ("3", 10),
        (MediaType::Tv, "pixar") => ("3", 5),
        _ => return None,
    })
}

/// Theme rule from the AIO Metadata catalogue definition: `(keywords, movie genres, tv genres,
/// movie vote floor, tv vote floor, minimum rating)`.
fn native_theme(
    media_type: MediaType,
    slug: &str,
) -> Option<(&'static str, &'static str, &'static str, i64, i64, f64)> {
    Some(match slug {
        "time-travel" => ("4379|10854|186760", "878", "10765", 25, 10, 6.0),
        "revenge" => ("9748|232766|155244", "28|53", "18|80", 25, 10, 6.0),
        "spy" => ("470|5265|4289|4654|3637", "28|53", "10759|80", 25, 10, 6.0),
        "magic" => ("2343|177912|5147|40931|10821", "14", "10765", 25, 10, 6.0),
        "k-drama" => ("", "18", "18", 50, 25, 0.0),
        "treasure-hunt" => ("6956|208278|11088|215470|41586", "12|28", "10759", 25, 10, 6.0),
        "romantic-comedy" => ("371534|9799|169993|165301", "35|10749", "35", 25, 10, 6.0),
        "coming-of-age" => ("10683|2796|704|10049", "18", "18", 25, 10, 6.0),
        "superhero" => ("9715|155030|33637|158456", "28|878", "10759|10765", 25, 10, 6.0),
        "space" => ("9882|3801|252937|14626|161176", "878|12", "10765|10759", 25, 10, 6.0),
        "martial-arts" => ("779|780|3436|156159|156162|14731", "28", "10759", 25, 10, 6.0),
        "vampire" => ("3133|9259|342966|4978|185629", "27|14", "10765|18", 25, 10, 6.0),
        "satire" => (
            match media_type {
                MediaType::Movie => "8201|169086|11514|252201|362329",
                MediaType::Tv => "8201|252201|330180|233492|316143|350981|338198|322219|169086|350455|11514|233623|336694|332908|314618|356196|365613|361592|351302|362329",
            },
            "35",
            "35",
            25,
            10,
            6.0,
        ),
        _ => return None,
    })
}

fn native_decade(media_type: MediaType, slug: &str) -> Option<(String, String, i64, Option<f64>)> {
    let digits = slug.strip_suffix('s')?;
    if digits.len() != 4 || !digits.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let start: u32 = digits.parse().ok()?;
    let movie_votes = match start {
        2020 => 50,
        2010 => 50,
        2000 => 35,
        1990 => 25,
        1980 => 15,
        1970 => 10,
        1960 => 5,
        _ => 0,
    };
    let series_votes = match start {
        2020 => 25,
        2010 => 25,
        2000 => 15,
        1990 => 10,
        1980 => 5,
        _ => 0,
    };
    let (votes, avg) = match media_type {
        MediaType::Movie => (movie_votes, (start <= 1990).then_some(5.0)),
        MediaType::Tv => (series_votes, (start <= 1990).then_some(5.0)),
    };
    Some((format!("{start:04}-01-01"), format!("{:04}-12-31", start + 9), votes, avg))
}

fn native_world(media_type: MediaType, slug: &str) -> Option<(&'static str, &'static str)> {
    let _ = media_type;
    Some(match slug {
        "brazilian" => ("BR", "BR"),
        "chinese" => ("zh|cn", "CN"),
        "french" => ("fr", "FR"),
        "german" => ("de", "DE"),
        "indian" => ("IN", "IN"),
        "italian" => ("it", "IT"),
        "japanese" => ("ja", "JP"),
        "korean" => ("ko", "KR"),
        "latin-american" => ("AR|MX|CO|CL|PE|UY|PY|EC|VE|BO|CR|DO|GT|HN|NI|PA|SV|CU|PR", "MX"),
        "nordic" => ("SE|NO|DK|FI|IS", "SE"),
        "russian" => ("ru", "RU"),
        "spanish" => ("ES", "ES"),
        "turkish" => ("tr", "TR"),
        _ => return None,
    })
}

/// Map an AIO Metadata catalog source onto a native TMDB discover/list plan, when the id has a
/// known shape. Returns `None` for arbitrary addon catalogs so those still need their addon.
fn native_tmdb_plan(addon: &AddonSource) -> Option<NativeTmdbPlan> {
    let cid = addon.catalog_id.trim();
    let type_media = MediaType::from_api_str(&addon.type_);
    let mut filters = TmdbFilters::default();
    let mut extra_params: Vec<(&'static str, String)> = Vec::new();
    let mut sort_by = "popularity.desc".to_string();
    let mut endpoint = NativeTmdbEndpoint::Discover;
    let explicit_title = addon.title.trim().to_string().into_non_empty();

    let (media_type, label) = if cid == "tmdb.top" {
        sort_by = "primary_release_date.desc".into();
        filters.vote_count_gte = Some(50);
        (
            type_media.unwrap_or(MediaType::Movie),
            explicit_title.unwrap_or_else(|| "Popular".into()),
        )
    } else if cid == "tmdb.top_rated" {
        sort_by = "vote_average.desc".into();
        filters.vote_count_gte = Some(500);
        filters.without_genres = Some("99,10755".into());
        (
            type_media.unwrap_or(MediaType::Movie),
            explicit_title.unwrap_or_else(|| "Top Rated".into()),
        )
    } else if cid == "tmdb.trending" {
        endpoint = NativeTmdbEndpoint::Trending;
        (
            type_media.unwrap_or(MediaType::Movie),
            explicit_title.unwrap_or_else(|| "Trending".into()),
        )
    } else if cid.starts_with("trakt.recommendations.") {
        let media = if cid.ends_with(".shows") || cid.ends_with(".series") {
            MediaType::Tv
        } else {
            MediaType::Movie
        };
        let label = explicit_title.unwrap_or_else(|| "Recommended".into());
        let source = TmdbSource {
            source_type: TmdbSourceType::Discover,
            title: label.clone(),
            tmdb_id: None,
            media_type: media,
            sort_by,
            filters,
            extra: Default::default(),
        };
        return Some(NativeTmdbPlan {
            media_type: media,
            source,
            endpoint: NativeTmdbEndpoint::Trending,
            extra_params,
        });
    } else if cid.starts_with("tmdb.discover.") {
        let rest = cid.strip_prefix("tmdb.discover.")?;
        let mut parts = rest.splitn(3, '.');
        let media = match parts.next()? {
            "movie" => MediaType::Movie,
            "series" | "tv" => MediaType::Tv,
            _ => return None,
        };
        let category = parts.next()?;
        let slug = parts.next()?;
        let _ = type_media;
        match category {
            "streaming" => {
                let rule = native_provider(slug)?;
                let provider_id = match media {
                    MediaType::Movie => rule.movie_id,
                    MediaType::Tv => rule.series_id,
                };
                filters.with_watch_providers = Some(provider_id.into());
                filters.watch_region = Some(rule.region.into());
                filters.vote_count_gte = Some(match media {
                    MediaType::Movie => rule.movie_votes,
                    MediaType::Tv => rule.series_votes,
                });
                // The builder's streaming rails do not constrain monetization types.
                extra_params.push(("with_watch_monetization_types", String::new()));
            }
            "genres" => {
                let (id, votes, min_rating) = native_genre(media, slug)?;
                filters.with_genres = Some(id.into());
                filters.vote_count_gte = Some(votes);
                filters.vote_average_gte = min_rating;
            }
            "studios" => {
                let (companies, votes) = native_company(media, slug)?;
                filters.with_companies = Some(companies.into());
                filters.vote_count_gte = Some(votes);
            }
            "decades" => {
                let (gte, lte, votes, avg) = native_decade(media, slug)?;
                filters.release_date_gte = Some(gte);
                filters.release_date_lte = Some(lte);
                filters.vote_count_gte = Some(votes);
                filters.vote_average_gte = avg;
            }
            "theme" => {
                let (keywords, movie_genres, tv_genres, movie_votes, tv_votes, min_rating) =
                    native_theme(media, slug)?;
                let genres = match media {
                    MediaType::Movie => movie_genres,
                    MediaType::Tv => tv_genres,
                };
                if !keywords.is_empty() {
                    filters.with_keywords = Some(keywords.into());
                }
                filters.with_genres = Some(genres.into());
                filters.vote_count_gte = Some(match media {
                    MediaType::Movie => movie_votes,
                    MediaType::Tv => tv_votes,
                });
                if min_rating > 0.0 {
                    filters.vote_average_gte = Some(min_rating);
                }
                if slug == "k-drama" {
                    filters.with_original_language = Some("ko".into());
                    filters.with_origin_country = Some("KR".into());
                }
            }
            "runtime" => {
                let (gte, lte, votes) = match slug {
                    "short" => (None, Some(89), 25),
                    "standard" => (Some(90), Some(150), 25),
                    "long" => (Some(151), Some(180), 25),
                    "epic" => (Some(181), None, 10),
                    _ => return None,
                };
                if let Some(gte) = gte {
                    extra_params.push(("with_runtime.gte", gte.to_string()));
                }
                if let Some(lte) = lte {
                    extra_params.push(("with_runtime.lte", lte.to_string()));
                }
                filters.vote_count_gte = Some(votes);
                filters.vote_average_gte = Some(6.5);
            }
            "world" => {
                let (language_or_country, country) = native_world(media, slug)?;
                let is_lang = matches!(slug, "chinese" | "french" | "german" | "italian" | "japanese" | "korean" | "russian" | "turkish");
                if is_lang {
                    filters.with_original_language = Some(language_or_country.into());
                } else {
                    filters.with_origin_country = Some(language_or_country.into());
                }
                if slug == "chinese" && country != "" {
                    let _ = country;
                }
                sort_by = "primary_release_date.desc".into();
                filters.vote_count_gte = Some(10);
                filters.vote_average_gte = Some(5.5);
            }
            _ => return None,
        }
        if media == MediaType::Movie {
            extra_params.push(("with_release_type", "4|5|6".into()));
        } else {
            extra_params.push(("with_status", "0|3|4|5".into()));
        }
        (media, explicit_title.unwrap_or_else(|| title_from_slug(slug)))
    } else if cid.starts_with("mal.") {
        let media = if cid == "mal.top_movies" { MediaType::Movie } else { MediaType::Tv };
        filters.with_genres = Some("16".into());
        filters.with_original_language = Some("ja".into());
        match cid {
            "mal.80sDecade" | "mal.90sDecade" | "mal.00sDecade" | "mal.10sDecade" | "mal.20sDecade" => {
                let decade = match cid {
                    "mal.80sDecade" => "1980s",
                    "mal.90sDecade" => "1990s",
                    "mal.00sDecade" => "2000s",
                    "mal.10sDecade" => "2010s",
                    _ => "2020s",
                };
                let (gte, lte, votes, _) = native_decade(media, decade)?;
                filters.release_date_gte = Some(gte);
                filters.release_date_lte = Some(lte);
                filters.vote_count_gte = Some(votes.max(10));
            }
            "mal.top_anime" | "mal.top_movies" | "mal.top_series" | "mal.most_favorites" => {
                sort_by = "vote_average.desc".into();
                filters.vote_count_gte = Some(50);
            }
            _ => {}
        }
        let label = explicit_title.unwrap_or_else(|| "Anime".into());
        (media, label)
    } else {
        return None;
    };

    let source = TmdbSource {
        source_type: TmdbSourceType::Discover,
        title: label,
        tmdb_id: None,
        media_type,
        sort_by,
        filters,
        extra: Default::default(),
    };
    Some(NativeTmdbPlan { media_type, source, endpoint, extra_params })
}

trait IntoNonEmpty {
    fn into_non_empty(self) -> Option<String>;
}
impl IntoNonEmpty for String {
    fn into_non_empty(self) -> Option<String> {
        (!self.is_empty()).then_some(self)
    }
}

/// Fetch one page of a native TMDB fallback plan with an explicit client, language and date so
/// the mapping can be tested against a loopback TMDB fixture.
fn fetch_native_tmdb_page_with(
    client: &TmdbClient,
    plan: &NativeTmdbPlan,
    page: u32,
    language: &str,
    today: &str,
) -> Result<SourcePage, String> {
    let page = page.max(1);
    let response = match plan.endpoint {
        NativeTmdbEndpoint::Trending => client
            .trending(plan.media_type, language, page)
            .map_err(tmdb_fetch_error)?,
        NativeTmdbEndpoint::Discover => {
            let mut params = collections::tmdb_discover_params(&plan.source, language, page, today);
            for (key, value) in &plan.extra_params {
                params.retain(|(k, _)| k != key);
                if !value.is_empty() {
                    params.push((key, value.clone()));
                }
            }
            client.discover(plan.media_type, &params).map_err(tmdb_fetch_error)?
        }
    };
    let current = response.page.unwrap_or(page);
    let total = response.total_pages.unwrap_or(current);
    let items = collections::tmdb_discover_previews(&response, &plan.source);
    let has_more = current < total && !items.is_empty();
    Ok(tmdb_source_page(&plan.source, current, has_more, items))
}

fn fetch_native_tmdb_source_page(shim: &Shim, plan: &NativeTmdbPlan, page: u32) -> Result<SourcePage, String> {
    let Some(client) = TmdbClient::from_env() else {
        return Err("TMDB source is not available".into());
    };
    let language = shim.account.tmdb_language();
    let today = current_utc_date();
    fetch_native_tmdb_page_with(&client, plan, page, &language, &today)
}

/// Map a Trakt client failure to the user-facing source error string. 401/403/404 mean the list
/// is missing or private (Trakt returns 204 for some missing lists, mapped by the client to 404);
/// 429 is the rate limit. Other statuses retain the official "Could not load Trakt list (code)".
fn trakt_fetch_error(error: &plx_stremio::model::Error) -> String {
    match error {
        plx_stremio::model::Error::Status(401 | 403 | 404) => {
            "Trakt list not found or not public".into()
        }
        plx_stremio::model::Error::Status(429) => "Trakt rate limit reached".into(),
        plx_stremio::model::Error::Status(code) => {
            format!("Could not load Trakt list ({code})")
        }
        plx_stremio::model::Error::Network | plx_stremio::model::Error::Parse(_) => {
            "Trakt request failed".into()
        }
        plx_stremio::model::Error::NoAddon => "Trakt source is not available".into(),
    }
}

static TRAKT_MISSING_LOGGED: std::sync::Once = std::sync::Once::new();

fn trakt_source_page(
    source: &TraktSource,
    page_number: u32,
    has_more: bool,
    items: Vec<MetaPreview>,
) -> SourcePage {
    let page = page_number.max(1);
    let skip_step = collections::TRAKT_PAGE_LIMIT;
    let skip = page.saturating_sub(1).saturating_mul(skip_step);
    let next_skip = if has_more { skip.saturating_add(skip_step) } else { skip };
    SourcePage {
        items,
        has_more,
        next_skip,
        skip_step,
        supports_skip: has_more,
        at: crate::shim_store::now_secs(),
        label: source_label(&CollectionSource::Trakt(source.clone()), None),
    }
}

/// Resolve one Trakt source page against an explicit client, so the resolver can be graded with
/// a loopback fixture. Page count comes from `X-Pagination-Page-Count`; `hasMore` is only true
/// while `page < count` and the mapped page has items.
fn fetch_trakt_page_with(
    client: &TraktClient,
    source: &TraktSource,
    page: u32,
) -> Result<SourcePage, String> {
    let page = page.max(1);
    if source.trakt_list_id <= 0 {
        return Err("Trakt list ID is missing".into());
    }
    let response = client
        .list_items(
            source.trakt_list_id,
            source.media_type,
            &source.sort_by,
            &source.sort_how,
            page,
        )
        .map_err(|error| trakt_fetch_error(&error))?;
    let items = collections::trakt_list_previews(&response.items, source.media_type);
    let page_count = response.page_count.unwrap_or(page);
    let has_more = page < page_count && !items.is_empty();
    Ok(trakt_source_page(source, page, has_more, items))
}

fn fetch_trakt_source_page(source: &TraktSource, page: u32) -> Result<SourcePage, String> {
    let Some(client) = TraktClient::from_env() else {
        TRAKT_MISSING_LOGGED.call_once(|| {
            plx_base::eventlog::log(
                "nuvio collections: TRAKT_CLIENT_ID is not configured; Trakt sources are disabled",
            );
        });
        return Err("Trakt source is not available".into());
    };
    fetch_trakt_page_with(&client, source, page)
}

fn spawn_source_revalidate(
    shim: &Arc<Shim>,
    source: CollectionSource,
    page: u32,
    key: String,
) {
    {
        let mut inner = shim.collections.inner.lock().unwrap_or_else(|e| e.into_inner());
        if !inner.refreshing.insert(key.clone()) {
            return;
        }
    }
    let me = shim.clone();
    let worker_key = key.clone();
    let spawned = std::thread::Builder::new()
        .name("pmsshim-collection-src".into())
        .spawn(move || {
            let _guard = me.worker_guard();
            if let Ok(fresh) = fetch_source_uncached(&me, &source, page) {
                me.collections.cache_put(&key, fresh);
            }
            let mut inner = me.collections.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.refreshing.remove(&key);
        });
    if spawned.is_err() {
        let mut inner = shim.collections.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.refreshing.remove(&worker_key);
    }
}

fn load_source_page(
    shim: &Arc<Shim>,
    profile: u32,
    source: &CollectionSource,
    page: u32,
) -> SourceAnswer {
    let fingerprint = match source {
        CollectionSource::Tmdb(_) => {
            format!("{}:tmdb_language={}", addon_fingerprint_key(shim), shim.account.tmdb_language())
        }
        _ => addon_fingerprint_key(shim),
    };
    let key = collections::source_page_cache_key(profile, &fingerprint, source, page);
    if let Some(cached) = shim.collections.cache_get(&key) {
        let stale = crate::shim_store::now_secs().saturating_sub(cached.at)
            >= SOURCE_TTL.as_secs() as i64;
        if stale {
            spawn_source_revalidate(shim, source.clone(), page, key);
        }
        return SourceAnswer { label: cached.label.clone(), page: Some(cached), error: None };
    }
    match fetch_source_uncached(shim, source, page) {
        Ok(fresh) => {
            let label = fresh.label.clone();
            shim.collections.cache_put(&key, fresh.clone());
            SourceAnswer { label, page: Some(fresh), error: None }
        }
        Err((label, error)) => SourceAnswer { label, page: None, error: Some(error) },
    }
}

fn base_source_meta(index: usize, source: &CollectionSource) -> Value {
    json!({
        "index": index,
        "provider": source.provider(),
        "label": source_label(source, None),
        "state": "idle",
        "error": Value::Null,
        "hasMore": false,
        "supportsSkip": false,
        "skipStep": 100,
        "nextSkip": 0,
        "itemCount": 0,
        "page": 1,
    })
}

fn apply_source_meta(
    meta: &mut Value,
    label: &str,
    answer: &SourceAnswer,
    page_number: u32,
    item_count: usize,
) {
    let Some(object) = meta.as_object_mut() else { return };
    object.insert("label".into(), json!(label));
    object.insert("page".into(), json!(page_number));
    object.insert("itemCount".into(), json!(item_count));
    match &answer.page {
        Some(page) => {
            object.insert("state".into(), json!("ok"));
            object.insert("error".into(), Value::Null);
            object.insert("hasMore".into(), json!(page.has_more));
            object.insert("supportsSkip".into(), json!(page.supports_skip));
            object.insert("skipStep".into(), json!(page.skip_step));
            object.insert("nextSkip".into(), json!(page.next_skip));
        }
        None => {
            object.insert("state".into(), json!("error"));
            object.insert(
                "error".into(),
                json!(answer.error.clone().unwrap_or_else(|| "Could not load source".into())),
            );
            object.insert("hasMore".into(), json!(false));
            object.insert("supportsSkip".into(), json!(false));
            object.insert("skipStep".into(), json!(100));
            object.insert("nextSkip".into(), json!(0));
        }
    }
}

fn all_tab_enabled(collection: &Collection, folder: &CollectionFolder) -> bool {
    collection.show_all_tab && folder.sources.len() >= 2
}

/// The folder path segment used for a collection-level artwork role.
pub const ART_BACKDROP_FOLDER: &str = "-";
/// Largest decoded `data:` artwork payload the shim will serve. Bounds one image's decode and
/// memory; a larger image is refused whole (the card falls back to its emoji/title tile).
pub const MAX_ART_DATA_BYTES: usize = 8 * 1024 * 1024;
/// Largest remote artwork body the shim's photo proxy will buffer in one response.
const MAX_ART_FETCH_BYTES: usize = 12 * 1024 * 1024;

/// The canonical artwork roles a folder or collection can expose.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArtRole {
    Cover,
    Hero,
    Logo,
    Gif,
    Video,
    Backdrop,
}

impl ArtRole {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Cover => "cover",
            Self::Hero => "hero",
            Self::Logo => "logo",
            Self::Gif => "gif",
            Self::Video => "video",
            Self::Backdrop => "backdrop",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "cover" => Some(Self::Cover),
            "hero" => Some(Self::Hero),
            "logo" => Some(Self::Logo),
            "gif" => Some(Self::Gif),
            "video" => Some(Self::Video),
            "backdrop" => Some(Self::Backdrop),
            _ => None,
        }
    }
}

/// Stable 64-bit FNV-1a digest of a source URL, rendered as 16 lowercase hex digits. The hash's
/// only job is changing when the URL changes so the render/disk image caches miss; same-URL
/// refreshed content rides the image cache's 24-hour stale revalidation lane.
fn art_hash(url: &str) -> u64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    for byte in url.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

/// The stable shim path for one piece of collection artwork, or `None` when there is no source.
pub fn art_url(
    collection_id: &str,
    folder_id: &str,
    role: ArtRole,
    source: Option<&str>,
) -> Option<String> {
    let raw = source.map(str::trim).filter(|value| !value.is_empty())?;
    Some(format!(
        "/nuvio/collections/art/{}/{}/{}?v={:016x}",
        pct_encode(collection_id),
        pct_encode(folder_id),
        role.as_str(),
        art_hash(raw)
    ))
}

#[derive(Clone, Debug)]
struct ArtTarget {
    role: ArtRole,
    source: String,
}

fn art_target_in(collection: &Collection, folder_id: &str, role: ArtRole) -> Option<ArtTarget> {
    let source = match role {
        ArtRole::Backdrop => collection.backdrop_image_url.as_deref(),
        ArtRole::Cover | ArtRole::Hero | ArtRole::Logo | ArtRole::Gif | ArtRole::Video => {
            let folder = collection.folders.iter().find(|folder| folder.id == folder_id)?;
            match role {
                ArtRole::Cover => folder.cover_image_url.as_deref(),
                ArtRole::Hero => folder.hero_backdrop_url.as_deref(),
                ArtRole::Logo => folder.title_logo_url.as_deref(),
                ArtRole::Gif => folder.focus_gif_url.as_deref(),
                ArtRole::Video => folder.hero_video_url.as_deref(),
                ArtRole::Backdrop => unreachable!(),
            }
        }
    };
    let source = source.map(str::trim).filter(|value| !value.is_empty())?;
    Some(ArtTarget { role, source: source.to_string() })
}

fn art_lookup(shim: &Shim, collection_id: &str, folder_id: &str, role: ArtRole) -> Option<ArtTarget> {
    let profile = shim.account.active_index();
    let (docs, _, _) = profile_snapshot(shim, profile);
    let collection = docs.iter().find(|collection| collection.id == collection_id)?;
    art_target_in(collection, folder_id, role)
}

/// Resolve one `/nuvio/collections/art/...` source path against the active profile's collections.
fn art_target_from_path(shim: &Shim, path: &str) -> Result<ArtTarget, Response> {
    let path = path.split('?').next().unwrap_or(path);
    let Some(rest) = path.strip_prefix("/nuvio/collections/art/") else {
        return Err(Response::not_found());
    };
    let mut parts = rest.split('/');
    let (Some(collection), Some(folder), Some(role), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(Response::not_found());
    };
    let Some(role) = ArtRole::parse(role) else {
        return Err(Response::not_found());
    };
    art_lookup(shim, &pct_decode(collection), &pct_decode(folder), role)
        .ok_or_else(Response::not_found)
}

/// Is `url` a drawable source for `role`? SVG never decodes in the app's poster pipeline, so it is
/// hidden rather than served as a broken logo/cover; a focus GIF is the one role that wants an
/// animated GIF (WebP focus art is accepted on every role and decoded by the focus worker).
fn art_source_drawable(role: ArtRole, url: &str) -> bool {
    let url = url.trim();
    if url.is_empty() {
        return false;
    }
    if url.starts_with("data:") {
        let meta = url[5..].split(',').next().unwrap_or("");
        let media = meta.split(';').next().unwrap_or("").trim();
        if media.eq_ignore_ascii_case("image/svg+xml") {
            return false;
        }
        let lower = url[..url.len().min(160)].to_ascii_lowercase();
        if lower.contains("data:image/svg+xml") {
            return false;
        }
        if media.eq_ignore_ascii_case("image/gif") && role != ArtRole::Gif {
            return false;
        }
        return true;
    }
    if !url.starts_with("https://") && !url.starts_with("http://") {
        return false;
    }
    let path = url.split(['?', '#']).next().unwrap_or(url);
    let name = path.rsplit('/').next().unwrap_or(path).trim_end_matches('/');
    let ext = name.rsplit_once('.').map(|(_, ext)| ext.to_ascii_lowercase()).unwrap_or_default();
    if ext == "svg" {
        return false;
    }
    // Focus art is the one animated GIF role; PNG/JPEG/WebP (static or animated focus art) are
    // accepted everywhere.
    if ext == "gif" && role != ArtRole::Gif {
        return false;
    }
    true
}

fn art_content_type(media: &str, bytes: &[u8]) -> &'static str {
    match media.trim().to_ascii_lowercase().as_str() {
        "image/png" => return "image/png",
        "image/jpeg" | "image/jpg" => return "image/jpeg",
        "image/webp" => return "image/webp",
        "image/gif" => return "image/gif",
        "video/mp4" => return "video/mp4",
        _ => {}
    }
    if bytes.starts_with(&[0x89, b'P', b'N', b'G']) {
        "image/png"
    } else if bytes.len() > 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        "image/webp"
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        "image/gif"
    } else if bytes.len() > 12 && &bytes[4..8] == b"ftyp" {
        "video/mp4"
    } else {
        "image/jpeg"
    }
}

fn decode_data_art(role: ArtRole, source: &str) -> Result<(Vec<u8>, &'static str), Response> {
    let Some(rest) = source.strip_prefix("data:") else {
        return Err(Response::bytes(400, "text/plain", b"unsupported artwork URL".to_vec()));
    };
    let Some((meta, payload)) = rest.split_once(',') else {
        return Err(Response::bytes(400, "text/plain", b"malformed data URL".to_vec()));
    };
    let is_base64 = meta.split(';').any(|part| part.eq_ignore_ascii_case("base64"));
    let media = meta.split(';').next().unwrap_or("");
    if !art_source_drawable(role, source) {
        return Err(Response::not_found());
    }
    let bytes = if is_base64 {
        let max_encoded = MAX_ART_DATA_BYTES / 3 * 4 + 4;
        if payload.len() > max_encoded {
            return Err(Response::bytes(413, "text/plain", b"artwork too large".to_vec()));
        }
        let trimmed = payload.trim();
        plx_base::b64::decode(trimmed)
            .ok_or_else(|| Response::bytes(400, "text/plain", b"invalid base64 artwork".to_vec()))?
    } else {
        let decoded = pct_decode(payload);
        if decoded.len() > MAX_ART_DATA_BYTES {
            return Err(Response::bytes(413, "text/plain", b"artwork too large".to_vec()));
        }
        decoded.into_bytes()
    };
    if bytes.len() > MAX_ART_DATA_BYTES {
        return Err(Response::bytes(413, "text/plain", b"artwork too large".to_vec()));
    }
    if bytes.is_empty() {
        return Err(Response::bytes(400, "text/plain", b"empty artwork".to_vec()));
    }
    let content_type = art_content_type(media, &bytes);
    Ok((bytes, content_type))
}

fn art_bytes_response(target: &ArtTarget) -> Response {
    if !art_source_drawable(target.role, &target.source) {
        return Response::not_found();
    }
    if target.source.starts_with("data:") {
        return match decode_data_art(target.role, &target.source) {
            Ok((bytes, content_type)) => Response::bytes(200, content_type, bytes),
            Err(response) => response,
        };
    }
    let Some(url) = target.source.strip_prefix("https://").map(|rest| format!("https://{rest}")) else {
        return Response::bytes(400, "text/plain", b"only HTTPS or data artwork is accepted".to_vec());
    };
    if target.role == ArtRole::Video {
        return Response::redirect(&url);
    }
    match plx_net::net::request(
        &url,
        &[],
        "GET",
        None,
        plx_net::net::API,
        true,
        Some(MAX_ART_FETCH_BYTES),
        None,
    ) {
        Some(reply) if reply.ok() && !reply.body.is_empty() => {
            let content_type = art_content_type("", &reply.body);
            Response::bytes(200, content_type, reply.body)
        }
        Some(reply) => Response::bytes(reply.status.max(400), "text/plain", Vec::new()),
        None => Response::bytes(502, "text/plain", Vec::new()),
    }
}

/// Resolve a `/photo` proxy request whose source is a stable collection artwork path.
pub(crate) fn art_photo_response(shim: &Shim, source: &str) -> Option<Response> {
    let target = art_target_from_path(shim, source).ok()?;
    Some(art_bytes_response(&target))
}

fn art_route(shim: &Arc<Shim>, req: &Request, collection_id: &str, folder_id: &str, role: &str) -> Response {
    let Some(role) = ArtRole::parse(role) else {
        return Response::not_found();
    };
    let Some(target) = art_lookup(shim.as_ref(), collection_id, folder_id, role) else {
        return Response::not_found();
    };
    if let Some(version) = req.q("v") {
        if version != format!("{:016x}", art_hash(&target.source)) {
            return Response::not_found();
        }
    }
    if !art_source_drawable(target.role, &target.source) {
        return Response::not_found();
    }
    if target.source.starts_with("data:") {
        return match decode_data_art(target.role, &target.source) {
            Ok((bytes, content_type)) => Response::bytes(200, content_type, bytes),
            Err(response) => response,
        };
    }
    if !target.source.starts_with("https://") {
        return Response::bytes(400, "text/plain", b"only HTTPS or data artwork is accepted".to_vec());
    }
    Response::redirect(&target.source)
}

/// `GET /nuvio/collections` and `/nuvio/collections/{collection}[/{folder}]`.
pub fn route(shim: &Arc<Shim>, req: &Request, rest: &[&str]) -> Response {
    if req.method != "GET" {
        return Response::json_status(405, &json!({"error": "method not allowed"}));
    }
    match rest {
        [] => collections_list_response(shim),
        ["art", collection_id, folder_id, role] => {
            art_route(shim, req, collection_id, folder_id, role)
        }
        [collection_id] => collection_response(shim, collection_id),
        [collection_id, folder_id] => folder_response(shim, req, collection_id, folder_id),
        _ => Response::json_status(404, &json!({"error": "not found"})),
    }
}

fn collections_list_response(shim: &Arc<Shim>) -> Response {
    let profile = shim.account.active_index();
    let (docs, revision, _) = profile_snapshot(shim, profile);
    let pending_push = shim
        .store()
        .and_then(|store| read_outbox(store, profile))
        .is_some_and(|record| record.pending);
    let pulled_at = read_pull_stamp(shim.store(), profile);
    Response::json(&json!({
        "profile": profile,
        "revision": revision,
        "pendingPush": pending_push,
        "pulledAt": pulled_at,
        "collections": collections::canonical_value(&docs),
    }))
}

fn collection_response(shim: &Arc<Shim>, collection_id: &str) -> Response {
    let profile = shim.account.active_index();
    let (docs, revision, _) = profile_snapshot(shim, profile);
    let Some(collection) = docs.into_iter().find(|c| c.id == collection_id) else {
        return Response::json_status(404, &json!({"error": "Collection not found"}));
    };
    Response::json(&json!({
        "revision": revision,
        "collection": collection.to_value(),
    }))
}

fn folder_response(
    shim: &Arc<Shim>,
    req: &Request,
    collection_id: &str,
    folder_id: &str,
) -> Response {
    let profile = shim.account.active_index();
    let (docs, revision, _) = profile_snapshot(shim, profile);
    let Some(collection) = docs.into_iter().find(|c| c.id == collection_id) else {
        return Response::json_status(404, &json!({"error": "Collection not found"}));
    };
    let Some(folder) =
        collection.folders.iter().find(|folder| folder.id == folder_id).cloned()
    else {
        return Response::json_status(404, &json!({"error": "Folder not found"}));
    };
    let page = req
        .q("page")
        .and_then(|value| value.parse::<u32>().ok())
        .unwrap_or(1)
        .max(1);
    let all_tab = all_tab_enabled(&collection, &folder);
    let source_param = req.q("source").unwrap_or("0");
    if source_param.eq_ignore_ascii_case("all") {
        if !all_tab {
            return Response::json_status(400, &json!({"error": "All tab is unavailable"}));
        }
        return all_tab_response(shim, profile, &collection, &folder, page, revision);
    }
    let Ok(index) = source_param.parse::<usize>() else {
        return Response::json_status(400, &json!({"error": "invalid source"}));
    };
    let Some(source) = folder.sources.get(index).cloned() else {
        return Response::json_status(400, &json!({"error": "invalid source"}));
    };
    let answer = load_source_page(shim, profile, &source, page);
    let mut sources: Vec<Value> = folder
        .sources
        .iter()
        .enumerate()
        .map(|(i, source)| base_source_meta(i, source))
        .collect();
    let items = answer.page.as_ref().map(|p| p.items.clone()).unwrap_or_default();
    apply_source_meta(&mut sources[index], &answer.label, &answer, page, items.len());
    let rows = shim.collection_item_rows(&items);
    if let Some(error) = answer.error.as_deref() {
        plx_base::eventlog::log(&format!(
            "nuvio collections: source {index} of {collection_id}/{folder_id} did not resolve: {error}"
        ));
    }
    let (has_more, supports_skip, skip_step, next_skip, error) = match &answer.page {
        Some(p) => (
            p.has_more,
            p.supports_skip,
            p.skip_step,
            p.next_skip,
            Value::Null,
        ),
        None => (
            false,
            false,
            100,
            0,
            json!(answer.error.clone().unwrap_or_else(|| "Could not load source".into())),
        ),
    };
    Response::json(&json!({
        "revision": revision,
        "collection": collection_presentation(&collection),
        "folder": folder_presentation(&collection, &folder),
        "viewMode": collection.view_mode.as_str(),
        "showAllTab": all_tab,
        "source": index,
        "page": page,
        "hasMore": has_more,
        "supportsSkip": supports_skip,
        "skipStep": skip_step,
        "nextSkip": next_skip,
        "totalSize": rows.len(),
        "offset": 0,
        "error": error,
        "Metadata": rows,
        "sources": sources,
    }))
}

fn all_tab_response(
    shim: &Arc<Shim>,
    profile: u32,
    collection: &Collection,
    folder: &CollectionFolder,
    page: u32,
    revision: u64,
) -> Response {
    let source_count = folder.sources.len();
    let mut per_source: Vec<Vec<MetaPreview>> = vec![Vec::new(); source_count];
    let mut seen_per_source: Vec<HashSet<String>> = vec![HashSet::new(); source_count];
    let mut answers: Vec<Option<SourceAnswer>> = (0..source_count).map(|_| None).collect();
    let mut resolved_labels: Vec<Option<String>> = vec![None; source_count];
    let mut last_pages: Vec<u32> = vec![0; source_count];
    let mut still_has_more: Vec<bool> = vec![false; source_count];
    let mut exhausted: Vec<bool> = vec![false; source_count];
    let mut failed: Vec<bool> = vec![false; source_count];
    for depth in 1..=page {
        for (index, source) in folder.sources.iter().enumerate() {
            if failed[index] {
                continue;
            }
            if depth > 1 && (exhausted[index] || !still_has_more[index]) {
                continue;
            }
            let answer = load_source_page(shim, profile, source, depth);
            match &answer.page {
                Some(page_data) => {
                    let page_items = page_data.items.clone();
                    for item in page_items {
                        if item.id.trim().is_empty() {
                            continue;
                        }
                        let key = format!("{}:{}", item.type_, item.id);
                        if seen_per_source[index].insert(key) {
                            per_source[index].push(item);
                        }
                    }
                    last_pages[index] = depth;
                    still_has_more[index] = page_data.has_more && !page_data.items.is_empty();
                    if !page_data.has_more {
                        exhausted[index] = true;
                    }
                    resolved_labels[index] = Some(answer.label.clone());
                    answers[index] = Some(answer);
                }
                None => {
                    failed[index] = true;
                    still_has_more[index] = false;
                    let label = resolved_labels[index]
                        .clone()
                        .unwrap_or_else(|| answer.label.clone());
                    answers[index] = Some(SourceAnswer { label, ..answer });
                }
            }
        }
    }
    let lists: Vec<Vec<MetaPreview>> = per_source.clone();
    let merged = collections::round_robin_merge(&lists);
    let rows = shim.collection_item_rows(&merged);
    let mut sources: Vec<Value> = folder
        .sources
        .iter()
        .enumerate()
        .map(|(i, source)| base_source_meta(i, source))
        .collect();
    for (index, source) in folder.sources.iter().enumerate() {
        let item_count = per_source[index].len();
        let answered = last_pages[index].max(1);
        let answer = answers[index].clone().unwrap_or_else(|| SourceAnswer {
            label: source_label(source, None),
            page: None,
            error: None,
        });
        if answers[index].is_none() {
            // Never asked (exhausted on page 1? no, depth 1 asks every source) — preserve idle.
            continue;
        }
        apply_source_meta(&mut sources[index], &answer.label, &answer, answered, item_count);
        if let Some(object) = sources[index].as_object_mut() {
            object.insert("hasMore".into(), json!(still_has_more[index]));
        }
    }
    let has_more = still_has_more.iter().any(|more| *more);
    Response::json(&json!({
        "revision": revision,
        "collection": collection_presentation(&collection),
        "folder": folder_presentation(&collection, &folder),
        "viewMode": collection.view_mode.as_str(),
        "showAllTab": true,
        "source": "all",
        "page": page,
        "nextPage": page + 1,
        "merged": true,
        "hasMore": has_more,
        "supportsSkip": false,
        "skipStep": 100,
        "nextSkip": 0,
        "totalSize": rows.len(),
        "offset": 0,
        "error": Value::Null,
        "Metadata": rows,
        "sources": sources,
    }))
}

/// One collection projected for a viewer payload: every artwork URL is a stable shim art path,
/// never a long inline or `data:` URL.
pub fn collection_presentation(collection: &Collection) -> Value {
    let mut value = collection.to_value();
    if let Some(object) = value.as_object_mut() {
        object.insert(
            "backdropImageUrl".into(),
            match art_url(
                &collection.id,
                ART_BACKDROP_FOLDER,
                ArtRole::Backdrop,
                collection.backdrop_image_url.as_deref(),
            ) {
                Some(path) => json!(path),
                None => Value::Null,
            },
        );
        if let Some(folders) = object.get_mut("folders").and_then(Value::as_array_mut) {
            for (slot, folder) in folders.iter_mut().zip(collection.folders.iter()) {
                *slot = folder_presentation(collection, folder);
            }
        }
    }
    value
}

/// One folder projected for a viewer payload: all presentation artwork fields are stable shim
/// paths; the source fields stay the canonical model.
pub fn folder_presentation(collection: &Collection, folder: &CollectionFolder) -> Value {
    let mut value = folder.to_value();
    let Some(object) = value.as_object_mut() else { return value };
    let rep = |role: ArtRole, source: Option<&str>| -> Value {
        match art_url(&collection.id, &folder.id, role, source) {
            Some(path) => json!(path),
            None => Value::Null,
        }
    };
    object.insert("coverImageUrl".into(), rep(ArtRole::Cover, folder.cover_image_url.as_deref()));
    object.insert("heroBackdropUrl".into(), rep(ArtRole::Hero, folder.hero_backdrop_url.as_deref()));
    object.insert("titleLogoUrl".into(), rep(ArtRole::Logo, folder.title_logo_url.as_deref()));
    object.insert("focusGifUrl".into(), rep(ArtRole::Gif, folder.focus_gif_url.as_deref()));
    object.insert("heroVideoUrl".into(), rep(ArtRole::Video, folder.hero_video_url.as_deref()));
    value
}

/// One folder card row addressed by its `ratingKey` (`collection:<collection>:<folder>`) on the
/// ordinary PMS metadata route. Home's kept-row paging releases cards and asks for them again by
/// `ratingKey`, so a folder card key must resolve here instead of being parsed as an integer key.
pub fn folder_row_for_card_key(shim: &Shim, card_key: &str) -> Option<Value> {
    let rest = card_key.strip_prefix("collection:")?;
    let (collection_id, folder_id) = rest.split_once(':')?;
    let profile = shim.account.active_index();
    let docs = collections_for_profile(shim, profile);
    let collection = docs.iter().find(|collection| collection.id == collection_id)?;
    let folder = collection.folders.iter().find(|folder| folder.id == folder_id)?;
    Some(collection_folder_row(collection, folder))
}

/// Home hub JSON for one collection: a `collection` hub whose `Metadata` are folder cards.
pub fn collection_hub_json(collection: &Collection) -> Value {
    let rows: Vec<Value> =
        collection.folders.iter().map(|folder| collection_folder_row(collection, folder)).collect();
    let size = rows.len();
    json!({
        "title": collection.title,
        "type": "collection",
        "hubIdentifier": format!("nuvio.collection.{}", collection.id),
        "key": format!("/nuvio/collections/{}", pct_encode(&collection.id)),
        "more": false,
        "size": size,
        "totalSize": size,
        "rowKind": "collection",
        "collectionId": collection.id,
        "collectionTitle": collection.title,
        "homeCatalogKey": collection_home_key(&collection.id),
        "homeCatalogDisableKey": collection_home_key(&collection.id),
        "pinToTop": collection.pin_to_top,
        "focusGlowEnabled": collection.focus_glow_enabled,
        "viewMode": collection.view_mode.as_str(),
        "showAllTab": collection.show_all_tab,
        "backdropImageUrl": art_url(
            &collection.id,
            ART_BACKDROP_FOLDER,
            ArtRole::Backdrop,
            collection.backdrop_image_url.as_deref(),
        ).unwrap_or_default(),
        "Metadata": rows,
    })
}

fn nonempty(value: Option<&str>) -> Option<String> {
    value.map(str::trim).filter(|v| !v.is_empty()).map(str::to_string)
}

/// One folder card row for Home's collection hub. Art precedence and title rules follow
/// `normalizeCollectionFolderItem`: card image cover → collection backdrop; hero heroBackdrop →
/// cover → collection backdrop; `hideTitle` hides only the visible title while `rawTitle` keeps
/// the accessible name.
pub fn collection_folder_row(collection: &Collection, folder: &CollectionFolder) -> Value {
    let cover = art_url(&collection.id, &folder.id, ArtRole::Cover, folder.cover_image_url.as_deref());
    let backdrop = art_url(
        &collection.id,
        ART_BACKDROP_FOLDER,
        ArtRole::Backdrop,
        collection.backdrop_image_url.as_deref(),
    );
    let hero = art_url(&collection.id, &folder.id, ArtRole::Hero, folder.hero_backdrop_url.as_deref());
    let logo = art_url(&collection.id, &folder.id, ArtRole::Logo, folder.title_logo_url.as_deref());
    let gif = art_url(&collection.id, &folder.id, ArtRole::Gif, folder.focus_gif_url.as_deref());
    let video = art_url(&collection.id, &folder.id, ArtRole::Video, folder.hero_video_url.as_deref());
    let card_image = cover.clone().or_else(|| backdrop.clone());
    let hero_art = hero.clone().or_else(|| cover.clone()).or_else(|| backdrop.clone());
    let text = |value: &Option<String>| value.clone().unwrap_or_default();
    let visible_title = if folder.hide_title { "" } else { folder.title.as_str() };
    let emoji_title = match nonempty(folder.cover_emoji.as_deref()) {
        Some(emoji) => format!("{emoji}  {}", folder.title),
        None => folder.title.clone(),
    };
    let hero_title = if folder.hide_title { "" } else { emoji_title.as_str() };
    let card_id = format!("collection:{}:{}", collection.id, folder.id);
    let key = format!(
        "/nuvio/collections/{}/{}",
        pct_encode(&collection.id),
        pct_encode(&folder.id)
    );
    json!({
        "id": card_id,
        "ratingKey": card_id,
        "key": key,
        "type": "collection_folder",
        "apiType": "collection_folder",
        "heroSource": "collection",
        "collectionId": collection.id,
        "collectionTitle": collection.title,
        "folderId": folder.id,
        "folderTitle": folder.title,
        "rawTitle": folder.title,
        "title": visible_title,
        "titleSort": folder.title,
        "name": visible_title,
        "heroTitle": hero_title,
        "subtitle": if folder.hide_title { "" } else { collection.title.as_str() },
        "summary": "",
        "description": "",
        "genres": [],
        "tileShape": folder.tile_shape.as_str(),
        "hideTitle": folder.hide_title,
        "coverEmoji": text(&folder.cover_emoji).trim().to_string(),
        "coverImageUrl": text(&cover),
        "heroBackdropUrl": text(&hero),
        "titleLogoUrl": text(&logo),
        "focusGifUrl": text(&gif),
        "focusGifEnabled": folder.focus_gif_enabled,
        "heroVideoUrl": text(&video),
        "collectionBackdropUrl": text(&backdrop),
        "poster": text(&card_image),
        "thumb": text(&card_image),
        "background": text(&hero_art),
        "backdrop": text(&hero_art),
        "landscapePoster": text(&hero_art),
        "art": text(&hero_art),
        "logo": text(&logo),
        "clearLogo": text(&logo),
        "focusGlowEnabled": collection.focus_glow_enabled,
        "viewMode": collection.view_mode.as_str(),
        "showAllTab": collection.show_all_tab,
        "pinToTop": collection.pin_to_top,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shim_backend::{Backend, CatalogInfo, CollectionAddonPage, CollectionCatalogInfo, Fetch};
    use crate::shim_core::Config;
    use crate::shim_http::Request;
    use plx_stremio::collections::{Collection, CollectionFolder, CollectionSource, AddonSource, TileShape, ViewMode};
    use plx_stremio::model::{Meta, Stream, Subtitle};
    use serde_json::{json, Map, Value};
    use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

    fn scratch(label: &str) -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!("shim-collections-{label}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        path
    }

    fn sample() -> Vec<Collection> {
        let mut extra = Map::new();
        extra.insert("futureField".into(), json!({"kept": true}));
        vec![Collection {
            id: "c1".into(),
            title: "Discover".into(),
            backdrop_image_url: Some("https://example.invalid/backdrop.webp".into()),
            pin_to_top: true,
            focus_glow_enabled: true,
            view_mode: ViewMode::FollowLayout,
            show_all_tab: true,
            folders: vec![CollectionFolder {
                id: "f1".into(),
                title: "Recommended".into(),
                cover_image_url: Some("https://example.invalid/cover.webp".into()),
                focus_gif_url: Some("https://example.invalid/focus.gif".into()),
                focus_gif_enabled: true,
                cover_emoji: Some("🎯".into()),
                tile_shape: TileShape::Landscape,
                hide_title: false,
                sources: vec![CollectionSource::Addon(AddonSource {
                    addon_id: "aio-metadata".into(),
                    addon_base_url: None,
                    addon_name: Some("AIOMetadata".into()),
                    type_: "movie".into(),
                    catalog_id: "tmdb.top".into(),
                    catalog_name: Some("Top".into()),
                    title: "Top".into(),
                    genre: None,
                    extra: Map::new(),
                })],
                hero_backdrop_url: None,
                hero_video_url: None,
                title_logo_url: None,
                extra: Map::new(),
            }],
            extra,
        }]
    }

    #[test]
    fn round_trip_is_deflated_and_preserves_unknown_fields() {
        let dir = scratch("round-trip");
        let store = Store::open_at(&dir.join("shim/nuvio.redb")).expect("store");
        let docs = sample();
        save_collections(&store, 1, &docs).expect("save");
        let row = store.get(Table::NuvioCollections, &collections_key(1)).expect("row");
        assert_eq!(row[0], FORMAT_DEFLATE);
        let plain = collections::canonical_json(&docs).unwrap();
        assert!(row.len() < plain.len(), "the envelope is compressed");
        let loaded = load_collections(&store, 1).unwrap().expect("present");
        assert_eq!(loaded, docs);
        assert_eq!(loaded[0].extra["futureField"], json!({"kept": true}));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_profile_is_empty_and_never_inherits_another_slot() {
        let dir = scratch("missing-profile");
        let store = Store::open_at(&dir.join("shim/nuvio.redb")).expect("store");
        save_collections(&store, 1, &sample()).expect("save profile 1");
        assert_eq!(load_collections(&store, 2).unwrap(), None);
        assert!(load_collections(&store, 1).unwrap().is_some());
        assert!(load_collections(&store, 0).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn delete_cleans_one_profile_row_only() {
        let dir = scratch("delete");
        let store = Store::open_at(&dir.join("shim/nuvio.redb")).expect("store");
        save_collections(&store, 1, &sample()).expect("save profile 1");
        save_collections(&store, 2, &sample()).expect("save profile 2");
        delete_collections(&store, 1).expect("delete profile 1");
        assert_eq!(load_collections(&store, 1).unwrap(), None);
        assert!(load_collections(&store, 2).unwrap().is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn legacy_plain_json_is_read_and_repacked_on_first_read() {
        let dir = scratch("legacy");
        let store = Store::open_at(&dir.join("shim/nuvio.redb")).expect("store");
        let legacy = Value::Array(vec![json!({
            "id": "c", "title": "Legacy", "viewMode": "ROWS",
            "folders": [{
                "id": "f", "title": "F", "tileShape": "WIDE",
                "catalogSources": [
                    {"addonId": "aio-metadata", "type": "movie", "catalogId": "top", "genre": "None"}
                ]
            }]
        })]);
        let plain = serde_json::to_vec(&legacy).unwrap();
        store.put(Table::NuvioCollections, &collections_key(3), &plain).unwrap();
        let loaded = load_collections(&store, 3).unwrap().expect("legacy present");
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].title, "Legacy");
        assert_eq!(loaded[0].view_mode, ViewMode::Rows);
        assert_eq!(loaded[0].folders[0].tile_shape, TileShape::Landscape);
        assert!(matches!(loaded[0].folders[0].sources[0], CollectionSource::Addon(_)));
        let repacked = store.get(Table::NuvioCollections, &collections_key(3)).expect("row");
        assert_eq!(repacked[0], FORMAT_DEFLATE, "the plain row was repacked");
        assert_eq!(load_collections(&store, 3).unwrap().unwrap(), loaded);

        // The wrapped `{ "collections": [...] }` legacy envelope is accepted too.
        let wrapped = br#"{"collections":[{"id":"w","title":"Wrapped","folders":[]}]}"#;
        store.put(Table::NuvioCollections, &collections_key(4), wrapped).unwrap();
        let loaded = load_collections(&store, 4).unwrap().unwrap();
        assert_eq!(loaded[0].id, "w");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn corrupt_rows_are_errors_not_empty_documents() {
        let dir = scratch("corrupt");
        let store = Store::open_at(&dir.join("shim/nuvio.redb")).expect("store");
        store.put(Table::NuvioCollections, &collections_key(1), b"[not json").unwrap();
        assert!(load_collections(&store, 1).is_err());
        let mut packed = vec![FORMAT_DEFLATE];
        packed.extend_from_slice(b"not a zlib stream");
        store.put(Table::NuvioCollections, &collections_key(2), &packed).unwrap();
        assert!(load_collections(&store, 2).is_err());
        store.put(Table::NuvioCollections, &collections_key(3), &[0x7f, 1, 2]).unwrap();
        assert!(load_collections(&store, 3).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
    // ---- collections service, paging, cache and Home rows -------------------------------

    const PERFECT_FIXTURE: &str =
        include_str!("../../stremio/tests/fixtures/collections_perfect.json");

    #[derive(Default)]
    struct TestBackend {
        catalogs: Vec<CatalogInfo>,
        editor_catalogs: Vec<CollectionCatalogInfo>,
        pages: Mutex<HashMap<(String, u32), Result<Vec<MetaPreview>, String>>>,
        labels: Mutex<HashMap<String, String>>,
        calls: AtomicUsize,
    }

    impl TestBackend {
        fn new(catalogs: Vec<CatalogInfo>) -> TestBackend {
            TestBackend { catalogs, ..Default::default() }
        }
        fn page(&self, key: &str, page: u32, result: Result<Vec<MetaPreview>, String>) {
            self.pages.lock().unwrap().insert((key.to_string(), page), result);
        }
        fn label(&self, key: &str, name: &str) {
            self.labels.lock().unwrap().insert(key.to_string(), name.to_string());
        }
        fn calls(&self) -> usize {
            self.calls.load(AtomicOrdering::SeqCst)
        }
    }

    impl Backend for TestBackend {
        fn catalogs(&self) -> Vec<CatalogInfo> {
            self.catalogs.clone()
        }
        fn catalog_page(&self, key: &str, skip: u32, _genre: Option<&str>) -> Fetch<MetaPreview> {
            if skip > 0 {
                return Fetch::ok(Vec::new(), 1, 1);
            }
            Fetch::ok(
                vec![MetaPreview {
                    id: format!("catalog:{key}"),
                    type_: "movie".into(),
                    name: format!("Catalog item {key}"),
                    ..Default::default()
                }],
                1,
                1,
            )
        }
        fn collection_addon_page(
            &self,
            addon_id: &str,
            _addon_base_url: Option<&str>,
            type_: &str,
            catalog_id: &str,
            _genre: Option<&str>,
            page: u32,
        ) -> Result<CollectionAddonPage, String> {
            self.calls.fetch_add(1, AtomicOrdering::SeqCst);
            let key = format!("{addon_id}:{type_}:{catalog_id}");
            let result = self
                .pages
                .lock()
                .unwrap()
                .get(&(key.clone(), page))
                .cloned()
                .unwrap_or_else(|| Err("Could not load catalog".into()));
            result.map(|items| CollectionAddonPage {
                items,
                skip_step: 2,
                supports_skip: true,
                addon_name: "Test Addon".into(),
                catalog_name: self.labels.lock().unwrap().get(&key).cloned(),
            })
        }
        fn collection_addon_catalogs(&self) -> Vec<CollectionCatalogInfo> {
            self.editor_catalogs.clone()
        }
        fn search(&self, _query: &str) -> Vec<(CatalogInfo, Vec<MetaPreview>)> {
            Vec::new()
        }
        fn meta(&self, _type_: &str, _id_: &str) -> Fetch<Meta> {
            Fetch::ok(Vec::new(), 0, 1)
        }
        fn streams(
            &self,
            _type_: &str,
            _id_: &str,
            _deadline: Duration,
            _on_batch: &mut dyn FnMut(&[Stream]),
        ) -> Vec<Stream> {
            Vec::new()
        }
        fn subtitles(&self, _type_: &str, _id_: &str) -> Vec<Subtitle> {
            Vec::new()
        }
    }

    fn preview(id: &str) -> MetaPreview {
        MetaPreview { id: id.into(), type_: "movie".into(), name: id.into(), ..Default::default() }
    }

    fn get(path: &str, query: &[(&str, &str)]) -> Request {
        Request {
            method: "GET".into(),
            path: path.into(),
            query: query.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
            headers: HashMap::new(),
            body: Vec::new(),
        }
    }

    fn body(response: &Response) -> Value {
        serde_json::from_slice(&response.body).expect("json body")
    }

    fn test_shim(backend: Arc<TestBackend>, label: &str) -> (Arc<Shim>, std::path::PathBuf, Arc<Store>) {
        let dir = scratch(label);
        let store = Store::open_at(&dir.join("shim/nuvio.redb")).expect("store");
        let shim = Arc::new(Shim::new(
            backend as Arc<dyn Backend>,
            Config { store: Some(store.clone()), ..Default::default() },
        ));
        (shim, dir, store)
    }

    fn paging_docs() -> Vec<Collection> {
        collections::parse_value(&json!([{
            "id": "c1",
            "title": "Folder Collection",
            "viewMode": "TABBED_GRID",
            "showAllTab": true,
            "folders": [{
                "id": "f1",
                "title": "Folder One",
                "tileShape": "LANDSCAPE",
                "hideTitle": false,
                "sources": [
                    {"provider": "addon", "addonId": "a", "type": "movie", "catalogId": "top", "genre": "Action"},
                    {"provider": "addon", "addonId": "b", "type": "series", "catalogId": "shows", "genre": "None"},
                    {"provider": "tmdb", "tmdbSourceType": "DISCOVER", "title": "Discover TV", "mediaType": "TV"}
                ]
            }]
        }]))
    }

    fn test_paging_backend() -> Arc<TestBackend> {
        let backend = Arc::new(TestBackend::new(Vec::new()));
        backend.label("a:movie:top", "CatA");
        backend.label("b:series:shows", "CatB");
        backend.page("a:movie:top", 1, Ok(vec![preview("p1"), preview("p2")]));
        backend.page("a:movie:top", 2, Ok(vec![preview("p3")]));
        backend.page("a:movie:top", 3, Err("Could not load catalog".into()));
        backend.page("b:series:shows", 1, Ok(vec![preview("p2"), preview("p4")]));
        backend.page("b:series:shows", 2, Ok(Vec::new()));
        backend
    }

    #[test]
    fn a_174_source_profile_boot_makes_zero_source_fetches() {
        let docs = collections::parse_json(PERFECT_FIXTURE);
        assert_eq!(docs.len(), 8);
        let folder_count: usize = docs.iter().map(|c| c.folders.len()).sum();
        let source_count: usize =
            docs.iter().flat_map(|c| &c.folders).map(|f| f.sources.len()).sum();
        assert_eq!(folder_count, 83);
        assert_eq!(source_count, 174);

        let backend = Arc::new(TestBackend::new(Vec::new()));
        let (shim, dir, store) = test_shim(backend.clone(), "perfect-boot");
        save_collections(&store, 1, &docs).expect("seed fixture");

        let hubs_response = shim.handle(&get("/hubs", &[]));
        assert_eq!(hubs_response.status, 200);
        let hubs_body = body(&hubs_response);
        let hubs = hubs_body["MediaContainer"]["Hub"].as_array().expect("hubs");
        let collection_hubs: Vec<&Value> =
            hubs.iter().filter(|hub| hub["rowKind"] == "collection").collect();
        assert_eq!(collection_hubs.len(), 8, "one hub per non-empty collection");
        let listed_folders: usize = collection_hubs
            .iter()
            .map(|hub| hub["Metadata"].as_array().expect("folder cards").len())
            .sum();
        assert_eq!(listed_folders, 83);
        assert_eq!(collection_hubs[0]["collectionId"], "collections.discover");
        assert_eq!(collection_hubs[0]["homeCatalogKey"], "collection_collections.discover");
        assert_eq!(collection_hubs[0]["Metadata"][0]["type"], "collection_folder");
        assert_eq!(collection_hubs[0]["Metadata"][0]["folderId"], "collections.discover.recommended");
        assert_eq!(backend.calls(), 0, "Home paints folder metadata without resolving sources");

        let list_response = shim.handle(&get("/nuvio/collections", &[]));
        assert_eq!(list_response.status, 200);
        let list = body(&list_response);
        assert_eq!(list["collections"].as_array().expect("collections").len(), 8);
        assert_eq!(list["profile"], 1);
        assert_eq!(backend.calls(), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn kept_collection_folder_cards_resolve_on_the_metadata_route() {
        let (shim, dir, store) = test_shim(Arc::new(TestBackend::new(Vec::new())), "folder-metadata");
        let docs = collections::parse_value(&json!([{
            "id": "c1", "title": "Collection",
            "folders": [{
                "id": "f1", "title": "Folder One", "tileShape": "LANDSCAPE"
            }, {
                "id": "f2", "title": "Folder Two", "tileShape": "POSTER"
            }]
        }]));
        save_collections(&store, 1, &docs).expect("seed");

        let single = shim.handle(&get("/library/metadata/collection:c1:f1", &[]));
        assert_eq!(single.status, 200);
        let rows = body(&single)["MediaContainer"]["Metadata"].as_array().expect("rows").clone();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["type"], "collection_folder");
        assert_eq!(rows[0]["ratingKey"], "collection:c1:f1");
        assert_eq!(rows[0]["tileShape"], "LANDSCAPE");

        let csv = shim.handle(&get(
            "/library/metadata/collection:c1:f1,collection:c1:f2",
            &[],
        ));
        assert_eq!(csv.status, 200);
        let rows = body(&csv)["MediaContainer"]["Metadata"].as_array().expect("rows").clone();
        assert_eq!(rows.len(), 2, "{rows:?}");
        assert_eq!(rows[1]["ratingKey"], "collection:c1:f2");

        let missing = shim.handle(&get("/library/metadata/collection:c1:missing", &[]));
        assert_eq!(missing.status, 404);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn home_rows_order_pinned_collections_first_and_respect_prefs_hidden() {
        let backend = Arc::new(TestBackend::new(vec![
            CatalogInfo {
                key: "b/movie/one".into(),
                title: "One".into(),
                type_: "movie".into(),
                genres: Vec::new(),
            },
            CatalogInfo {
                key: "b/movie/two".into(),
                title: "Two".into(),
                type_: "movie".into(),
                genres: Vec::new(),
            },
        ]));
        let (shim, dir, store) = test_shim(backend.clone(), "home-order");
        let docs = collections::parse_value(&json!([
            {
                "id": "c.pin", "title": "Pinned", "pinToTop": true,
                "folders": [{
                    "id": "f1", "title": "F1",
                    "sources": [{"provider": "addon", "addonId": "a", "type": "movie", "catalogId": "x"}]
                }]
            },
            {
                "id": "c.norm", "title": "Normal", "pinToTop": false,
                "folders": [{
                    "id": "f2", "title": "F2",
                    "sources": [{"provider": "addon", "addonId": "a", "type": "movie", "catalogId": "x"}]
                }]
            }
        ]));
        save_collections(&store, 1, &docs).expect("seed");
        assert_eq!(
            shim.home_collection_rows(),
            vec![
                ("collection_c.pin".to_string(), "Pinned".to_string(), "Collections".to_string()),
                ("collection_c.norm".to_string(), "Normal".to_string(), "Collections".to_string()),
            ]
        );

        assert!(shim.set_home_catalog_prefs(
            vec![
                "collection_c.norm".into(),
                "b/movie/two".into(),
                "b/movie/one".into(),
            ],
            vec![],
        ));
        let home = body(&shim.handle(&get("/hubs", &[])));
        let rows: Vec<(String, String)> = home["MediaContainer"]["Hub"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|hub| {
                let key = hub["homeCatalogKey"].as_str().map(str::to_string).or_else(|| {
                    let id = hub["hubIdentifier"].as_str()?;
                    let idx = id
                        .strip_prefix("movie.recentlyadded.nuvio-")
                        .or_else(|| id.strip_prefix("show.recentlyadded.nuvio-"))?
                        .parse::<usize>()
                        .ok()?;
                    let browse: Vec<CatalogInfo> = vec![
                        CatalogInfo {
                            key: "b/movie/one".into(),
                            title: "One".into(),
                            type_: "movie".into(),
                            genres: Vec::new(),
                        },
                        CatalogInfo {
                            key: "b/movie/two".into(),
                            title: "Two".into(),
                            type_: "movie".into(),
                            genres: Vec::new(),
                        },
                    ];
                    browse.get(idx).map(|c| c.key.clone())
                })?;
                Some((key, hub["title"].as_str().unwrap_or("").to_string()))
            })
            .collect();
        let keys: Vec<&str> = rows.iter().map(|(key, _)| key.as_str()).collect();
        assert_eq!(
            keys,
            vec![
                "collection_c.pin",
                "collection_c.norm",
                "b/movie/two",
                "b/movie/one"
            ],
            "pinned collection first, then prefs order over catalogues and unpinned collections"
        );
        assert_eq!(rows[0].1, "Pinned");

        // Hide the unpinned collection: it leaves Home while staying in the Settings rows.
        assert!(shim.set_home_catalog_prefs(
            vec![
                "collection_c.norm".into(),
                "b/movie/two".into(),
                "b/movie/one".into(),
            ],
            vec!["collection_c.norm".into()],
        ));
        let home = body(&shim.handle(&get("/hubs", &[])));
        let hub_ids: Vec<&str> = home["MediaContainer"]["Hub"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|hub| hub["collectionId"].as_str())
            .collect();
        assert_eq!(hub_ids, vec!["c.pin"], "the hidden collection row is off Home");
        assert_eq!(shim.home_collection_rows().len(), 2, "hidden rows remain in Settings");
        assert_eq!(backend.calls(), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn folder_paging_caches_hits_does_not_cache_faults_and_merges_all_tab() {
        let backend = test_paging_backend();
        let (shim, dir, store) = test_shim(backend.clone(), "folder-paging");
        save_collections(&store, 1, &paging_docs()).expect("seed");

        // One source's first page: paging metadata, label and cache hit.
        let first = shim.handle(&get("/nuvio/collections/c1/f1", &[("source", "0"), ("page", "1")]));
        assert_eq!(first.status, 200);
        let page = body(&first);
        assert_eq!(page["source"], 0);
        assert_eq!(page["hasMore"], true);
        assert_eq!(page["supportsSkip"], true);
        assert_eq!(page["skipStep"], 2);
        assert_eq!(page["nextSkip"], 2);
        assert_eq!(page["Metadata"].as_array().unwrap().len(), 2);
        assert_eq!(page["Metadata"][0]["title"], "p1");
        assert!(page["Metadata"][0]["ratingKey"].is_string(), "items are ordinary preview rows");
        assert_eq!(page["sources"][0]["label"], "CatA · Action");
        assert_eq!(page["sources"][0]["state"], "ok");
        assert_eq!(page["sources"][1]["state"], "idle");
        assert_eq!(backend.calls(), 1);

        let again = body(&shim.handle(&get(
            "/nuvio/collections/c1/f1",
            &[("source", "0"), ("page", "1")],
        )));
        assert_eq!(again["Metadata"].as_array().unwrap().len(), 2);
        assert_eq!(backend.calls(), 1, "the cached page answers without another fetch");

        // The durable cache row answers a fresh shim over the same store too.
        let shim2 = Arc::new(Shim::new(
            backend.clone() as Arc<dyn Backend>,
            Config { store: Some(store.clone()), ..Default::default() },
        ));
        let durable_hit = body(&shim2.handle(&get(
            "/nuvio/collections/c1/f1",
            &[("source", "0"), ("page", "1")],
        )));
        assert_eq!(durable_hit["Metadata"].as_array().unwrap().len(), 2);
        assert_eq!(backend.calls(), 1, "durable source page survives a shim restart");

        // Provider faults are per-source errors and are never cached.
        let failed1 = shim.handle(&get("/nuvio/collections/c1/f1", &[("source", "0"), ("page", "3")]));
        assert_eq!(failed1.status, 200);
        let failed_body = body(&failed1);
        assert_eq!(failed_body["Metadata"], json!([]));
        assert_eq!(failed_body["sources"][0]["state"], "error");
        assert_eq!(failed_body["sources"][0]["error"], "Could not load catalog");
        assert_eq!(failed_body["error"], "Could not load catalog");
        assert_eq!(backend.calls(), 2);
        let _ = body(&shim.handle(&get(
            "/nuvio/collections/c1/f1",
            &[("source", "0"), ("page", "3")],
        )));
        assert_eq!(backend.calls(), 3, "a fault is not cached");

        // All tab: round-robin merge, duplicate skipped, TMDB error isolated, pages continue.
        let all1 = body(&shim.handle(&get(
            "/nuvio/collections/c1/f1",
            &[("source", "all"), ("page", "1")],
        )));
        assert_eq!(all1["source"], "all");
        assert_eq!(all1["merged"], true);
        assert_eq!(all1["hasMore"], true);
        let ids1: Vec<&str> = all1["Metadata"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["title"].as_str().unwrap())
            .collect();
        assert_eq!(ids1, vec!["p1", "p2", "p4"], "round-robin and type:id de-duplicated");
        assert_eq!(all1["sources"][1]["label"], "CatB");
        assert_eq!(all1["sources"][1]["state"], "ok");
        assert_eq!(all1["sources"][2]["state"], "error");
        assert_eq!(all1["sources"][2]["error"], "TMDB source is not available");

        let before_all2 = backend.calls();
        let all2 = body(&shim.handle(&get(
            "/nuvio/collections/c1/f1",
            &[("source", "all"), ("page", "2")],
        )));
        let ids2: Vec<&str> = all2["Metadata"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["title"].as_str().unwrap())
            .collect();
        assert_eq!(ids2, vec!["p1", "p2", "p4", "p3"]);
        assert!(backend.calls() > before_all2, "page 2 loads the next source pages");
        assert_eq!(all2["sources"][0]["itemCount"], 3);
        assert_eq!(all2["sources"][1]["itemCount"], 2);
        assert_eq!(all2["sources"][1]["hasMore"], false);

        // Unknown collection/folder and an unavailable All tab answer explicit errors.
        let missing = shim.handle(&get("/nuvio/collections/nope/f1", &[("source", "0")]));
        assert_eq!(missing.status, 404);
        let bad_source = shim.handle(&get("/nuvio/collections/c1/f1", &[("source", "9")]));
        assert_eq!(bad_source.status, 400);
        let _ = std::fs::remove_dir_all(&dir);

        let no_all = collections::parse_value(&json!([{
            "id": "c2", "title": "No All", "showAllTab": false,
            "folders": [{
                "id": "f1", "title": "F",
                "sources": [
                    {"provider": "addon", "addonId": "a", "type": "movie", "catalogId": "top"},
                    {"provider": "addon", "addonId": "a", "type": "movie", "catalogId": "top"}
                ]
            }]
        }]));
        let (shim3, dir3, store3) = test_shim(Arc::new(TestBackend::new(Vec::new())), "no-all");
        save_collections(&store3, 1, &no_all).expect("seed");
        let response = shim3.handle(&get("/nuvio/collections/c2/f1", &[("source", "all")]));
        assert_eq!(response.status, 400);
        let _ = std::fs::remove_dir_all(&dir3);
    }

    #[test]
    fn folder_metadata_uses_art_precedence_emoji_hide_title_and_focus_fields() {
        let docs = collections::parse_value(&json!([{
            "id": "c1",
            "title": "Collection",
            "backdropImageUrl": "https://cdn.test/collection.webp",
            "pinToTop": false,
            "focusGlowEnabled": false,
            "viewMode": "ROWS",
            "showAllTab": false,
            "folders": [{
                "id": "f1",
                "title": "Folder",
                "tileShape": "WIDE",
                "hideTitle": true,
                "coverEmoji": "🔥",
                "coverImageUrl": "https://cdn.test/cover.webp",
                "titleLogoUrl": "https://cdn.test/logo.png",
                "focusGifUrl": "https://cdn.test/focus.gif",
                "focusGifEnabled": false,
                "heroVideoUrl": "https://cdn.test/hero.mp4",
                "sources": [{"provider": "addon", "addonId": "a", "type": "movie", "catalogId": "x"}]
            }, {
                "id": "f2",
                "title": "Fallback",
                "tileShape": "POSTER",
                "coverEmoji": "🎯",
                "sources": []
            }]
        }]));
        let hub = collection_hub_json(&docs[0]);
        assert_eq!(hub["rowKind"], "collection");
        assert_eq!(hub["homeCatalogKey"], "collection_c1");
        assert_eq!(hub["viewMode"], "ROWS");
        assert_eq!(hub["showAllTab"], false);
        assert_eq!(hub["focusGlowEnabled"], false);
        let first = &hub["Metadata"][0];
        assert_eq!(first["type"], "collection_folder");
        assert_eq!(first["tileShape"], "LANDSCAPE");
        assert_eq!(first["hideTitle"], true);
        assert_eq!(first["rawTitle"], "Folder");
        assert_eq!(first["title"], "");
        assert_eq!(first["name"], "");
        assert_eq!(first["heroTitle"], "");
        assert_eq!(first["subtitle"], "");
        assert!(first["poster"].as_str().unwrap().starts_with("/nuvio/collections/art/c1/f1/cover?v="), "{first}");
        assert_eq!(first["poster"], first["background"]);
        assert_eq!(first["poster"], first["art"]);
        assert!(first["logo"].as_str().unwrap().starts_with("/nuvio/collections/art/c1/f1/logo?v="));
        assert_eq!(first["logo"], first["clearLogo"]);
        assert!(first["focusGifUrl"].as_str().unwrap().starts_with("/nuvio/collections/art/c1/f1/gif?v="));
        assert!(first["heroVideoUrl"].as_str().unwrap().starts_with("/nuvio/collections/art/c1/f1/video?v="));
        assert_eq!(first["focusGifEnabled"], false);
        assert_eq!(first["focusGlowEnabled"], false);

        let second = &hub["Metadata"][1];
        assert_eq!(second["tileShape"], "POSTER");
        assert_eq!(second["title"], "Fallback");
        assert_eq!(second["heroTitle"], "🎯  Fallback");
        assert_eq!(second["subtitle"], "Collection");
        assert!(second["poster"].as_str().unwrap().starts_with("/nuvio/collections/art/c1/-/backdrop?v="), "{}", second["poster"]);
        assert_eq!(second["poster"], second["background"]);
        assert_eq!(second["hideTitle"], false);

        // The card's art path hash changes with the source URL; the URL itself never appears.
        assert!(!hub.to_string().contains("https://cdn.test/"), "no raw artwork URLs in hub JSON");
        let mut changed = docs.clone();
        changed[0].folders[0].cover_image_url = Some("https://cdn.test/cover-v2.webp".into());
        let changed_row = collection_folder_row(&changed[0], &changed[0].folders[0]);
        assert_ne!(first["poster"], changed_row["poster"]);
    }

    #[test]
    fn local_save_verifies_durable_row_queues_outbox_and_forget_cleans_profile() {
        let backend = Arc::new(TestBackend::new(Vec::new()));
        let (shim, dir, store) = test_shim(backend, "save-outbox");
        let docs = sample();
        shim.save_local_collections(1, docs.clone()).expect("save local");
        assert_eq!(load_collections(&store, 1).unwrap(), Some(docs.clone()));
        let outbox = read_outbox(&store, 1).expect("outbox marker");
        assert!(outbox.pending);
        assert_eq!(outbox.attempts, 0);
        assert_eq!(outbox.revision, 1);
        let listed = body(&shim.handle(&get("/nuvio/collections", &[])));
        assert_eq!(listed["revision"], 1);
        assert_eq!(listed["pendingPush"], true);
        assert_eq!(listed["collections"].as_array().unwrap().len(), 1);

        // Failure records attempts and exponential backoff; success only clears the pushed revision.
        record_push_failure(&store, 1, 1, 1_000_000);
        let failed = read_outbox(&store, 1).unwrap();
        assert_eq!(failed.attempts, 1);
        assert_eq!(failed.next_attempt_ms, 1_000_000 + 60_000);
        record_push_failure(&store, 1, 1, 2_000_000);
        let failed = read_outbox(&store, 1).unwrap();
        assert_eq!(failed.attempts, 2);
        assert_eq!(failed.next_attempt_ms, 2_000_000 + 120_000);
        assert_eq!(push_backoff_ms(1), 60_000);
        assert_eq!(push_backoff_ms(2), 120_000);
        assert_eq!(push_backoff_ms(50), OUTBOX_BACKOFF_CEILING_MS);
        clear_outbox_after_success(&store, 1, 1);
        assert!(read_outbox(&store, 1).is_none(), "a landed push clears the outbox");

        write_outbox(
            &store,
            1,
            &CollectionsOutbox { pending: true, attempts: 0, next_attempt_ms: 0, revision: 3 },
        )
        .unwrap();
        clear_outbox_after_success(&store, 1, 2);
        assert!(read_outbox(&store, 1).is_some(), "a stale success cannot clear a newer edit");
        clear_outbox_after_success(&store, 1, 3);
        assert!(read_outbox(&store, 1).is_none());

        // A second save bumps the revision; forget removes row, outbox, stamp and cached pages.
        shim.save_local_collections(1, docs).expect("save local again");
        assert_eq!(read_outbox(&store, 1).unwrap().revision, 2);
        write_pull_stamp(Some(&store), 1, 12345);
        let page_key = format!("1\u{0}fp\u{0}sig\u{0}1");
        shim.collections.cache_put(
            &page_key,
            SourcePage {
                items: vec![preview("cached")],
                has_more: false,
                next_skip: 0,
                skip_step: 100,
                supports_skip: false,
                at: 1,
                label: "Cached".into(),
            },
        );
        assert!(read_pull_stamp(Some(&store), 1).is_some());
        shim.collections_forget_profile(1);
        assert_eq!(load_collections(&store, 1).unwrap(), None);
        assert!(read_outbox(&store, 1).is_none());
        assert!(read_pull_stamp(Some(&store), 1).is_none());
        assert!(shim.collections.cache_get(&page_key).is_none());
        assert!(shim.collections_for_active().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn art_routes_project_shim_paths_serve_data_and_bound_payloads() {
        let backend = Arc::new(TestBackend::new(Vec::new()));
        let (shim, dir, store) = test_shim(backend, "art-routes");
        let png = b"\x89PNG\r\n\x1a\nfake-png-body";
        let gif = b"GIF89a\x01\x00\x01\x00\x00\x00\x00;";
        let cover = format!("data:image/png;base64,{}", plx_base::b64::encode(png));
        let focus_gif = format!("data:image/gif;base64,{}", plx_base::b64::encode(gif));
        let docs = collections::parse_value(&json!([{
            "id": "c1",
            "title": "Collection",
            "backdropImageUrl": "https://cdn.test/collection.webp",
            "folders": [{
                "id": "f1",
                "title": "Folder",
                "coverImageUrl": cover,
                "heroBackdropUrl": "https://cdn.test/hero.webp",
                "titleLogoUrl": "data:image/svg+xml;base64,PHN2Zy8+",
                "focusGifUrl": focus_gif,
                "focusGifEnabled": true,
                "sources": []
            }, {
                "id": "f2",
                "title": "Gif as cover",
                "coverImageUrl": format!("data:image/gif;base64,{}", plx_base::b64::encode(gif)),
                "sources": []
            }]
        }]));
        save_collections(&store, 1, &docs).expect("seed");

        // Presentation JSON never carries the raw data/remote URL; every art field is a shim path.
        let hub = collection_hub_json(&docs[0]);
        let text = hub.to_string();
        assert!(!text.contains("data:"), "no inline data URL in hub JSON");
        assert!(!text.contains("https://cdn.test/"), "no remote URL in hub JSON");
        let row = &hub["Metadata"][0];
        let cover_path = row["poster"].as_str().unwrap().to_string();
        assert!(cover_path.starts_with("/nuvio/collections/art/c1/f1/cover?v="), "{cover_path}");
        assert!(row["focusGifUrl"].as_str().unwrap().starts_with("/nuvio/collections/art/c1/f1/gif?v="));
        assert!(row["titleLogoUrl"].as_str().unwrap().starts_with("/nuvio/collections/art/c1/f1/logo?v="));
        let get_url = |url: &str| {
            match url.split_once('?') {
                Some((path, query)) => {
                    let (k, v) = query.split_once('=').unwrap_or((query, ""));
                    get(path, &[(k, v)])
                }
                None => get(url, &[]),
            }
        };

        // Direct route: data URLs decode in-process with their role's media type.
        let response = shim.handle(&get_url(&cover_path));
        assert_eq!(response.status, 200);
        assert_eq!(response.content_type, "image/png");
        assert_eq!(response.body, png);
        let gif_path = row["focusGifUrl"].as_str().unwrap();
        let response = shim.handle(&get_url(gif_path));
        assert_eq!(response.status, 200);
        assert_eq!(response.content_type, "image/gif");
        assert_eq!(response.body, gif);

        // The v hash is part of the key: a mismatched version is not served.
        let wrong_hash = format!(
            "/nuvio/collections/art/c1/f1/cover?v={:016x}",
            art_hash("something else")
        );
        assert_eq!(shim.handle(&get_url(&wrong_hash)).status, 404);

        // Role gate: GIF is focus-art only, and SVG logos are hidden rather than broken.
        let row2 = &hub["Metadata"][1];
        let gif_as_cover = row2["poster"].as_str().unwrap();
        assert_eq!(shim.handle(&get_url(gif_as_cover)).status, 404);
        let svg_logo = row["titleLogoUrl"].as_str().unwrap();
        assert_eq!(shim.handle(&get_url(svg_logo)).status, 404);

        // A remote HTTPS source is a redirect with the remote URL, never an inline body.
        let hero_path = format!(
            "/nuvio/collections/art/c1/f1/hero?v={:016x}",
            art_hash("https://cdn.test/hero.webp")
        );
        let response = shim.handle(&get_url(&hero_path));
        assert_eq!(response.status, 302);
        assert_eq!(
            response.headers.iter().find(|(k, _)| k == "Location").map(|(_, v)| v.as_str()),
            Some("https://cdn.test/hero.webp")
        );

        // The /photo proxy the poster pipeline uses resolves the same stable path, including data:.
        let response = shim.handle(&get("/photo/:/transcode", &[("url", &cover_path)]));
        assert_eq!(response.status, 200);
        assert_eq!(response.body, png);
        let response = shim.handle(&get("/photo/:/transcode", &[("url", gif_path)]));
        assert_eq!(response.status, 200);
        assert_eq!(response.body, gif);

        // Over-limit data URLs are refused whole (413), never truncated or decoded.
        let too_big = format!("data:image/png;base64,{}", "A".repeat(MAX_ART_DATA_BYTES / 3 * 4 + 8));
        match decode_data_art(ArtRole::Cover, &too_big) {
            Err(response) => assert_eq!(response.status, 413),
            Ok(_) => panic!("over-limit data URL must be refused"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn tmdb_test_server(
        handler: impl Fn(&str) -> Value + Send + Sync + 'static,
    ) -> (String, Arc<Mutex<Vec<String>>>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind TMDB fixture");
        let port = listener.local_addr().expect("fixture address").port();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen_thread = Arc::clone(&seen);
        let handler = Arc::new(handler);
        let _ = plx_net::net::global_init();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let handler = Arc::clone(&handler);
                let seen = Arc::clone(&seen_thread);
                std::thread::spawn(move || {
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 4096];
                    while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                        let Ok(n) = stream.read(&mut chunk) else { return };
                        if n == 0 {
                            return;
                        }
                        buf.extend_from_slice(&chunk[..n]);
                    }
                    let head = String::from_utf8_lossy(&buf);
                    let target = head
                        .lines()
                        .next()
                        .and_then(|line| line.split_whitespace().nth(1))
                        .unwrap_or("")
                        .to_string();
                    seen.lock().unwrap_or_else(|e| e.into_inner()).push(target.clone());
                    let body = serde_json::to_vec(&handler(&target)).unwrap_or_default();
                    let head = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(head.as_bytes());
                    let _ = stream.write_all(&body);
                    let _ = stream.flush();
                });
            }
        });
        (format!("http://127.0.0.1:{port}/3"), seen)
    }

    fn tmdb_source(value: Value) -> TmdbSource {
        match collections::normalize_source(&value).expect("TMDB source") {
            CollectionSource::Tmdb(source) => source,
            other => panic!("expected TMDB source, got {other:?}"),
        }
    }

    #[test]
    fn tmdb_sources_resolve_endpoints_filters_and_paging_through_the_client() {
        let (base, seen) = tmdb_test_server(|target| {
            let path = target.split('?').next().unwrap_or("");
            match path {
                "/3/list/1234" => json!({
                    "id": 1234, "name": "Fixture List", "page": 1, "total_pages": 2,
                    "items": [
                        {"id": 101, "media_type": "movie", "title": "List Movie", "release_date": "2020-01-01", "vote_average": 7.5, "vote_count": 90},
                        {"id": 201, "media_type": "tv", "name": "List Show", "first_air_date": "2021-02-02", "vote_average": 8.5, "vote_count": 10},
                        {"id": 101, "media_type": "movie", "title": "List Movie Duplicate"}
                    ]
                }),
                "/3/collection/10" => json!({
                    "id": 10, "name": "Fixture Saga",
                    "parts": [
                        {"id": 2, "title": "Second", "release_date": "2019-01-01", "vote_count": 20},
                        {"id": 1, "title": "First", "release_date": "2018-01-01", "vote_count": 30}
                    ]
                }),
                "/3/person/525/combined_credits" => json!({
                    "cast": [{"id": 301, "media_type": "movie", "title": "Cast Film", "release_date": "2010-01-01"}],
                    "crew": [
                        {"id": 401, "media_type": "movie", "title": "Directed Film", "job": "Director", "release_date": "2014-01-01"},
                        {"id": 402, "media_type": "movie", "title": "Produced Film", "job": "Producer"}
                    ]
                }),
                "/3/discover/movie" => json!({
                    "page": 1, "total_pages": 2, "total_results": 4,
                    "results": [
                        {"id": 501, "title": "Company Film", "release_date": "2022-03-04", "vote_average": 8.0, "vote_count": 500},
                        {"id": 502, "title": "Second Film", "release_date": "2021-01-01"}
                    ]
                }),
                "/3/discover/tv" => json!({
                    "page": 1, "total_pages": 2, "total_results": 4,
                    "results": [
                        {"id": 601, "name": "Network Show", "first_air_date": "2020-04-05", "vote_average": 7.0, "vote_count": 300}
                    ]
                }),
                _ => json!({"error": "not found", "path": path}),
            }
        });
        let client = TmdbClient::with_endpoint("test-key", &base);

        let list = tmdb_source(json!({
            "provider": "tmdb", "tmdbSourceType": "LIST", "title": "My List",
            "tmdbId": 1234, "mediaType": "MOVIE", "sortBy": "vote_average.desc"
        }));
        let page = fetch_tmdb_page_with(&client, &list, 1, "en_us", "2026-12-22").unwrap();
        assert_eq!(page.label, "My List");
        assert_eq!(page.items.len(), 2, "duplicate removed");
        assert_eq!(page.items[0].id, "tmdb:201", "rating sort puts 8.5 first");
        assert_eq!(page.items[0].type_, "series");
        assert_eq!(page.has_more, true);
        assert_eq!(page.supports_skip, true);
        assert_eq!(page.skip_step, 20);
        assert_eq!(page.next_skip, 20);

        let collection_source = tmdb_source(json!({
            "provider": "tmdb", "tmdbSourceType": "COLLECTION", "title": "Saga",
            "tmdbId": 10, "mediaType": "MOVIE", "sortBy": "vote_count.desc"
        }));
        let page = fetch_tmdb_page_with(&client, &collection_source, 1, "en", "2026-12-22").unwrap();
        assert_eq!(page.items[0].name, "First");
        assert_eq!(page.has_more, false);
        assert_eq!(page.supports_skip, false);
        assert_eq!(page.next_skip, 0);

        let director = tmdb_source(json!({
            "provider": "tmdb", "tmdbSourceType": "DIRECTOR", "title": "Director",
            "tmdbId": 525, "mediaType": "MOVIE"
        }));
        let page = fetch_tmdb_page_with(&client, &director, 1, "en", "2026-12-22").unwrap();
        assert_eq!(page.items.len(), 1);
        assert_eq!(page.items[0].name, "Directed Film");

        let company = tmdb_source(json!({
            "provider": "tmdb", "tmdbSourceType": "COMPANY", "title": "Company Movies",
            "tmdbId": 420, "mediaType": "MOVIE", "sortBy": "first_air_date.desc",
            "filters": {"releaseDateLte": "2024-12-31", "withWatchProviders": "8|1796"}
        }));
        let page = fetch_tmdb_page_with(&client, &company, 1, "en", "2026-12-22").unwrap();
        assert_eq!(page.items.len(), 2);
        assert_eq!(page.items[0].id, "tmdb:501");
        assert_eq!(page.has_more, true);
        assert_eq!(page.next_skip, 20);

        let network = tmdb_source(json!({
            "provider": "tmdb", "tmdbSourceType": "NETWORK", "title": "Netflix Originals",
            "tmdbId": 213, "mediaType": "MOVIE", "sortBy": "primary_release_date.desc",
            "filters": {"withoutGenres": "10763|10767|10766", "releaseDateGte": "2012-01-01"}
        }));
        let page = fetch_tmdb_page_with(&client, &network, 1, "en", "2026-12-22").unwrap();
        assert_eq!(page.items.len(), 1);
        assert_eq!(page.items[0].type_, "series", "NETWORK discovers TV");
        assert_eq!(page.has_more, true);

        let paths = seen.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let path_for = |prefix: &str| {
            paths
                .iter()
                .find(|path| path.starts_with(prefix))
                .unwrap_or_else(|| panic!("missing request {prefix}: {paths:?}"))
                .clone()
        };
        let list_req = path_for("/3/list/1234?");
        assert!(list_req.contains("language=en-US"), "{list_req}");
        assert!(list_req.contains("page=1"), "{list_req}");
        assert!(list_req.contains("api_key=test-key"), "{list_req}");
        let collection_req = path_for("/3/collection/10?");
        assert!(collection_req.contains("language=en"), "{collection_req}");
        let director_req = path_for("/3/person/525/combined_credits?");
        assert!(director_req.contains("language=en"), "{director_req}");
        let movie_req = path_for("/3/discover/movie?");
        assert!(movie_req.contains("sort_by=primary_release_date.desc"), "{movie_req}");
        assert!(movie_req.contains("with_companies=420"), "{movie_req}");
        assert!(movie_req.contains("primary_release_date.lte=2024-12-31"), "{movie_req}");
        assert!(movie_req.contains("watch_region=US"), "{movie_req}");
        assert!(movie_req.contains("with_watch_providers=8%7C1796"), "{movie_req}");
        assert!(movie_req.contains("with_watch_monetization_types=flatrate%7Cfree%7Cads%7Crent%7Cbuy"), "{movie_req}");
        let tv_req = path_for("/3/discover/tv?");
        assert!(tv_req.contains("sort_by=first_air_date.desc"), "{tv_req}");
        assert!(tv_req.contains("with_networks=213"), "{tv_req}");
        assert!(tv_req.contains("first_air_date.gte=2012-01-01"), "{tv_req}");
        assert!(tv_req.contains("first_air_date.lte=2026-12-22"), "{tv_req}");
        assert!(tv_req.contains("with_status=0%7C3%7C4"), "{tv_req}");

        let missing = tmdb_source(json!({
            "provider": "tmdb", "tmdbSourceType": "LIST", "mediaType": "MOVIE"
        }));
        let before = seen.lock().unwrap().len();
        let error = fetch_tmdb_page_with(&client, &missing, 1, "en", "2026-12-22").unwrap_err();
        assert_eq!(error, "TMDB list id is missing");
        assert_eq!(seen.lock().unwrap().len(), before, "a missing id never reaches HTTP");
        assert_eq!(utc_date_from_days(0), "1970-01-01");
        assert_eq!(utc_date_from_days(1), "1970-01-02");
    }

    #[test]
    fn every_perfect_collections_addon_source_has_a_native_tmdb_plan() {
        let docs = collections::parse_json(PERFECT_FIXTURE);
        let mut addon_sources = 0usize;
        let mut missing = Vec::new();
        for doc in &docs {
            for folder in &doc.folders {
                for source in &folder.sources {
                    if let CollectionSource::Addon(addon) = source {
                        addon_sources += 1;
                        if native_tmdb_plan(addon).is_none() {
                            missing.push(addon.catalog_id.clone());
                        }
                    }
                }
            }
        }
        assert_eq!(addon_sources, 174);
        assert!(missing.is_empty(), "unmapped AIO catalogs: {missing:?}");
    }

    #[test]
    fn native_tmdb_fallback_maps_aio_catalog_ids_without_the_addon() {
        let (base, seen) = tmdb_test_server(|target| {
            let path = target.split('?').next().unwrap_or("");
            let (id, title, name) = if path.contains("/tv") {
                (701, "Fallback Show", "Fallback Show")
            } else {
                (702, "Fallback Film", "Fallback Film")
            };
            let item = if path.contains("/tv") {
                json!({"id": id, "name": name, "first_air_date": "2020-01-01", "vote_average": 8.0, "vote_count": 100})
            } else {
                json!({"id": id, "title": title, "release_date": "2020-01-01", "vote_average": 8.0, "vote_count": 100})
            };
            json!({"page": 1, "total_pages": 2, "total_results": 40, "results": [item]})
        });
        let client = TmdbClient::with_endpoint("test-key", &base);
        let source = |catalog_id: &str, type_: &str| AddonSource {
            addon_id: "aio-metadata".into(),
            type_: type_.into(),
            catalog_id: catalog_id.into(),
            ..Default::default()
        };

        let netflix = native_tmdb_plan(&source("tmdb.discover.movie.streaming.netflix", "movie")).unwrap();
        assert_eq!(netflix.media_type, MediaType::Movie);
        let page = fetch_native_tmdb_page_with(&client, &netflix, 1, "en-US", "2026-12-22").unwrap();
        assert_eq!(page.label, "Netflix");
        assert_eq!(page.items[0].id, "tmdb:702");
        assert!(page.has_more);
        assert_eq!(page.next_skip, 20);

        let genre = native_tmdb_plan(&source("tmdb.discover.series.genres.sci-fi-fantasy", "series")).unwrap();
        assert_eq!(genre.media_type, MediaType::Tv);
        let theme = native_tmdb_plan(&source("tmdb.discover.movie.theme.time-travel", "movie")).unwrap();
        let studio = native_tmdb_plan(&source("tmdb.discover.movie.studios.ghibli", "movie")).unwrap();
        let decade = native_tmdb_plan(&source("tmdb.discover.series.decades.1990s", "series")).unwrap();
        let runtime = native_tmdb_plan(&source("tmdb.discover.movie.runtime.epic", "movie")).unwrap();
        let world = native_tmdb_plan(&source("tmdb.discover.movie.world.japanese", "movie")).unwrap();
        let trending = native_tmdb_plan(&source("tmdb.trending", "series")).unwrap();
        let top_rated = native_tmdb_plan(&source("tmdb.top_rated", "movie")).unwrap();
        let mal = native_tmdb_plan(&source("mal.top_anime", "anime")).unwrap();
        let recommended = native_tmdb_plan(&source("trakt.recommendations.movies", "movie")).unwrap();
        assert!(matches!(recommended.endpoint, NativeTmdbEndpoint::Trending));
        assert!(native_tmdb_plan(&source("some.custom.catalog", "movie")).is_none());

        let movies = [
            (&genre, "tmdb.discover.series.genres"), // only checks fetch mapping below
        ];
        let _ = movies;
        fetch_native_tmdb_page_with(&client, &genre, 1, "en-US", "2026-12-22").unwrap();
        fetch_native_tmdb_page_with(&client, &theme, 1, "en-US", "2026-12-22").unwrap();
        fetch_native_tmdb_page_with(&client, &studio, 1, "en-US", "2026-12-22").unwrap();
        fetch_native_tmdb_page_with(&client, &decade, 1, "en-US", "2026-12-22").unwrap();
        fetch_native_tmdb_page_with(&client, &runtime, 1, "en-US", "2026-12-22").unwrap();
        fetch_native_tmdb_page_with(&client, &world, 1, "en-US", "2026-12-22").unwrap();
        fetch_native_tmdb_page_with(&client, &trending, 1, "en-US", "2026-12-22").unwrap();
        fetch_native_tmdb_page_with(&client, &top_rated, 1, "en-US", "2026-12-22").unwrap();
        fetch_native_tmdb_page_with(&client, &mal, 1, "en-US", "2026-12-22").unwrap();

        let paths = seen.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let find = |needle: &str| {
            paths
                .iter()
                .find(|p| p.contains(needle))
                .unwrap_or_else(|| panic!("missing {needle}: {paths:?}"))
                .clone()
        };
        let n = find("with_watch_providers=8%7C1796%7C175");
        assert!(n.contains("watch_region=US"), "{n}");
        assert!(n.contains("vote_count.gte=50"), "{n}");
        assert!(!n.contains("with_watch_monetization_types"), "{n}");
        assert!(n.contains("with_release_type=4%7C5%7C6"), "{n}");
        assert!(find("with_genres=10765").contains("/3/discover/tv?"), "{paths:?}");
        assert!(find("with_keywords=4379%7C10854%7C186760").contains("/3/discover/movie?"));
        assert!(find("with_companies=10342").contains("/3/discover/movie?"));
        let d = find("first_air_date.gte=1990-01-01");
        assert!(d.contains("first_air_date.lte=1999-12-31"), "{d}");
        assert!(d.contains("vote_count.gte=10"), "{d}");
        assert!(d.contains("vote_average.gte=5"), "{d}");
        assert!(d.contains("with_status=0%7C3%7C4%7C5"), "{d}");
        assert!(find("with_runtime.gte=181").contains("/3/discover/movie?"));
        assert!(find("with_original_language=ja").contains("/3/discover/movie?"));
        assert!(!find("with_original_language=ja").contains("with_origin_country"));
        assert!(find("/3/trending/tv/week").contains("page=1"));
        assert!(find("vote_count.gte=500").contains("vote_average.desc"));
        assert!(paths.iter().any(|p| p.contains("/3/discover/tv?") && p.contains("with_genres=16") && p.contains("with_original_language=ja") && p.contains("vote_average.desc")), "{paths:?}");
    }

    #[test]
    fn trakt_sources_resolve_paging_and_error_states_through_the_client() {
        use std::io::{Read, Write};
        use std::sync::Arc;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind Trakt fixture");
        let port = listener.local_addr().expect("fixture address").port();
        let seen = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen_thread = Arc::clone(&seen);
        let _ = plx_net::net::global_init();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(5)));
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    let Ok(n) = stream.read(&mut chunk) else { break };
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                }
                let head = String::from_utf8_lossy(&buf);
                let target = head
                    .lines()
                    .next()
                    .and_then(|line| line.split_whitespace().nth(1))
                    .unwrap_or("")
                    .to_string();
                seen_thread.lock().unwrap_or_else(|e| e.into_inner()).push(target.clone());
                let path = target.split('?').next().unwrap_or("");
                let (status, page_count, body): (u16, Option<&str>, Value) =
                    if path == "/lists/77/items/movie" {
                        (200, Some("2"), json!([
                            {"type": "movie", "movie": {
                                "title": "Trakt Film", "year": 2024,
                                "ids": {"trakt": 9, "tmdb": 90},
                                "overview": "Overview", "rating": 7.8, "runtime": 120,
                                "genres": ["drama"],
                                "images": {
                                    "poster": ["media.trakt.tv/poster.webp"],
                                    "fanart": ["media.trakt.tv/fanart.webp"],
                                    "logo": ["media.trakt.tv/logo.png"]
                                }
                            }},
                            {"type": "movie", "movie": {
                                "title": "Second Film",
                                "ids": {"imdb": "tt1234567", "trakt": 10},
                                "images": {"poster": ["media.trakt.tv/p2.webp"]}
                            }}
                        ]))
                    } else if path == "/lists/78/items/show" {
                        (200, Some("1"), json!([
                            {"type": "show", "show": {
                                "title": "Trakt Show", "year": 2023,
                                "ids": {"trakt": 8, "tmdb": 70},
                                "first_aired": "2023-02-01",
                                "images": {"fanart": ["media.trakt.tv/sfanart.webp"]}
                            }}
                        ]))
                    } else if path == "/lists/401/items/movie" {
                        (401, None, json!({"error": "unauthorized"}))
                    } else if path == "/lists/403/items/movie" {
                        (403, None, json!({"error": "forbidden"}))
                    } else if path == "/lists/404/items/movie" {
                        (404, None, json!({"error": "not found"}))
                    } else if path == "/lists/429/items/movie" {
                        (429, None, json!({"error": "rate limited"}))
                    } else if path == "/lists/500/items/movie" {
                        (500, None, json!({"error": "server"}))
                    } else {
                        (404, None, json!([]))
                    };
                let bytes = serde_json::to_vec(&body).unwrap_or_default();
                let page_header = page_count
                    .map(|value| format!("X-Pagination-Page-Count: {value}\r\n"))
                    .unwrap_or_default();
                let reason = match status {
                    200 => "OK",
                    401 => "Unauthorized",
                    403 => "Forbidden",
                    404 => "Not Found",
                    429 => "Too Many Requests",
                    _ => "Error",
                };
                let header = format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\n{page_header}Content-Length: {}\r\nConnection: close\r\n\r\n",
                    bytes.len()
                );
                let _ = stream.write_all(header.as_bytes());
                let _ = stream.write_all(&bytes);
                let _ = stream.flush();
            }
        });
        let client = TraktClient::with_endpoint("test-key", &format!("http://127.0.0.1:{port}"));

        let movies = trakt_source(json!({
            "provider": "trakt", "title": "Trakt Movies", "traktListId": 77,
            "mediaType": "MOVIE", "sortBy": "votes", "sortHow": "desc"
        }));
        let page = fetch_trakt_page_with(&client, &movies, 1).unwrap();
        assert_eq!(page.label, "Trakt Movies");
        assert_eq!(page.items.len(), 2);
        assert_eq!(page.items[0].id, "tmdb:90");
        assert_eq!(page.items[0].poster.as_deref(), Some("https://media.trakt.tv/poster.webp"));
        assert_eq!(page.items[0].background.as_deref(), Some("https://media.trakt.tv/fanart.webp"));
        assert_eq!(page.items[1].id, "tt1234567");
        assert!(page.has_more);
        assert!(page.supports_skip);
        assert_eq!(page.skip_step, 50);
        assert_eq!(page.next_skip, 50);
        let page2 = fetch_trakt_page_with(&client, &movies, 2).unwrap();
        assert!(!page2.has_more, "page 2 is the last of two pages");
        assert!(!page2.supports_skip);
        assert_eq!(page2.next_skip, 50);

        let shows = trakt_source(json!({
            "provider": "trakt", "title": "Trakt Shows", "traktListId": 78,
            "mediaType": "TV", "sortBy": "popularity", "sortHow": "desc"
        }));
        let page = fetch_trakt_page_with(&client, &shows, 1).unwrap();
        assert_eq!(page.items.len(), 1);
        assert_eq!(page.items[0].id, "tmdb:70");
        assert_eq!(page.items[0].type_, "series");
        assert_eq!(page.items[0].background.as_deref(), Some("https://media.trakt.tv/sfanart.webp"));
        assert!(!page.has_more);

        for id in [401, 403, 404] {
            let source = trakt_source(json!({
                "provider": "trakt", "title": "Private", "traktListId": id,
                "mediaType": "MOVIE"
            }));
            assert_eq!(
                fetch_trakt_page_with(&client, &source, 1).unwrap_err(),
                "Trakt list not found or not public"
            );
        }
        let limited = trakt_source(json!({
            "provider": "trakt", "title": "Limited", "traktListId": 429, "mediaType": "MOVIE"
        }));
        assert_eq!(
            fetch_trakt_page_with(&client, &limited, 1).unwrap_err(),
            "Trakt rate limit reached"
        );
        let broken = trakt_source(json!({
            "provider": "trakt", "title": "Broken", "traktListId": 500, "mediaType": "MOVIE"
        }));
        assert_eq!(
            fetch_trakt_page_with(&client, &broken, 1).unwrap_err(),
            "Could not load Trakt list (500)"
        );
        let no_key = TraktClient::with_endpoint("", "http://127.0.0.1:9");
        assert_eq!(
            fetch_trakt_page_with(&no_key, &movies, 1).unwrap_err(),
            "Trakt source is not available"
        );

        let seen = seen.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let movie_req = seen
            .iter()
            .find(|target| target.starts_with("/lists/77/items/movie?"))
            .unwrap_or_else(|| panic!("missing movie request: {seen:?}"));
        assert!(movie_req.contains("sort_by=votes"), "{movie_req}");
        assert!(movie_req.contains("sort_how=desc"), "{movie_req}");
        assert!(movie_req.contains("limit=50"), "{movie_req}");
        assert!(
            seen.iter().any(|target| {
                target.starts_with("/lists/77/items/movie?") && target.contains("page=2")
            }),
            "second page was not requested: {seen:?}"
        );
        let show_req = seen
            .iter()
            .find(|target| target.starts_with("/lists/78/items/show?"))
            .unwrap_or_else(|| panic!("missing show request: {seen:?}"));
        assert!(show_req.contains("sort_by=popularity"), "{show_req}");
        assert!(show_req.contains("sort_how=desc"), "{show_req}");
    }

    fn trakt_source(value: Value) -> TraktSource {
        match collections::normalize_source(&value) {
            Some(CollectionSource::Trakt(source)) => source,
            other => panic!("expected a Trakt source, got {other:?}"),
        }
    }

    #[test]
    fn folder_items_with_tmdb_ids_get_synthetic_detail_keys() {
        let backend = Arc::new(TestBackend::new(Vec::new()));
        let (shim, dir, _store) = test_shim(backend, "tmdb-rows");
        let items = vec![
            MetaPreview {
                id: "tmdb:603".into(),
                type_: "movie".into(),
                name: "The Matrix".into(),
                poster: Some("https://image.test/p603.jpg".into()),
                release_info: Some("1999".into()),
                imdb_rating: Some("8.2".into()),
                ..Default::default()
            },
            MetaPreview {
                id: "tmdb:1396".into(),
                type_: "series".into(),
                name: "Breaking Bad".into(),
                ..Default::default()
            },
            MetaPreview {
                id: "tt0133093".into(),
                type_: "movie".into(),
                name: "Addon Movie".into(),
                ..Default::default()
            },
        ];
        let rows = shim.collection_item_rows(&items);
        assert_eq!(rows[0]["ratingKey"], "1000000603");
        assert_eq!(rows[0]["key"], "/library/metadata/1000000603");
        assert_eq!(rows[0]["type"], "movie");
        assert_eq!(rows[0]["title"], "The Matrix");
        assert_eq!(rows[0]["year"], 1999);
        assert!(rows[0]["audienceRating"].is_number());
        assert_eq!(rows[1]["ratingKey"], "2000001396");
        assert_eq!(rows[1]["key"], "/library/metadata/2000001396");
        assert_eq!(rows[1]["type"], "show");
        assert_eq!(rows[1]["title"], "Breaking Bad");
        let addon_key: i64 = rows[2]["ratingKey"].as_str().unwrap().parse().unwrap();
        assert!(addon_key < 1_000_000_000, "non-TMDB previews keep ordinary slot keys");
        let _ = std::fs::remove_dir_all(&dir);
    }


    fn manager_doc(id: &str, title: &str) -> Value {
        json!({
            "id": id,
            "title": title,
            "viewMode": "TABBED_GRID",
            "futureField": {"kept": true},
            "folders": [{
                "id": "f1",
                "title": "Folder",
                "tileShape": "SQUARE",
                "sources": [{
                    "provider": "addon",
                    "addonId": "aio-metadata",
                    "type": "movie",
                    "catalogId": "tmdb.top"
                }]
            }]
        })
    }

    #[test]
    fn manager_crud_validates_preserves_unknown_fields_and_lists_catalogs() {
        let mut backend = TestBackend::new(Vec::new());
        backend.editor_catalogs.push(CollectionCatalogInfo {
            addon_id: "aio-metadata".into(),
            addon_name: "AIOMetadata".into(),
            addon_base_url: "https://aio.example/manifest.json".into(),
            type_: "movie".into(),
            catalog_id: "tmdb.top".into(),
            catalog_name: "Top".into(),
            genres: vec!["Action".into()],
        });
        let (shim, dir, store) = test_shim(Arc::new(backend), "manager-crud");

        let first = manager_snapshot(&shim);
        assert_eq!(first["profile"], 1);
        assert_eq!(first["collections"], json!([]));
        assert_eq!(first["pendingPush"], false);
        assert_eq!(first["catalogs"].as_array().unwrap().len(), 1);
        assert_eq!(first["catalogs"][0]["addonId"], "aio-metadata");
        assert_eq!(first["catalogs"][0]["catalogId"], "tmdb.top");
        assert_eq!(first["catalogs"][0]["genres"], json!(["Action"]));

        assert!(manager_save(&shim, None, manager_doc("c1", "")).unwrap_err().contains("missing a title"));
        assert_eq!(collections_for_profile(&shim, 1).len(), 0, "a rejected save leaves the document alone");

        manager_save(&shim, None, manager_doc("c1", "First")).expect("save first");
        let snapshot = manager_snapshot(&shim);
        assert_eq!(snapshot["collections"].as_array().unwrap().len(), 1);
        assert_eq!(snapshot["collections"][0]["id"], "c1");
        assert_eq!(snapshot["collections"][0]["futureField"], json!({"kept": true}));
        assert_eq!(snapshot["pendingPush"], true);
        assert!(read_outbox(&store, 1).is_some_and(|record| record.pending));

        assert!(manager_save(&shim, None, manager_doc("c1", "Duplicate"))
            .unwrap_err()
            .contains("already in use"));
        manager_save(&shim, None, manager_doc("c2", "Second")).expect("save second");
        manager_reorder(&shim, 0, 1).expect("reorder");
        let ids: Vec<String> = collections_for_profile(&shim, 1)
            .into_iter()
            .map(|collection| collection.id)
            .collect();
        assert_eq!(ids, vec!["c2".to_string(), "c1".to_string()]);

        let mut edited = manager_doc("c1", "Edited");
        edited["newerClientField"] = json!(7);
        manager_save(&shim, Some(1), edited).expect("save edit");
        let loaded = load_collections(&store, 1).unwrap().unwrap();
        assert_eq!(loaded[1].title, "Edited");
        assert_eq!(loaded[1].extra["newerClientField"], json!(7));
        assert_eq!(loaded[1].extra["futureField"], json!({"kept": true}));

        manager_delete(&shim, 0).expect("delete first");
        assert_eq!(collections_for_profile(&shim, 1).len(), 1);
        assert!(manager_delete(&shim, 9).unwrap_err().contains("Collection not found"));

        manager_import_json(&shim, r#"[
            {"id":"i1","title":"Import One","folders":[]},
            {"id":"i2","title":"Import Two","folders":[]}
        ]"#)
        .expect("import json");
        assert_eq!(collections_for_profile(&shim, 1).len(), 2);
        assert!(manager_import_json(&shim, "[]").unwrap_err().contains("at least one"));
        assert!(manager_import_json(&shim, r#"[{"id":"x","title":"X","folders":[{"id":"f","title":"F","sources":[{"provider":"tmdb"}]}]}]"#)
            .unwrap_err()
            .contains("Source 1"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn editor_lookups_resolve_tmdb_and_trakt_picker_rows() {
        let (base, seen) = tmdb_test_server(|target| {
            let path = target.split('?').next().unwrap_or("");
            match path {
                "/3/search/company" => json!({"results": [{"id": 420, "name": "Warner", "logo_path": "/l.png"}]}),
                "/3/search/collection" => json!({"results": [{"id": 10, "name": "Matrix Collection", "poster_path": "/c.png"}]}),
                "/3/search/keyword" => json!({"results": [{"id": 99, "name": "space"}]}),
                "/3/search/person" => json!({"results": [{"id": 638, "name": "Nolan", "profile_path": "/p.jpg"}]}),
                "/3/genre/movie/list" => json!({"genres": [{"id": 28, "name": "Action"}]}),
                "/3/list/123" => json!({"id": 123, "name": "Fixture List", "page": 1, "total_pages": 1, "items": []}),
                "/3/collection/10" => json!({"id": 10, "name": "Matrix Collection", "poster_path": "/c.png", "parts": []}),
                "/3/person/638" => json!({"id": 638, "name": "Nolan", "profile_path": "/p.jpg"}),
                "/3/company/420" => json!({"id": 420, "name": "Warner", "logo_path": "/l.png"}),
                "/3/network/213" => json!({"id": 213, "name": "HBO", "logo_path": "/n.png"}),
                _ => json!({"results": []}),
            }
        });
        let tmdb = TmdbClient::with_endpoint("key", &base);
        let rows = tmdb_lookup_with(&tmdb, "en", "tmdb:search:person", "nolan").unwrap();
        assert_eq!(rows[0]["id"], "638");
        assert_eq!(rows[0]["title"], "Nolan");
        assert!(rows[0]["imageUrl"].as_str().unwrap().ends_with("/w185/p.jpg"), "{rows:?}");
        let rows = tmdb_lookup_with(&tmdb, "en", "tmdb:search:collection", "matrix").unwrap();
        assert_eq!(rows[0]["id"], "10");
        assert_eq!(rows[0]["subtitle"], "TMDB collection");
        let rows = tmdb_lookup_with(&tmdb, "en", "tmdb:search:company", "warner").unwrap();
        assert_eq!(rows[0]["title"], "Warner");
        let rows = tmdb_lookup_with(&tmdb, "en", "tmdb:search:keyword", "space").unwrap();
        assert_eq!(rows[0]["id"], "99");
        let rows = tmdb_lookup_with(&tmdb, "en", "tmdb:genres:movie", "").unwrap();
        assert_eq!(rows[0]["title"], "Action");
        let rows = tmdb_lookup_with(&tmdb, "en", "tmdb:import:COLLECTION", "https://www.themoviedb.org/collection/10").unwrap();
        assert_eq!(rows[0]["title"], "Matrix Collection");
        assert_eq!(rows[0]["subtitle"], "TMDB collection");
        let rows = tmdb_lookup_with(&tmdb, "en", "tmdb:import:LIST", "123").unwrap();
        assert_eq!(rows[0]["title"], "Fixture List");
        let rows = tmdb_lookup_with(&tmdb, "en", "tmdb:import:PERSON", "638").unwrap();
        assert_eq!(rows[0]["subtitle"], "TMDB person");
        let rows = tmdb_lookup_with(&tmdb, "en", "tmdb:import:COMPANY", "420").unwrap();
        assert_eq!(rows[0]["subtitle"], "TMDB company");
        let rows = tmdb_lookup_with(&tmdb, "en", "tmdb:import:NETWORK", "213").unwrap();
        assert_eq!(rows[0]["subtitle"], "TMDB network");
        assert!(tmdb_lookup_with(&tmdb, "en", "tmdb:import:DISCOVER", "1").unwrap_err().contains("Discover"));
        assert!(tmdb_lookup_with(&tmdb, "en", "tmdb:import:LIST", "not-an-id").unwrap_err().contains("Enter a TMDB ID"));
        assert!(seen.lock().unwrap().iter().any(|path| path.starts_with("/3/search/person?") && path.contains("query=nolan")));

        // Trakt picker rows over a loopback public-list server.
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind Trakt fixture");
        let port = listener.local_addr().expect("fixture address").port();
        let _ = plx_net::net::global_init();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    let Ok(n) = stream.read(&mut chunk) else { break };
                    if n == 0 { break; }
                    buf.extend_from_slice(&chunk[..n]);
                }
                let head = String::from_utf8_lossy(&buf);
                let target = head.lines().next().and_then(|l| l.split_whitespace().nth(1)).unwrap_or("").to_string();
                let path = target.split('?').next().unwrap_or("");
                let body = match path {
                    "/lists/trending" => json!([{"like_count": 3, "list": {"name": "Trending List", "ids": {"trakt": 77}, "user": {"username": "nuvio"}, "images": {"posters": ["media.trakt.tv/p.jpg"]}}}]),
                    "/lists/popular" => json!([{"list": {"name": "Popular List", "ids": {"trakt": 79}}}]),
                    "/search/list" => json!([{"type": "list", "list": {"name": "Search List", "ids": {"trakt": 88}}}]),
                    "/lists/77" => json!({"name": "Imported List", "ids": {"trakt": 77}, "images": {"posters": ["media.trakt.tv/p2.jpg"]}}),
                    _ => json!({"error": "not found"}),
                };
                let bytes = serde_json::to_vec(&body).unwrap();
                let header = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", bytes.len());
                let _ = stream.write_all(header.as_bytes());
                let _ = stream.write_all(&bytes);
                let _ = stream.flush();
            }
        });
        let trakt = TraktClient::with_endpoint("test-key", &format!("http://127.0.0.1:{port}"));
        let rows = trakt_lookup_with(&trakt, "trakt:trending", "").unwrap();
        assert_eq!(rows[0]["id"], "77");
        assert_eq!(rows[0]["title"], "Trending List");
        assert_eq!(rows[0]["imageUrl"], "https://media.trakt.tv/p.jpg");
        let rows = trakt_lookup_with(&trakt, "trakt:popular", "").unwrap();
        assert_eq!(rows[0]["title"], "Popular List");
        let rows = trakt_lookup_with(&trakt, "trakt:search", "sci-fi").unwrap();
        assert_eq!(rows[0]["id"], "88");
        let rows = trakt_lookup_with(&trakt, "trakt:import", "https://trakt.tv/lists/77").unwrap();
        assert_eq!(rows[0]["id"], "77");
        assert_eq!(rows[0]["title"], "Imported List");
        assert_eq!(rows.len(), 1);
        assert!(trakt_lookup_with(&trakt, "trakt:bogus", "").is_err());
    }

    fn rpc_test_server() -> (String, Arc<Mutex<Value>>, Arc<Mutex<Vec<(String, Value)>>>, Arc<std::sync::atomic::AtomicBool>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind RPC fixture");
        let port = listener.local_addr().expect("fixture address").port();
        let remote = Arc::new(Mutex::new(Value::Array(Vec::new())));
        let seen = Arc::new(Mutex::new(Vec::new()));
        let fail_push = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (remote_t, seen_t, fail_t) = (Arc::clone(&remote), Arc::clone(&seen), Arc::clone(&fail_push));
        let _ = plx_net::net::global_init();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                let header_end = loop {
                    if let Some(index) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        break index + 4;
                    }
                    let Ok(n) = stream.read(&mut chunk) else { break 0 };
                    if n == 0 { break 0; }
                    buf.extend_from_slice(&chunk[..n]);
                };
                if header_end == 0 { continue; }
                let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
                let content_length = head.lines()
                    .find_map(|line| line.strip_prefix("content-length: ").or_else(|| line.strip_prefix("Content-Length: ")))
                    .and_then(|value| value.trim().parse::<usize>().ok())
                    .unwrap_or(0);
                while buf.len() < header_end + content_length {
                    let Ok(n) = stream.read(&mut chunk) else { break };
                    if n == 0 { break; }
                    buf.extend_from_slice(&chunk[..n]);
                }
                let body = serde_json::from_slice::<Value>(&buf[header_end..header_end + content_length.min(buf.len().saturating_sub(header_end))]).unwrap_or(Value::Null);
                let path = head.lines().next().and_then(|line| line.split_whitespace().nth(1)).unwrap_or("").to_string();
                seen_t.lock().unwrap_or_else(|e| e.into_inner()).push((path.clone(), body.clone()));
                let (status, payload) = if path == "/rest/v1/rpc/sync_pull_collections" {
                    let remote_value = remote_t.lock().unwrap_or_else(|e| e.into_inner()).clone();
                    (200, json!([{"collections_json": remote_value}]))
                } else if path == "/rest/v1/rpc/sync_push_collections" {
                    if fail_t.load(std::sync::atomic::Ordering::SeqCst) {
                        (503, json!({"error": "fixture"}))
                    } else {
                        let collections = body.get("p_collections_json").cloned().unwrap_or(json!([]));
                        *remote_t.lock().unwrap_or_else(|e| e.into_inner()) = collections;
                        (200, json!([]))
                    }
                } else {
                    (404, json!({"error": "not found"}))
                };
                let bytes = serde_json::to_vec(&payload).unwrap();
                let reason = if status == 200 { "OK" } else { "Service Unavailable" };
                let header = format!("HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", bytes.len());
                let _ = stream.write_all(header.as_bytes());
                let _ = stream.write_all(&bytes);
                let _ = stream.flush();
            }
        });
        (format!("http://127.0.0.1:{port}"), remote, seen, fail_push)
    }

    #[test]
    fn mock_account_push_and_pull_respect_outbox_and_durable_state() {
        let (base, remote, seen, fail_push) = rpc_test_server();
        plx_stremio::nuvio::configure(plx_stremio::nuvio::Config {
            backend_url: base,
            fallback_url: String::new(),
            publishable_key: "test-key".into(),
            ..Default::default()
        });
        let backend = Arc::new(TestBackend::new(Vec::new()));
        let dir = scratch("mock-sync");
        let store = Store::open_at(&dir.join("shim/nuvio.redb")).expect("store");
        let expires = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() + 3600;
        store
            .put(
                Table::AccountSession,
                "session",
                &serde_json::to_vec(&json!({
                    "access_token": "test-access",
                    "refresh_token": "test-refresh",
                    "user_id": "test-user",
                    "expires_at_unix": expires,
                    "profile_id": "1",
                    "preferences": {}
                }))
                .unwrap(),
            )
            .unwrap();
        let shim = Arc::new(Shim::new(
            backend as Arc<dyn Backend>,
            Config { store: Some(store.clone()), ..Default::default() },
        ));

        // A local edit queues the durable outbox; a pull while it is pending is refused and
        // leaves the pending local document untouched.
        let local = manager_doc("local", "Local");
        manager_save(&shim, None, local.clone()).expect("local save");
        let remote_doc = manager_doc("remote", "Remote");
        *remote.lock().unwrap() = json!([remote_doc.clone()]);
        assert!(!pull_profile(&shim, 1, true), "a pending outbox blocks a remote pull");
        assert_eq!(collections_for_profile(&shim, 1)[0].id, "local");
        assert!(!seen.lock().unwrap().iter().any(|(path, _)| path == "/rest/v1/rpc/sync_pull_collections"));

        // A failed push records backoff and keeps the dirty document; the next drain pushes the
        // full array with the legacy catalogSources projection and clears the outbox.
        fail_push.store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(!do_push(&shim, 1));
        let failed = read_outbox(&store, 1).expect("outbox after failure");
        assert!(failed.pending);
        assert_eq!(failed.attempts, 1);
        assert!(failed.next_attempt_ms > 0);
        let saved_local = manager_snapshot(&shim)["collections"][0].clone();
        assert_eq!(saved_local["id"], "local");
        fail_push.store(false, std::sync::atomic::Ordering::SeqCst);
        {
            let mut record = read_outbox(&store, 1).unwrap();
            record.next_attempt_ms = 0;
            write_outbox(&store, 1, &record).unwrap();
        }
        assert!(drain_outbox(&shim, 1), "the retry lands");
        assert!(read_outbox(&store, 1).is_none(), "a successful push clears the outbox");
        let pushed = seen.lock().unwrap().iter().find_map(|(path, body)| {
            (path == "/rest/v1/rpc/sync_push_collections").then_some(body.clone())
        }).expect("push request");
        assert_eq!(pushed["p_profile_id"], 1);
        assert_eq!(pushed["p_collections_json"][0]["id"], "local");
        assert_eq!(
            pushed["p_collections_json"][0]["folders"][0]["catalogSources"][0]["catalogId"],
            "tmdb.top"
        );

        // A remote change lands on the next pull and is persisted to the durable row.
        *remote.lock().unwrap() = json!([remote_doc.clone()]);
        write_pull_stamp(Some(&store), 1, 0);
        assert!(pull_profile(&shim, 1, true), "pull applies when the outbox is clean");
        assert_eq!(collections_for_profile(&shim, 1)[0].id, "remote");
        assert_eq!(load_collections(&store, 1).unwrap().unwrap()[0].id, "remote");
        // Empty remote never wipes a non-empty local document.
        *remote.lock().unwrap() = json!([]);
        write_pull_stamp(Some(&store), 1, 0);
        assert!(!pull_profile(&shim, 1, true));
        assert_eq!(collections_for_profile(&shim, 1)[0].id, "remote");

        plx_stremio::nuvio::configure(plx_stremio::nuvio::Config::default());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
