//! What the shim persists: the ratingKey table (so a key the app cached — Continue Watching, the
//! last-opened page, the image cache's keys — means the same title after a restart) and the local
//! watch state (PMS keeps watch state server-side; this server is the only one there is).

// every durable record lives in the one redb file (`plx_nuvio_store`). The old
// fork's keys.tsv / watch.json / meta-cache.jsonl / enrich-cache.jsonl are migrated once on first
// open and never written again.
use std::collections::HashMap;
use std::path::Path;

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// The first ratingKey handed out. Section keys are 1 and 2; keeping items far above them means a
/// stray `/library/metadata/1` can never alias a section.
pub const FIRST_KEY: i64 = 10_000;

/// A Stremio-side identity of something the app can open.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Ident {
    /// A movie or series (any Stremio type) by its addon id.
    Title { type_: String, id: String },
    /// Season `n` of a series.
    Season { series: String, n: u32 },
    /// An episode: the series id and the episode's video id.
    Episode { series: String, video: String },
}

impl Ident {
    fn encode(&self) -> String {
        match self {
            Ident::Title { type_, id } => format!("t\t{type_}\t{id}"),
            Ident::Season { series, n } => format!("s\t{series}\t{n}"),
            Ident::Episode { series, video } => format!("e\t{series}\t{video}"),
        }
    }
    fn decode(s: &str) -> Option<Ident> {
        let mut p = s.splitn(3, '\t');
        let (k, a, b) = (p.next()?, p.next()?, p.next()?);
        Some(match k {
            "t" => Ident::Title { type_: a.into(), id: b.into() },
            "s" => Ident::Season { series: a.into(), n: b.parse().ok()? },
            "e" => Ident::Episode { series: a.into(), video: b.into() },
            _ => return None,
        })
    }
}

/// Append-only key table: line N (0-based) is ratingKey `FIRST_KEY + N`.
pub struct Keys {
    inner: Mutex<KeysInner>,
}

#[derive(Default)]
struct KeysInner {
    by_key: Vec<Ident>,
    by_ident: HashMap<Ident, i64>,
}

impl Keys {
    pub fn open(dir: Option<&Path>) -> Keys {
        let mut inner = KeysInner::default();
        // one JSON row in the single redb file. The slot-for-slot placeholder
        // rule is unchanged, so a key the app already cached keeps its meaning after migration.
        let rows = plx_nuvio_store::get()
            .and_then(|s| s.get(plx_nuvio_store::Table::Keys, "ids"))
            .and_then(|bytes| serde_json::from_slice::<Vec<String>>(&bytes).ok())
            .or_else(|| {
                let legacy = dir?.join("keys.tsv");
                let text = std::fs::read_to_string(legacy).ok()?;
                let rows: Vec<String> = text.lines().map(str::to_string).collect();
                if let Ok(bytes) = serde_json::to_vec(&rows) {
                    let _ = plx_nuvio_store::get()?.put(plx_nuvio_store::Table::Keys, "ids", &bytes);
                }
                Some(rows)
            });
        if let Some(rows) = rows {
            for line in rows {
                let ident = Ident::decode(&line).unwrap_or(Ident::Title { type_: String::new(), id: format!("\u{0}{}", inner.by_key.len()) });
                let key = FIRST_KEY + inner.by_key.len() as i64;
                inner.by_ident.insert(ident.clone(), key);
                inner.by_key.push(ident);
            }
        }
        Keys { inner: Mutex::new(inner) }
    }

    fn save(g: &KeysInner) {
        let Some(store) = plx_nuvio_store::get() else { return };
        let rows: Vec<String> = g.by_key.iter().map(Ident::encode).collect();
        if let Ok(bytes) = serde_json::to_vec(&rows) {
            let _ = store.put(plx_nuvio_store::Table::Keys, "ids", &bytes);
        }
    }

    pub fn key_of(&self, ident: &Ident) -> i64 {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(k) = g.by_ident.get(ident) {
            return *k;
        }
        let key = FIRST_KEY + g.by_key.len() as i64;
        g.by_ident.insert(ident.clone(), key);
        g.by_key.push(ident.clone());
        Self::save(&g);
        key
    }

    pub fn ident(&self, key: i64) -> Option<Ident> {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let i = usize::try_from(key - FIRST_KEY).ok()?;
        g.by_key.get(i).cloned()
    }
}

/// One item's watch state. Times in ms, stamps in unix seconds.
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct Watch {
    pub offset_ms: i64,
    pub duration_ms: i64,
    pub view_count: i64,
    pub last_viewed_at: i64,
    /// The source last played for this item, so a resume re-selects that file
    /// instead of re-deriving it from whatever escape currently ranks first.
    /// Local-only: the account watch-progress schema has no source column, so
    /// this never leaves the TV.
    pub last_stream: Option<LastStream>,
}

/// A stable identity of one playable stream: the addon that offered it plus a
/// release identity that survives re-ranking. Never a signed URL (those expire
/// and carry credentials), and never the arrival index (that shifts as addons
/// answer). Two streams match last-stream identity only on the fields below.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct LastStream {
    pub addon: String,
    pub info_hash: Option<String>,
    pub file_idx: Option<u32>,
    pub filename: Option<String>,
    pub size_bytes: Option<u64>,
    pub height: Option<u32>,
    pub label: String,
}

#[derive(Default, serde::Serialize, serde::Deserialize)]
#[serde(default)]
struct WatchFile {
    /// ratingKey (as a string: JSON keys) → state.
    items: HashMap<String, Watch>,
    /// The row snapshot of every item with progress, so Continue Watching draws without a fetch.
    rows: HashMap<String, serde_json::Value>,
    /// `content_id|video_id` → the ratingKey this device pushed it under, so a resume point pulled
    /// back from the account lands on the same item instead of a duplicate keyed by its TMDB id.
    account_keys: HashMap<String, i64>,
}

/// Watch state is a person's viewing record, so each Nuvio profile slot gets its own row in the
/// one redb file. The legacy single `state` row is migrated as profile 1; content caches stay
/// shared because they hold no viewer identity.
pub struct WatchState {
    inner: Mutex<WatchFile>,
    profile: AtomicU32,
}

fn watch_key(index: u32) -> String {
    format!("state:{index}")
}

fn stored_profile() -> u32 {
    plx_nuvio_store::get()
        .and_then(|s| s.get(plx_nuvio_store::Table::AccountSession, "session"))
        .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
        .and_then(|v| v["profile_id"].as_str().and_then(|s| s.parse::<u32>().ok()).filter(|n| (1..=6).contains(n)))
        .unwrap_or(1)
}

pub fn now_secs() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

impl WatchState {
    pub fn open(dir: Option<&Path>) -> WatchState {
        // watch state moved from watch.json to the one redb file. The JSON document is unchanged;
        // the old single row is profile 1's state, and the old file is a one-time migration source.
        let index = stored_profile();
        let loaded = plx_nuvio_store::get()
            .and_then(|s| s.get(plx_nuvio_store::Table::Watch, &watch_key(index))
                .or_else(|| (index == 1).then(|| s.get(plx_nuvio_store::Table::Watch, "state")).flatten()))
            .and_then(|b| serde_json::from_slice::<WatchFile>(&b).ok())
            .or_else(|| {
                let bytes = std::fs::read(dir?.join("watch.json")).ok()?;
                let parsed = serde_json::from_slice::<WatchFile>(&bytes).ok()?;
                if let Ok(encoded) = serde_json::to_vec(&parsed) {
                    let _ = plx_nuvio_store::get()?.put(plx_nuvio_store::Table::Watch, &watch_key(1), &encoded);
                }
                Some(parsed)
            });
        WatchState {
            inner: Mutex::new(loaded.unwrap_or_default()),
            profile: AtomicU32::new(index),
        }
    }

    /// Swap the active profile's local watch state. Called on the profile worker BEFORE the
    /// account's resume points are pulled, so a switch never merges one person's progress into
    /// another's. The outgoing state is persisted under its own slot first.
    pub fn set_profile(&self, index: u32) {
        let old = self.profile.swap(index, Ordering::SeqCst);
        if old == index {
            return;
        }
        if let (Some(store), Ok(bytes)) = (plx_nuvio_store::get(),
            serde_json::to_vec(&*self.inner.lock().unwrap_or_else(|e| e.into_inner()))) {
            let _ = store.put(plx_nuvio_store::Table::Watch, &watch_key(old), &bytes);
        }
        // A fresh slot, or a legacy single row on profile 1, is the only starting state. The
        // watch.json migration is deliberately NOT repeated here — it belongs to first boot.
        let loaded = plx_nuvio_store::get()
            .and_then(|s| s.get(plx_nuvio_store::Table::Watch, &watch_key(index))
                .or_else(|| (index == 1).then(|| s.get(plx_nuvio_store::Table::Watch, "state")).flatten()))
            .and_then(|b| serde_json::from_slice::<WatchFile>(&b).ok())
            .unwrap_or_default();
        *self.inner.lock().unwrap_or_else(|e| e.into_inner()) = loaded;
    }

    fn save(&self, g: &WatchFile) {
        let Some(store) = plx_nuvio_store::get() else { return };
        if let Ok(bytes) = serde_json::to_vec(g) {
            let _ = store.put(plx_nuvio_store::Table::Watch, &watch_key(self.profile.load(Ordering::SeqCst)), &bytes);
        }
    }

    pub fn get(&self, key: i64) -> Watch {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.items.get(&key.to_string()).cloned().unwrap_or_default()
    }

    /// A playback position report. Past 90% counts as watched, as PMS does.
    pub fn progress(&self, key: i64, offset_ms: i64, duration_ms: i64, row: Option<serde_json::Value>) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let w = g.items.entry(key.to_string()).or_default();
        w.last_viewed_at = now_secs();
        if duration_ms > 0 {
            w.duration_ms = duration_ms;
        }
        if w.duration_ms > 0 && offset_ms * 10 >= w.duration_ms * 9 {
            w.view_count += 1;
            w.offset_ms = 0;
            w.last_stream = None;
        } else {
            w.offset_ms = offset_ms.max(0);
        }
        if let Some(r) = row {
            g.rows.insert(key.to_string(), r);
        }
        self.save(&g);
    }

    /// Remember the source just played for this item, so the next resume
    /// re-selects it while it is still offered. Storage only: a viewer picker
    /// choice updates the fingerprint via the same path the player uses.
    pub fn set_last_stream(&self, key: i64, last: LastStream) {
        if last.addon.is_empty() && last.info_hash.is_none() && last.filename.is_none() {
            return;
        }
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let w = g.items.entry(key.to_string()).or_default();
        w.last_stream = Some(last);
        self.save(&g);
    }

    /// The source remembered for this item, if one was played and not cleared.
    pub fn last_stream(&self, key: i64) -> Option<LastStream> {
        self.get(key).last_stream
    }

    /// Forget the remembered source (a finished or removed resume point must
    /// not promote a stale file the viewer no longer wants).
    pub fn clear_last_stream(&self, key: i64) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(w) = g.items.get_mut(&key.to_string()) {
            w.last_stream = None;
        }
        self.save(&g);
    }

    /// Apply a resume point pulled from the account. The newer side wins: a local report made after
    /// the remote one is the truth, so the merge only lands when `last_viewed_at` is at least the
    /// local stamp. Returns whether anything changed (so a caller can log/report a real merge).
    pub fn merge_remote(
        &self,
        key: i64,
        offset_ms: i64,
        duration_ms: i64,
        last_viewed_at: i64,
        row: Option<serde_json::Value>,
    ) -> bool {
        if offset_ms <= 0 {
            return false;
        }
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let w = g.items.entry(key.to_string()).or_default();
        if last_viewed_at < w.last_viewed_at {
            return false;
        }
        w.offset_ms = offset_ms;
        if duration_ms > 0 {
            w.duration_ms = duration_ms;
        }
        w.last_viewed_at = last_viewed_at;
        if let Some(r) = row {
            g.rows.insert(key.to_string(), r);
        }
        self.save(&g);
        true
    }

    /// Remember which local item an account resume point was pushed under.
    pub fn bind_account_key(&self, content_id: &str, video_id: &str, key: i64) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.account_keys.insert(format!("{content_id}|{video_id}"), key);
        self.save(&g);
    }

    pub fn account_key(&self, content_id: &str, video_id: &str) -> Option<i64> {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.account_keys.get(&format!("{content_id}|{video_id}")).copied()
    }

    pub fn scrobble(&self, key: i64, watched: bool) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let w = g.items.entry(key.to_string()).or_default();
        w.offset_ms = 0;
        if watched {
            w.view_count += 1;
            w.last_viewed_at = now_secs();
            w.last_stream = None;
        } else {
            w.view_count = 0;
        }
        self.save(&g);
    }

    pub fn clear_progress(&self, key: i64) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(w) = g.items.get_mut(&key.to_string()) {
            w.offset_ms = 0;
            w.last_stream = None;
        }
        self.save(&g);
    }

    /// Items with a resume point, most recent first, with their row snapshots.
    pub fn in_progress(&self) -> Vec<(i64, Watch, serde_json::Value)> {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut v: Vec<_> = g
            .items
            .iter()
            .filter(|(_, w)| w.offset_ms > 0)
            .filter_map(|(k, w)| Some((k.parse().ok()?, w.clone(), g.rows.get(k)?.clone())))
            .collect();
        v.sort_by_key(|(_, w, _)| -w.last_viewed_at);
        v
    }

    /// The same resume rows for a profile OTHER than the active one, read straight from that
    /// profile's durable redb row. At a switch boundary `set_profile` has not run yet (it waits for
    /// the watch sink, after the addon fetch), so `inner` still describes the outgoing viewer while
    /// the incoming Home is already being painted. This reads the incoming profile's own key
    /// without touching `self.profile` or `self.inner`, so no person's progress can leak into
    /// another's. A missing or corrupt row is an ordinary cache miss — an empty Vec, never an error.
    // watch state is already durable per profile; the switch hold can paint the
    // incoming viewer's Continue Watching from it instead of waiting for the watch sink.
    pub fn in_progress_for(&self, profile: u32) -> Vec<(i64, Watch, serde_json::Value)> {
        let file = plx_nuvio_store::get()
            .and_then(|s| {
                s.get(plx_nuvio_store::Table::Watch, &watch_key(profile))
                    .or_else(|| (profile == 1).then(|| s.get(plx_nuvio_store::Table::Watch, "state")).flatten())
            })
            .and_then(|b| serde_json::from_slice::<WatchFile>(&b).ok())
            .unwrap_or_default();
        let mut v: Vec<_> = file
            .items
            .iter()
            .filter(|(_, w)| w.offset_ms > 0)
            .filter_map(|(k, w)| Some((k.parse().ok()?, w.clone(), file.rows.get(k)?.clone())))
            .collect();
        v.sort_by_key(|(_, w, _)| -w.last_viewed_at);
        v
    }
}

/// How long a series' meta stays usable — in memory and in the persisted log. Its `videos` array
/// IS the episode list (`seasons_of`/`episodes_of` read it), so it has to refresh as episodes air.
pub const META_TTL_SERIES: Duration = Duration::from_secs(6 * 3600);
/// A movie's meta does not change once released, so the warm start may keep it far longer.
pub const META_TTL_MOVIE: Duration = Duration::from_secs(30 * 24 * 3600);

/// The TTL for one row. Anything that is not a series is treated as a movie: the addon types the
/// shim serves are `movie` and `series` (`is_series` in `shim_pms`), and a longer life is the
/// safer default for a type this cache does not know.
fn meta_ttl(type_: &str) -> i64 {
    if type_ == "series" {
        META_TTL_SERIES.as_secs() as i64
    } else {
        META_TTL_MOVIE.as_secs() as i64
    }
}
/// The most titles kept in memory; past it the oldest fetch is dropped.
const META_ROWS: usize = 400;
/// Rewrite the log once it passes this, down to about [`META_COMPACT`] bytes.

#[derive(serde::Serialize, serde::Deserialize)]
struct MetaRow {
    #[serde(rename = "type")]
    type_: String,
    id: String,
    /// Unix seconds when the addon answered.
    at: i64,
    meta: plx_stremio::model::Meta,
}

/// The addon-meta cache, with a warm-start copy on disk.
///
/// A restart used to make every detail open cold. The rows are the expensive part (a series meta
/// can be ~65 KB), so they are appended to `meta-cache.jsonl` as they land — the last line for a
/// key wins at load — and the log is rewritten down to [`META_COMPACT`] when it grows past
/// [`META_LOG_LIMIT`]. Appending one small line is what keeps this off the request path; the
/// write itself runs on the shared persistence worker.
/// one row per title in the one redb file. The old append-only JSONL log and its
/// compaction machinery are gone; `plx_nuvio_store::NuvioCache` supplies the TTL envelope.
pub struct MetaCache {
    rows: Mutex<HashMap<(String, String), (i64, Arc<plx_stremio::model::Meta>)>>,
}

fn cache_key(type_: &str, id: &str) -> String {
    format!("{type_}\t{id}")
}

/// Decode a row written by this cache. Rows written before the store's TTL envelope was adopted
/// are plain JSON; new rows are `[8-byte big-endian expiry][JSON]` (`cache_put`). Both must reload,
/// or the first boot after the switch would lose the warm start.
// the fork owns both caches and the store; this reads the fork's own two on-disk
// formats so the TTL envelope switch needs no data migration and cannot drop a still-live title.
fn decode_cached<T: serde::de::DeserializeOwned>(bytes: &[u8]) -> Option<T> {
    serde_json::from_slice(bytes).ok().or_else(|| serde_json::from_slice(bytes.get(8..)?).ok())
}

impl MetaCache {
    pub fn open(dir: Option<&Path>) -> Arc<MetaCache> {
        let now = now_secs();
        let mut rows = HashMap::new();
        let mut skipped = 0;
        let mut legacy = Vec::new();
        let stored = plx_nuvio_store::get()
            .map(|s| s.list(plx_nuvio_store::Table::MetaCache))
            .unwrap_or_default();
        if stored.is_empty() {
            if let Some(dir) = dir {
                if let Ok(text) = std::fs::read_to_string(dir.join("meta-cache.jsonl")) {
                    for line in text.lines() {
                        match serde_json::from_str::<MetaRow>(line) {
                            Ok(row) => legacy.push(row),
                            Err(_) => skipped += 1,
                        }
                    }
                }
            }
        }
        let legacy_keys: Vec<String> = legacy.iter().map(|r| cache_key(&r.type_, &r.id)).collect();
        let parsed = stored
            .iter()
            .filter_map(|(key, bytes)| decode_cached::<MetaRow>(bytes).map(|row| (key.clone(), row)))
            .chain(legacy.into_iter().map(|row| (cache_key(&row.type_, &row.id), row)))
            .collect::<Vec<_>>();
        // only rows still in the OLD plain-JSON format need a write transaction
        // at boot. Rewriting every live row on every launch put O(N) redb commits on the boot path;
        // after this one-time migration the 8-byte TTL envelope is already on disk.
        let needs_envelope: std::collections::HashSet<String> = stored
            .iter()
            .filter(|(_, bytes)| serde_json::from_slice::<MetaRow>(bytes).is_ok())
            .map(|(key, _)| key.clone())
            .chain(legacy_keys)
            .collect();
        for (key, row) in parsed {
            if now.saturating_sub(row.at) >= meta_ttl(&row.type_) {
                // expired rows used to be skipped in memory but left in the store,
                // so a title never reopened kept its (large) JSON row forever and the 50 MiB
                // cleanup mistook it for a far-future row. Delete it here instead.
                if let Some(store) = plx_nuvio_store::get() {
                    let _ = store.remove(plx_nuvio_store::Table::MetaCache, &key);
                }
                continue;
            }
            rows.insert((row.type_, row.id), (row.at, Arc::new(row.meta)));
        }
        if let Some(store) = plx_nuvio_store::get() {
            for ((type_, id), (at, meta)) in &rows {
                if !needs_envelope.contains(&cache_key(type_, id)) {
                    continue;
                }
                let row = MetaRow { type_: type_.clone(), id: id.clone(), at: *at, meta: (**meta).clone() };
                if let Ok(bytes) = serde_json::to_vec(&row) {
                    // use the store's TTL envelope so purge/shed can see these
                    // heavy rows; the row's own `at` stays authoritative for in-memory freshness.
                    let _ = store.cache_put(
                        plx_nuvio_store::NuvioCache::Meta,
                        &cache_key(type_, id),
                        Duration::from_secs(meta_ttl(type_) as u64),
                        &bytes,
                    );
                }
            }
        }
        let _ = skipped;
        Arc::new(MetaCache { rows: Mutex::new(rows) })
    }

    pub fn get(&self, type_: &str, id: &str) -> Option<Arc<plx_stremio::model::Meta>> {
        let rows = self.rows.lock().unwrap_or_else(|e| e.into_inner());
        let (at, meta) = rows.get(&(type_.to_string(), id.to_string()))?;
        (now_secs().saturating_sub(*at) < meta_ttl(type_)).then(|| Arc::clone(meta))
    }

    pub fn insert(self: &Arc<Self>, type_: &str, id: &str, meta: Arc<plx_stremio::model::Meta>) {
        let at = now_secs();
        let key = (type_.to_string(), id.to_string());
        {
            let mut rows = self.rows.lock().unwrap_or_else(|e| e.into_inner());
            if !rows.contains_key(&key) && rows.len() >= META_ROWS {
                if let Some(oldest) = rows.iter().min_by_key(|(_, (at, _))| *at).map(|(k, _)| k.clone()) {
                    rows.remove(&oldest);
                }
            }
            rows.insert(key, (at, Arc::clone(&meta)));
        }
        let row = MetaRow { type_: type_.to_string(), id: id.to_string(), at, meta: (*meta).clone() };
        if let (Some(store), Ok(bytes)) = (plx_nuvio_store::get(), serde_json::to_vec(&row)) {
            let _ = store.cache_put(
                plx_nuvio_store::NuvioCache::Meta,
                &cache_key(type_, id),
                Duration::from_secs(meta_ttl(type_) as u64),
                &bytes,
            );
        }
    }

    /// Forget everything — the addon set changed, so the metas may describe other content.
    pub fn clear(self: &Arc<Self>) {
        self.rows.lock().unwrap_or_else(|e| e.into_inner()).clear();
        plx_nuvio_store::clear_table(plx_nuvio_store::Table::MetaCache);
    }

    /// Drop only the rows a provider set can no longer answer, and keep everything still
    /// reachable warm. `keep` is the set of enabled provider transport URLs **plus the baked
    /// providers** the shim always has (Cinemeta and Nuvio Catalog), so disabling an installed
    /// addon whose data the baked one still serves loses nothing.
    ///
    /// A row with no provider stamp — written by a build before provenance existed, or by a test
    /// fake — cannot be proven still valid, so it is dropped on a meta-set change. Returns how
    /// many rows went, for one log line.
    pub fn retain_providers(self: &Arc<Self>, keep: &std::collections::HashSet<String>) -> usize {
        let dropped: Vec<(String, String)> = {
            let mut rows = self.rows.lock().unwrap_or_else(|e| e.into_inner());
            let gone: Vec<(String, String)> = rows
                .iter()
                .filter(|(_, (_, meta))| {
                    meta.provider.as_deref().is_none_or(|p| !keep.contains(p))
                })
                .map(|(key, _)| key.clone())
                .collect();
            for key in &gone {
                rows.remove(key);
            }
            gone
        };
        if let Some(store) = plx_nuvio_store::get() {
            for (type_, id) in &dropped {
                let _ = store.remove(plx_nuvio_store::Table::MetaCache, &cache_key(type_, id));
            }
        }
        dropped.len()
    }

    /// Writes are synchronous redb commits now; kept so the old cache's tests still compile.
    #[cfg(test)]
    fn flush_for_test(&self) {}
}

/// TMDB enrichment does not change once a title is out: a cast and a trailer are as stable as the
/// movie's meta, so it is kept as long as a movie's meta is.
pub const ENRICH_TTL: Duration = Duration::from_secs(30 * 24 * 3600);
const ENRICH_ROWS: usize = 800;

/// The `More Like This` titles TMDB listed, in the shape each kind arrives in.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub enum RelatedSource {
    Movies(Vec<plx_stremio::addons_tmdb::TmdbMovie>),
    Shows(Vec<plx_stremio::addons_tmdb::TmdbShow>),
}

/// What the detail page's TMDB enrichment learned, as it was shaped for the Plex dialect. A value
/// that is `None` means the fetch ran and produced nothing (TMDB knows no cast, or the title has
/// no trailer) — an answer worth keeping, which is why it is not conflated with "never enriched"
/// the way a missing cache entry is.
///
/// The related titles are kept as TMDB returned them and rebuilt into rows on each request: a row
/// builder registers the fallback key a click on that card depends on, so a stored row would be a
/// dead card after a restart.
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct Enrichment {
    /// The TMDB id this answer belongs to.
    pub tmdb_id: u64,
    /// The `Role` array.
    pub roles: Option<serde_json::Value>,
    /// The `Extras` object.
    pub extras: Option<serde_json::Value>,
    /// The raw TMDB `videos` answer. The trailer shelf and the play-time alternate picker both
    /// need it; without it each `/extras` request re-fetched `movie_details` just to rediscover
    /// the same ids, which is what made a warm detail open pay ~1.5 s in `related_ms`.
    /// keep it in the one redb row with the rest of the enrichment.
    pub videos: Option<plx_stremio::addons_tmdb::TmdbVideos>,
    /// The recommendation list (`None` on a row written before the shelf was kept).
    pub related: Option<RelatedSource>,
    /// The franchise `/movie/{id}` named, when it named one.
    pub collection_ref: Option<plx_stremio::addons_tmdb::TmdbCollectionRef>,
    /// The franchise's films, attached by the related route once it has fetched them.
    pub collection: Option<plx_stremio::addons_tmdb::TmdbCollection>,
}

impl Enrichment {
    pub fn apply(&self, row: &mut serde_json::Value) {
        if let Some(roles) = &self.roles {
            row["Role"] = roles.clone();
        }
        if let Some(extras) = &self.extras {
            row["Extras"] = extras.clone();
        }
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
struct EnrichRow {
    #[serde(rename = "type")]
    type_: String,
    id: String,
    /// Unix seconds when TMDB answered.
    at: i64,
    enrich: Enrichment,
}

/// The parsed TMDB enrichment, with a warm-start copy in `enrich-cache.jsonl`.
///
/// It is the same append-only log as [`MetaCache`] and for the same reason: without it the first
/// open after every restart pays for TMDB again (`tmdb_ms≈930` in the simulator). Rows are small
/// (a `Role[]` of at most ten people), so the compaction budget is a quarter of the meta log's.
/// one row per title in the one redb file. The old append-only JSONL log and its
/// compaction machinery are gone; `plx_nuvio_store::NuvioCache` supplies the TTL envelope.
pub struct EnrichCache {
    rows: Mutex<HashMap<(String, String), (i64, Arc<Enrichment>)>>,
}

impl EnrichCache {
    pub fn open(dir: Option<&Path>) -> Arc<EnrichCache> {
        let now = now_secs();
        let mut rows = HashMap::new();
        let mut legacy = Vec::new();
        let stored = plx_nuvio_store::get()
            .map(|s| s.list(plx_nuvio_store::Table::EnrichCache))
            .unwrap_or_default();
        if stored.is_empty() {
            if let Some(dir) = dir {
                if let Ok(text) = std::fs::read_to_string(dir.join("enrich-cache.jsonl")) {
                    for line in text.lines() {
                        if let Ok(row) = serde_json::from_str::<EnrichRow>(line) {
                            legacy.push(row);
                        }
                    }
                }
            }
        }
        let legacy_keys: Vec<String> = legacy.iter().map(|r| cache_key(&r.type_, &r.id)).collect();
        let parsed = stored
            .iter()
            .filter_map(|(key, bytes)| decode_cached::<EnrichRow>(bytes).map(|row| (key.clone(), row)))
            .chain(legacy.into_iter().map(|row| (cache_key(&row.type_, &row.id), row)))
            .collect::<Vec<_>>();
        // one-time envelope migration, as in MetaCache::open — no per-launch
        // write transaction for rows that already carry their TTL envelope.
        let needs_envelope: std::collections::HashSet<String> = stored
            .iter()
            .filter(|(_, bytes)| serde_json::from_slice::<EnrichRow>(bytes).is_ok())
            .map(|(key, _)| key.clone())
            .chain(legacy_keys)
            .collect();
        for (key, row) in parsed {
            if now.saturating_sub(row.at) >= ENRICH_TTL.as_secs() as i64 {
                // same cleanup as the meta cache — an enrichment row that is
                // never reopened must not occupy the 50 MiB budget forever.
                if let Some(store) = plx_nuvio_store::get() {
                    let _ = store.remove(plx_nuvio_store::Table::EnrichCache, &key);
                }
                continue;
            }
            rows.insert((row.type_, row.id), (row.at, Arc::new(row.enrich)));
        }
        if let Some(store) = plx_nuvio_store::get() {
            for ((type_, id), (at, enrich)) in &rows {
                if !needs_envelope.contains(&cache_key(type_, id)) {
                    continue;
                }
                let row = EnrichRow { type_: type_.clone(), id: id.clone(), at: *at, enrich: (**enrich).clone() };
                if let Ok(bytes) = serde_json::to_vec(&row) {
                    // the store's TTL envelope lets purge/shed see this row.
                    let _ = store.cache_put(
                        plx_nuvio_store::NuvioCache::Enrich,
                        &cache_key(type_, id),
                        ENRICH_TTL,
                        &bytes,
                    );
                }
            }
        }
        Arc::new(EnrichCache { rows: Mutex::new(rows) })
    }

    pub fn get(&self, type_: &str, id: &str) -> Option<Arc<Enrichment>> {
        let rows = self.rows.lock().unwrap_or_else(|e| e.into_inner());
        let (at, enrich) = rows.get(&(type_.to_string(), id.to_string()))?;
        (now_secs().saturating_sub(*at) < ENRICH_TTL.as_secs() as i64).then(|| Arc::clone(enrich))
    }

    pub fn insert(self: &Arc<Self>, type_: &str, id: &str, enrich: Enrichment) {
        let at = now_secs();
        let key = (type_.to_string(), id.to_string());
        {
            let mut rows = self.rows.lock().unwrap_or_else(|e| e.into_inner());
            if !rows.contains_key(&key) && rows.len() >= ENRICH_ROWS {
                if let Some(oldest) = rows.iter().min_by_key(|(_, (at, _))| *at).map(|(k, _)| k.clone()) {
                    rows.remove(&oldest);
                }
            }
            rows.insert(key, (at, Arc::new(enrich.clone())));
        }
        let row = EnrichRow { type_: type_.to_string(), id: id.to_string(), at, enrich: enrich.clone() };
        if let (Some(store), Ok(bytes)) = (plx_nuvio_store::get(), serde_json::to_vec(&row)) {
            let _ = store.cache_put(
                plx_nuvio_store::NuvioCache::Enrich,
                &cache_key(type_, id),
                ENRICH_TTL,
                &bytes,
            );
        }
    }

    /// Attach a franchise once the related route has fetched its films, so the next open builds
    /// the shelf from disk. The entry may be gone (the addon set changed, or it expired): then
    /// there is nothing to attach the films to.
    pub fn remember_collection(
        self: &Arc<Self>,
        type_: &str,
        id: &str,
        parts: &plx_stremio::addons_tmdb::TmdbCollection,
    ) {
        let Some(current) = self.get(type_, id) else { return };
        if current.collection.is_some() {
            return;
        }
        let mut updated = (*current).clone();
        updated.collection = Some(parts.clone());
        self.insert(type_, id, updated);
    }

    /// Forget everything — the addon set changed, so a type and id may now name other content.
    pub fn clear(self: &Arc<Self>) {
        self.rows.lock().unwrap_or_else(|e| e.into_inner()).clear();
        plx_nuvio_store::clear_table(plx_nuvio_store::Table::EnrichCache);
    }

    /// Writes are synchronous redb commits now; kept so the old cache's tests still compile.
    #[cfg(test)]
    fn flush_for_test(&self) {}
}

#[cfg(test)]
mod tests {
    use super::*;
    static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());
    fn serial() -> std::sync::MutexGuard<'static, ()> {
        SERIAL.lock().unwrap_or_else(|e| e.into_inner())
    }
    use std::path::PathBuf;

    /// the old tests gave each case its own files. The one redb store is
    /// process-wide, so take the shared serial lock and clear the table under test instead.
    fn install_test_store() {
        static STORE: std::sync::OnceLock<()> = std::sync::OnceLock::new();
        STORE.get_or_init(|| {
            let dir = std::env::temp_dir().join(format!("nuvio-shim-test-store-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            let store = plx_nuvio_store::Store::open_at(&dir.join("t.redb")).unwrap();
            let _ = plx_nuvio_store::install(store);
        });
    }

    fn meta(id: &str, name: &str) -> plx_stremio::model::Meta {
        plx_stremio::model::Meta { id: id.into(), type_: "movie".into(), name: name.into(), ..Default::default() }
    }

    fn meta_scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("pmsshim-meta-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_fetched_meta_is_there_after_a_restart() {
        let _serial = serial();
        install_test_store();
        plx_nuvio_store::clear_table(plx_nuvio_store::Table::MetaCache);
        let dir = meta_scratch("restart");
        let cache = MetaCache::open(Some(&dir));
        cache.insert("movie", "tt1", Arc::new(meta("tt1", "Kept")));
        cache.flush_for_test();
        drop(cache);
        let reopened = MetaCache::open(Some(&dir));
        let got = reopened.get("movie", "tt1").expect("the row survived the restart");
        assert_eq!(got.name, "Kept");
    }

    #[test]
    fn meta_rows_get_a_ttl_envelope_and_expired_ones_leave_the_store() {
        let _serial = serial();
        install_test_store();
        let store = plx_nuvio_store::get().unwrap();
        plx_nuvio_store::clear_table(plx_nuvio_store::Table::MetaCache);
        let expired = MetaRow {
            type_: "movie".into(),
            id: "tt-expired".into(),
            at: now_secs() - META_TTL_MOVIE.as_secs() as i64 - 3600,
            meta: meta("tt-expired", "Expired"),
        };
        let live = MetaRow {
            type_: "movie".into(),
            id: "tt-live".into(),
            at: now_secs(),
            meta: meta("tt-live", "Live"),
        };
        // Seed the pre-envelope format: raw JSON, as every warm row was written before this fix.
        for row in [&expired, &live] {
            store.put(
                plx_nuvio_store::Table::MetaCache,
                &cache_key(&row.type_, &row.id),
                &serde_json::to_vec(row).unwrap(),
            ).unwrap();
        }
        let cache = MetaCache::open(None);
        assert!(cache.get("movie", "tt-expired").is_none());
        assert!(store.get(plx_nuvio_store::Table::MetaCache, &cache_key("movie", "tt-expired")).is_none(),
            "an expired row must be deleted, not merely ignored");
        assert_eq!(cache.get("movie", "tt-live").unwrap().name, "Live");
        let wrapped = store.get(plx_nuvio_store::Table::MetaCache, &cache_key("movie", "tt-live")).unwrap();
        let expiry = u64::from_be_bytes(wrapped[..8].try_into().unwrap());
        let now_ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as u64;
        assert!(now_ms < expiry && expiry <= now_ms + META_TTL_MOVIE.as_millis() as u64 + 60_000,
            "the live row must carry a real TTL envelope");
        drop(cache);
        let reopened = MetaCache::open(None);
        assert_eq!(reopened.get("movie", "tt-live").unwrap().name, "Live", "the enveloped row reloads");
    }

    #[test]
    fn a_series_expires_in_hours_and_a_movie_keeps_for_a_month() {
        let _serial = serial();
        install_test_store();
        plx_nuvio_store::clear_table(plx_nuvio_store::Table::MetaCache);
        let dir = meta_scratch("expiry");
        let hours_ago = META_TTL_SERIES.as_secs() as i64 + 3600;
        let months_ago = META_TTL_MOVIE.as_secs() as i64 + 3600;
        let row = |type_: &str, id: &str, name: &str, at: i64| MetaRow {
            type_: type_.into(),
            id: id.into(),
            at,
            meta: plx_stremio::model::Meta { type_: type_.into(), ..meta(id, name) },
        };
        let text = [
            // A show's episode list must refresh as episodes air; a movie's meta does not change.
            row("series", "tt1", "Stale Show", now_secs() - hours_ago),
            row("movie", "tt2", "Old Movie", now_secs() - hours_ago),
            row("movie", "tt3", "Ancient Movie", now_secs() - months_ago),
            row("series", "tt4", "Fresh Show", now_secs()),
        ]
        .iter()
        .map(|row| serde_json::to_string(row).unwrap())
        .chain(std::iter::once("{\"type\":\"movie\",\"id\":\"tt5\",\"at\":0".into()))
        .collect::<Vec<_>>()
        .join("\n");
        std::fs::write(dir.join("meta-cache.jsonl"), text).unwrap();
        let cache = MetaCache::open(Some(&dir));
        assert!(cache.get("series", "tt1").is_none(), "a series past its hours");
        assert_eq!(cache.get("movie", "tt2").unwrap().name, "Old Movie", "a movie keeps for a month");
        assert!(cache.get("movie", "tt3").is_none(), "a movie past its month");
        assert_eq!(cache.get("series", "tt4").unwrap().name, "Fresh Show");
    }

    #[test]
    fn clearing_the_cache_forgets_the_file_too() {
        let _serial = serial();
        install_test_store();
        plx_nuvio_store::clear_table(plx_nuvio_store::Table::MetaCache);
        let dir = meta_scratch("clear");
        let cache = MetaCache::open(Some(&dir));
        cache.insert("movie", "tt5", Arc::new(meta("tt5", "Gone")));
        cache.flush_for_test();
        cache.clear();
        assert!(cache.get("movie", "tt5").is_none());
        assert!(plx_nuvio_store::get().and_then(|s| s.get(plx_nuvio_store::Table::MetaCache, &cache_key("movie", "tt5"))).is_none(),
            "the redb row is gone with the memory");
    }

    fn enrich(tag: &str) -> Enrichment {
        Enrichment {
            roles: Some(serde_json::json!([{"name": tag}])),
            extras: Some(serde_json::json!({"Video": [{"title": tag}]})),
            ..Default::default()
        }
    }

    #[test]
    fn an_enrichment_is_there_after_a_restart() {
        let _serial = serial();
        install_test_store();
        plx_nuvio_store::clear_table(plx_nuvio_store::Table::EnrichCache);
        let dir = meta_scratch("enrich-restart");
        let cache = EnrichCache::open(Some(&dir));
        cache.insert("movie", "tt1", enrich("Kept Actor"));
        cache.flush_for_test();
        drop(cache);
        let reopened = EnrichCache::open(Some(&dir));
        let got = reopened.get("movie", "tt1").expect("the enrichment survived the restart");
        assert_eq!(got.roles.as_ref().unwrap()[0]["name"], "Kept Actor");
        assert_eq!(got.extras.as_ref().unwrap()["Video"][0]["title"], "Kept Actor");
    }

    #[test]
    fn an_enrichment_expires_after_its_month() {
        let _serial = serial();
        install_test_store();
        plx_nuvio_store::clear_table(plx_nuvio_store::Table::EnrichCache);
        let dir = meta_scratch("enrich-expiry");
        let row = |id: &str, at: i64| EnrichRow {
            type_: "movie".into(),
            id: id.into(),
            at,
            enrich: enrich(id),
        };
        let month_ago = ENRICH_TTL.as_secs() as i64 + 3600;
        let text = [
            row("tt1", now_secs() - month_ago),
            row("tt2", now_secs() - 3600),
        ]
        .iter()
        .map(|row| serde_json::to_string(row).unwrap())
        .collect::<Vec<_>>()
        .join("\n");
        std::fs::write(dir.join("enrich-cache.jsonl"), text).unwrap();
        let cache = EnrichCache::open(Some(&dir));
        assert!(cache.get("movie", "tt1").is_none(), "past the month");
        assert!(cache.get("movie", "tt2").is_some(), "within it");
    }

    #[test]
    fn enrich_rows_get_a_ttl_envelope_and_expired_ones_leave_the_store() {
        let _serial = serial();
        install_test_store();
        let store = plx_nuvio_store::get().unwrap();
        plx_nuvio_store::clear_table(plx_nuvio_store::Table::EnrichCache);
        let expired = EnrichRow {
            type_: "movie".into(), id: "tt-expired".into(),
            at: now_secs() - ENRICH_TTL.as_secs() as i64 - 3600,
            enrich: enrich("Expired"),
        };
        let live = EnrichRow {
            type_: "movie".into(), id: "tt-live".into(),
            at: now_secs(), enrich: enrich("Live"),
        };
        for row in [&expired, &live] {
            store.put(
                plx_nuvio_store::Table::EnrichCache,
                &cache_key(&row.type_, &row.id),
                &serde_json::to_vec(row).unwrap(),
            ).unwrap();
        }
        let cache = EnrichCache::open(None);
        assert!(cache.get("movie", "tt-expired").is_none());
        assert!(store.get(plx_nuvio_store::Table::EnrichCache, &cache_key("movie", "tt-expired")).is_none(),
            "an expired enrichment must be deleted, not merely ignored");
        assert!(cache.get("movie", "tt-live").is_some());
        let wrapped = store.get(plx_nuvio_store::Table::EnrichCache, &cache_key("movie", "tt-live")).unwrap();
        let expiry = u64::from_be_bytes(wrapped[..8].try_into().unwrap());
        let now_ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as u64;
        assert!(now_ms < expiry && expiry <= now_ms + ENRICH_TTL.as_millis() as u64 + 60_000,
            "the live enrichment must carry a real TTL envelope");
    }

    #[test]
    fn keys_persist_and_are_stable() {
        let _serial = serial();
        install_test_store();
        plx_nuvio_store::clear_table(plx_nuvio_store::Table::Keys);
        let dir = std::env::temp_dir().join(format!("pmsshim-keys-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let a = Ident::Title { type_: "movie".into(), id: "tt1".into() };
        let b = Ident::Episode { series: "tt2".into(), video: "tt2:1:3".into() };
        let (ka, kb) = {
            let k = Keys::open(Some(&dir));
            (k.key_of(&a), k.key_of(&b))
        };
        assert_eq!(ka, FIRST_KEY);
        let k = Keys::open(Some(&dir));
        assert_eq!(k.key_of(&b), kb);
        assert_eq!(k.ident(ka), Some(a));
        assert_eq!(k.key_of(&Ident::Season { series: "tt2".into(), n: 1 }), FIRST_KEY + 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn progress_past_ninety_percent_marks_watched() {
        let _serial = serial();
        install_test_store();
        plx_nuvio_store::clear_table(plx_nuvio_store::Table::Watch);
        let w = WatchState::open(None);
        w.progress(5, 1000, 10_000, Some(serde_json::json!({"ratingKey": "5"})));
        assert_eq!(w.get(5).offset_ms, 1000);
        assert_eq!(w.in_progress().len(), 1);
        w.progress(5, 9500, 10_000, None);
        assert_eq!(w.get(5).view_count, 1);
        assert!(w.in_progress().is_empty());
    }

    #[test]
    fn last_stream_survives_a_reopen_and_clears_with_the_resume_point() {
        let _serial = serial();
        install_test_store();
        plx_nuvio_store::clear_table(plx_nuvio_store::Table::Watch);
        let dir = std::env::temp_dir().join(format!("pmsshim-watch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let last = LastStream {
            addon: "Torrentio".into(),
            info_hash: Some("0123456789abcdef0123456789abcdef01234567".into()),
            file_idx: Some(0),
            filename: Some("Film.2160p.mkv".into()),
            size_bytes: Some(58_200_000_000),
            height: Some(2160),
            label: "4K DV Torrentio".into(),
        };
        {
            let w = WatchState::open(Some(&dir));
            w.progress(5, 1000, 10_000, None);
            w.set_last_stream(5, last.clone());
        }
        let reopened = WatchState::open(Some(&dir));
        assert_eq!(reopened.last_stream(5), Some(last));
        // Empty identity records nothing; a finished title clears its pick.
        reopened.set_last_stream(6, LastStream::default());
        assert_eq!(reopened.last_stream(6), None);
        reopened.progress(5, 9500, 10_000, None);
        assert_eq!(reopened.last_stream(5), None, "watched clears the source pick");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_profile_switch_does_not_share_one_persons_resume_with_another() {
        let _serial = serial();
        install_test_store();
        plx_nuvio_store::clear_table(plx_nuvio_store::Table::Watch);
        let w = WatchState::open(None);
        w.progress(5, 1000, 10_000, None);
        w.set_profile(2);
        assert_eq!(w.get(5).offset_ms, 0, "profile 2 must not inherit profile 1's position");
        w.progress(6, 2000, 10_000, None);
        w.set_profile(1);
        assert_eq!(w.get(5).offset_ms, 1000, "profile 1's row comes back unchanged");
        assert_eq!(w.get(6).offset_ms, 0);
    }

    #[test]
    fn merge_remote_takes_only_the_newer_side() {
        let _serial = serial();
        install_test_store();
        plx_nuvio_store::clear_table(plx_nuvio_store::Table::Watch);
        let w = WatchState::open(None);
        w.progress(7, 1000, 10_000, None);
        let local_stamp = w.get(7).last_viewed_at;
        // Older than the local report: ignored.
        assert!(!w.merge_remote(7, 4000, 10_000, local_stamp - 60, None));
        assert_eq!(w.get(7).offset_ms, 1000);
        // Newer: lands, and its row snapshot becomes the Continue Watching row.
        assert!(w.merge_remote(7, 4000, 20_000, local_stamp + 60, Some(serde_json::json!({"ratingKey": "7"}))));
        let got = w.get(7);
        assert_eq!((got.offset_ms, got.duration_ms, got.last_viewed_at), (4000, 20_000, local_stamp + 60));
        assert_eq!(w.in_progress().len(), 1);
        // No resume point: nothing to merge.
        assert!(!w.merge_remote(7, 0, 20_000, local_stamp + 120, None));
        // A finished title keeps its view count but accepts a resume point.
        w.scrobble(8, true);
        assert!(w.merge_remote(8, 2000, 10_000, now_secs() + 60, None));
        assert_eq!((w.get(8).view_count, w.get(8).offset_ms), (1, 2000));
    }
}
