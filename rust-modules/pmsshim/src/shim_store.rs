//! What the shim persists: the ratingKey table (so a key the app cached — Continue Watching, the
//! last-opened page, the image cache's keys — means the same title after a restart) and the local
//! watch state (PMS keeps watch state server-side; this server is the only one there is).

// every durable record lives in the one redb file (`plx_nuvio_store`). The old
// fork's keys.tsv / watch.json / meta-cache.jsonl / enrich-cache.jsonl are migrated once on first
// open and never written again.
use crate::rating_key::RatingKey;
use std::collections::{HashMap, HashSet};
use std::path::Path;

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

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

/// Append-only key table: slot N (0-based) is ratingKey `FIRST_KEY + N`.
///
/// Durable layout is one redb row per key in the `Keys` table — row key
/// `k<N>` (zero-padded, so row order is slot order) holding that slot's
/// encoded ident — because rewriting the whole table as one JSON row per new
/// key made every cold Home render pay O(K) serialization plus a whole-table
/// commit, O(K^2) over an install's life, all of it serialized behind this
/// mutex. A new key now persists as a single O(1)-byte row after the mutex
/// is dropped (see `key_of`). Installs written by the older build hold one
/// legacy whole-table row (`ids`, a JSON array of the same encoded idents in
/// slot order); `open` migrates it forward in a single transaction that
/// writes every per-key row and removes the legacy row together, so existing
/// keys cannot change and a death mid-migration leaves either the complete
/// legacy row or the complete per-key table — never a partial one shadowing
/// the rest. The legacy `keys.tsv` file remains a one-time migration source
/// when the redb table holds neither form, exactly as before.
pub struct Keys {
    inner: Mutex<KeysInner>,
    /// The injected store; `None` is the memory-only degradation (no durable rows).
    store: Option<Arc<plx_nuvio_store::Store>>,
}

#[derive(Default)]
struct KeysInner {
    by_key: Vec<Ident>,
    by_ident: HashMap<Ident, RatingKey>,
}

/// The redb row key for slot `index`. Zero-padding keeps lexicographic row
/// order identical to slot order for any plausible table size.
fn key_row(index: usize) -> String {
    format!("k{index:012}")
}

fn parse_key_row(row: &str) -> Option<usize> {
    row.strip_prefix('k')?.parse().ok()
}

/// The slot-keeping stand-in for an undecodable stored line: the slot must
/// survive so every later key keeps its number.
fn placeholder(index: usize) -> Ident {
    Ident::Title { type_: String::new(), id: format!("\u{0}{index}") }
}

impl KeysInner {
    fn push(&mut self, ident: Ident) {
        let key = RatingKey(FIRST_KEY + self.by_key.len() as i64);
        self.by_ident.insert(ident.clone(), key);
        self.by_key.push(ident);
    }

    /// Claim a new slot for `ident`. Returns its index and encoded line, the
    /// pair the caller persists after dropping the lock.
    fn claim(&mut self, ident: &Ident) -> (usize, String) {
        let index = self.by_key.len();
        self.push(ident.clone());
        (index, ident.encode())
    }

    /// Undo a claim whose durable put failed, freeing `ident` to be re-claimed at the tail.
    /// The slot itself stays as a placeholder — later slots already handed out must never
    /// shift — and the ident mapping is dropped only if it still names this slot (a racing
    /// claim for the same ident keeps its own mapping).
    fn rollback_claim(&mut self, index: usize, ident: &Ident) {
        if self.by_key.get(index) == Some(ident) {
            self.by_key[index] = placeholder(index);
        }
        if self.by_ident.get(ident) == Some(&RatingKey(FIRST_KEY + index as i64)) {
            self.by_ident.remove(ident);
        }
    }
}

impl Keys {
    pub fn open_with_store(store: Option<Arc<plx_nuvio_store::Store>>, dir: Option<&Path>) -> Keys {
        let mut inner = KeysInner::default();
        let mut loaded = false;
        if let Some(store) = store.as_deref() {
            // Per-key rows, the current layout. Slots are rebuilt in index
            // order; a missing slot (only reachable through manual row
            // surgery — our writes are contiguous) or an undecodable line
            // keeps its slot as a placeholder so later keys never shift.
            let mut per_key: Vec<(usize, String)> = store
                .list(plx_nuvio_store::Table::Keys)
                .iter()
                .filter_map(|(row, bytes)| {
                    let index = parse_key_row(row)?;
                    let line = std::str::from_utf8(bytes).ok()?;
                    Some((index, line.to_string()))
                })
                .collect();
            if !per_key.is_empty() {
                per_key.sort_by_key(|(index, _)| *index);
                for (index, line) in per_key {
                    while inner.by_key.len() < index {
                        let gap = inner.by_key.len();
                        inner.push(placeholder(gap));
                    }
                    if inner.by_key.len() == index {
                        let ident = Ident::decode(&line).unwrap_or_else(|| placeholder(index));
                        inner.push(ident);
                    }
                }
                loaded = true;
            } else if let Some(bytes) = store.get(plx_nuvio_store::Table::Keys, "ids") {
                // The legacy whole-table row. Migrated forward verbatim (the
                // stored lines become the per-key row values unchanged) in
                // one transaction together with removing the legacy row, so
                // every existing assignment is preserved exactly.
                if let Ok(rows) = serde_json::from_slice::<Vec<String>>(&bytes) {
                    loaded = true;
                    let mut batch: Vec<(String, Vec<u8>)> = Vec::with_capacity(rows.len());
                    for (index, line) in rows.iter().enumerate() {
                        let ident = Ident::decode(line).unwrap_or_else(|| placeholder(index));
                        inner.push(ident);
                        batch.push((key_row(index), line.clone().into_bytes()));
                    }
                    let _ = store.put_many(plx_nuvio_store::Table::Keys, &batch, &["ids"]);
                }
            }
        }
        if !loaded {
            // One-time migration source, as before: the old fork's
            // append-only keys.tsv is read only when the redb table holds
            // neither layout (absent or unreadable), then written forward
            // as per-key rows. (The old code also lost these rows when no
            // store was installed yet; they are kept in memory regardless.)
            if let Some(rows) = crate::legacy::keys_tsv(dir) {
                let mut batch: Vec<(String, Vec<u8>)> = Vec::with_capacity(rows.len());
                for (index, line) in rows.iter().enumerate() {
                    let ident = Ident::decode(line).unwrap_or_else(|| placeholder(index));
                    inner.push(ident);
                    batch.push((key_row(index), line.clone().into_bytes()));
                }
                if let Some(store) = store.as_deref() {
                    let _ = store.put_many(plx_nuvio_store::Table::Keys, &batch, &[]);
                }
            }
        }
        Keys { inner: Mutex::new(inner), store }
    }

    pub fn key_of(&self, ident: &Ident) -> RatingKey {
        // Claim the slot under the lock (a cheap in-memory insert), then
        // persist only this key's row AFTER dropping it: the lock must never
        // be held across serialization or a redb commit, which would
        // serialize every hub/photo thread behind each new title's commit.
        // The row is written before the key is returned (no store installed
        // at all keeps the in-memory-only behaviour the host tests rely on).
        // If the process dies between the claim and the commit landing, that
        // one new row is absent on the next boot and its ident is simply
        // re-claimed at the then-tail slot; all previously persisted slots,
        // and so every key a restart can observe, are untouched either way.
        //
        // A put that ERRORS rolls the claim back (see
        // `KeysInner::rollback_claim`) and the ident is re-claimed at the
        // tail and retried, so the claiming caller is not handed a key whose
        // row never landed while later slots shift around it. The retries are
        // bounded: after three failed puts the claim is kept in memory only
        // (the absent-store degradation) and logged, rather than spinning on
        // a persistently failing store inside a hub/photo request.
        let mut attempts = 0u32;
        loop {
            let (index, encoded) = {
                let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(existing) = g.by_ident.get(ident) {
                    return *existing;
                }
                g.claim(ident)
            };
            let Some(store) = self.store.as_deref() else {
                return RatingKey(FIRST_KEY + index as i64);
            };
            match store.put(plx_nuvio_store::Table::Keys, &key_row(index), encoded.as_bytes()) {
                Ok(()) => return RatingKey(FIRST_KEY + index as i64),
                Err(e) => {
                    attempts += 1;
                    {
                        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                        g.rollback_claim(index, ident);
                    }
                    if attempts >= 3 {
                        plx_base::eventlog::log(&format!(
                            "pmsshim keys: durable put failed {attempts} time(s) for a new key — keeping the key in memory only: {e}"
                        ));
                        let (index, _) = {
                            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                            if let Some(existing) = g.by_ident.get(ident) {
                                return *existing;
                            }
                            g.claim(ident)
                        };
                        return RatingKey(FIRST_KEY + index as i64);
                    }
                }
            }
        }
    }

    pub fn ident(&self, key: RatingKey) -> Option<Ident> {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let i = usize::try_from(key.0 - FIRST_KEY).ok()?;
        g.by_key.get(i).cloned()
    }

    /// The key already interned for `ident`, without claiming a new slot. The
    /// account pull uses this (plus the snapshot below) to reuse the local key
    /// a title was first interned under instead of interning a second key for
    /// the same title in its other id form (`tmdb:…` vs `tt…`).
    pub fn existing_key_of(&self, ident: &Ident) -> Option<RatingKey> {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.by_ident.get(ident).copied()
    }

    /// A snapshot of every interned `(key, ident)` pair, in slot order. Only
    /// the account pull's canonical-equivalence scan reads this, off the
    /// request path; the snapshot is cloned so no lock is held while the
    /// caller canonicalises idents (which can resolve through TMDB).
    pub fn existing_idents(&self) -> Vec<(RatingKey, Ident)> {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.by_key
            .iter()
            .enumerate()
            .map(|(i, ident)| (RatingKey(FIRST_KEY + i as i64), ident.clone()))
            .collect()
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

#[derive(Clone, Default, serde::Serialize, serde::Deserialize)]
#[serde(default)]
struct WatchFile {
    /// ratingKey (as a string: JSON keys) → state.
    items: HashMap<String, Watch>,
    /// The row snapshot of every item with progress, so Continue Watching draws without a fetch.
    rows: HashMap<String, serde_json::Value>,
    /// `content_id|video_id` → the ratingKey this device pushed it under, so a resume point pulled
    /// back from the account lands on the same item instead of a duplicate keyed by its TMDB id.
    account_keys: HashMap<String, i64>,
    /// ratingKey (as a string) → the highest account stamp (unix seconds) a pull has ever
    /// presented for that key, landed or rejected. Account stamps are minted by other clocks
    /// (the viewer's phone/web client, or the backend), so a local tombstone computed from
    /// this TV's clock alone — `max(now, prev + 1)` — can lose to a pre-mark account row
    /// whose stamp merely came from a clock ahead of this TV's, resurrecting the card or
    /// the watched flag on the next pull (seen on device). Flooring every resume-ending
    /// transition above the highest stamp actually seen makes the pre-mark row lose by
    /// construction, whatever clock minted it. A genuinely newer account row (stamp above
    /// the floor) still lands, exactly as before.
    remote_stamps: HashMap<String, i64>,
}

/// Watch state is a person's viewing record, so each Nuvio profile slot gets its own row in the
/// one redb file. The legacy single `state` row is migrated as profile 1; content caches stay
/// shared because they hold no viewer identity.
/// How long a debounced (position-only) watch write may wait for more reports
/// before the single background saver commits it. Timeline reports arrive every
/// few seconds during playback and the account push is throttled to 60 s, so a
/// five-second fixed window coalesces a burst of reports into at most one
/// whole-file write per window while bounding crash loss to those few seconds
/// of playback position. Watched flags, scrobbles, removals and account-key
/// binds never take this path — they flush synchronously (off-lock).
const WATCH_SAVE_DEBOUNCE: Duration = Duration::from_secs(5);

/// One pulled account resume point plus the identity it binds to, applied by
/// `merge_remotes_and_bind` in one locked batch and one durable write.
pub struct RemoteWatchMerge {
    pub key: RatingKey,
    pub offset_ms: i64,
    pub duration_ms: i64,
    pub last_viewed_at: i64,
    pub row: Option<serde_json::Value>,
    pub content_id: String,
    pub video_id: String,
}

/// One pulled account watched-history row, applied by `merge_watched_remotes`
/// in one locked batch and one durable write. A watched row carries no
/// position: landing it ends any local resume point for the key.
pub struct RemoteWatchedMerge {
    pub key: RatingKey,
    /// The account's `watched_at` in unix seconds.
    pub last_viewed_at: i64,
    pub content_id: String,
    pub video_id: String,
}

struct WatchInner {
    /// Shared so a save snapshot is an `Arc` clone, not a serialize-under-lock:
    /// mutation goes through `Arc::make_mut`, which copies the file only when
    /// a snapshot is actually outstanding, then mutates that copy in place.
    file: Arc<WatchFile>,
}

struct SaverState {
    /// The exact snapshot last committed (kept alive so its allocation cannot
    /// be recycled into a false "clean" pointer match).
    saved: Option<Arc<WatchFile>>,
    pending: bool,
    /// A durable-write failure has been logged for the current failure run; reset by the next
    /// successful commit so a later, separate failure logs again (once per run, not per retry).
    write_error_logged: bool,
    dirty_since: Option<Instant>,
    shutdown: bool,
    /// A profile switch holds `save_mutex` and swaps the file/profile under
    /// the inner lock; mutators that see this wait and retry on the new file
    /// instead of landing in the outgoing profile's snapshot.
    switching: bool,
}

struct WatchShared {
    /// The injected store the saver writes to; `None` keeps snapshots pending (the old
    /// no-store-installed degradation) instead of ever consulting a process global.
    store: Option<Arc<plx_nuvio_store::Store>>,
    inner: Mutex<WatchInner>,
    profile: AtomicU32,
    saver_state: Mutex<SaverState>,
    saver_cond: Condvar,
    /// Serializes snapshot capture + serialize + redb put. Never held together
    /// with the inner lock across IO: capture clones the `Arc` and drops the
    /// inner guard before serializing (see `write_snapshot`).
    save_mutex: Mutex<()>,
    /// Durable whole-file writes attempted. Read by tests to pin coalescing;
    /// the increment itself is the instrumentation.
    #[allow(dead_code)]
    writes: AtomicU64,
    saver_failed: AtomicBool,
    debounce: Duration,
    /// Bumped by every transition that ends a resume point (scrobble either
    /// way, Continue Watching removal, a landed remote watched row). A
    /// timeline report queued before the bump but processed after it must not
    /// re-apply its now-stale position; the timeline worker compares the
    /// generation it captured at submit time against this counter.
    scrobble_gen: AtomicU64,
}

impl WatchShared {
    fn lock_inner(&self) -> std::sync::MutexGuard<'_, WatchInner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn lock_saver(&self) -> std::sync::MutexGuard<'_, SaverState> {
        self.saver_state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Inner lock for a mutator: waits out a profile switch so the mutation
    /// cannot land in the outgoing snapshot or cross into the wrong profile.
    /// Lock order is always inner -> saver_state -> (condvar wait drops both).
    fn lock_inner_mutation(&self) -> std::sync::MutexGuard<'_, WatchInner> {
        loop {
            let g = self.lock_inner();
            if !self.lock_saver().switching {
                return g;
            }
            drop(g);
            let mut st = self.lock_saver();
            while st.switching {
                st = match self.saver_cond.wait(st) {
                    Ok(g) => g,
                    Err(e) => e.into_inner(),
                };
            }
        }
    }

    fn mark_dirty(&self) {
        {
            let mut st = self.lock_saver();
            if !st.pending {
                st.pending = true;
                st.dirty_since = Some(Instant::now());
            }
        }
        self.saver_cond.notify_all();
    }

    /// `(file, generation-profile)` capture: the profile is read under the
    /// inner lock, and the profile swap also happens under that lock, so the
    /// pair always names the slot this snapshot belongs to.
    fn snapshot(&self) -> (Arc<WatchFile>, u32) {
        let g = self.lock_inner();
        (Arc::clone(&g.file), self.profile.load(Ordering::SeqCst))
    }

    /// Record one durable-write failure: keep the snapshot pending for the saver's retry
    /// (the dirty window restarts now, so a persistently failing store is retried once per
    /// debounce window, never in a spin), and log once per failure run.
    fn note_write_error(&self, what: &str) {
        let should_log = {
            let mut st = self.lock_saver();
            // Pending even on the synchronous-flush paths (which never mark dirty): without
            // it the saver would park on `!pending` and never retry this snapshot.
            st.pending = true;
            st.dirty_since = Some(Instant::now());
            if st.write_error_logged {
                false
            } else {
                st.write_error_logged = true;
                true
            }
        };
        if should_log {
            plx_base::eventlog::log(&format!(
                "pmsshim watch: durable write failed — snapshot stays pending for retry: {what}"
            ));
        }
        self.saver_cond.notify_all();
    }

    /// Serialize + commit one snapshot. Caller must hold `save_mutex`, which
    /// orders captures: a later capture is never older than an earlier one,
    /// so an in-flight write can never be overwritten by a staler snapshot.
    /// The inner lock is NOT held here — hub/detail readers keep moving while
    /// the flash commit runs. Returns false when the snapshot is already the
    /// committed one (nothing changed) or when the commit failed (the snapshot
    /// stays pending for the saver's retry; see `note_write_error`).
    fn write_snapshot(&self, file: Arc<WatchFile>, profile: u32) -> bool {
        {
            let st = self.lock_saver();
            if st.saved.as_ref().is_some_and(|s| Arc::ptr_eq(s, &file)) {
                return false;
            }
        }
        let bytes = match serde_json::to_vec(&*file) {
            Ok(bytes) => bytes,
            Err(e) => {
                self.note_write_error(&format!("serialize watch state: {e}"));
                return false;
            }
        };
        // Only a committed put may stamp the snapshot saved (and clear its pending flag):
        // stamping first meant a failed or absent-store write was remembered as durable, so
        // the saver never retried it and the next flush short-circuited on the pointer match.
        let result = match self.store.as_deref() {
            Some(store) => {
                let result = store.put(plx_nuvio_store::Table::Watch, &watch_key(profile), &bytes);
                self.writes.fetch_add(1, Ordering::SeqCst);
                result
            }
            None => Err("the single redb store is not open".to_string()),
        };
        if let Err(e) = result {
            self.note_write_error(&e);
            return false;
        }
        let current = Arc::clone(&self.lock_inner().file);
        let mut st = self.lock_saver();
        st.saved = Some(file.clone());
        st.write_error_logged = false;
        if Arc::ptr_eq(&current, &file) {
            st.pending = false;
            st.dirty_since = None;
        } else if st.pending {
            // Mutations landed during the write; they are a new dirty window.
            st.dirty_since = Some(Instant::now());
        }
        true
    }

    fn flush(&self) -> bool {
        let _g = self.save_mutex.lock().unwrap_or_else(|e| e.into_inner());
        let (file, profile) = self.snapshot();
        self.write_snapshot(file, profile)
    }
}

/// The single background saver for debounced position writes. Exits after a
/// final flush when `WatchState` is dropped (its `Drop` sets `shutdown` and
/// joins this thread), which is the graceful-shutdown flush for this store;
/// a process kill inside the debounce window loses positions only (see
/// `WATCH_SAVE_DEBOUNCE`).
fn watch_saver_loop(shared: Arc<WatchShared>) {
    loop {
        {
            let mut st = shared.lock_saver();
            loop {
                if st.shutdown && !st.pending {
                    return;
                }
                if st.shutdown {
                    break;
                }
                if !st.pending {
                    st = match shared.saver_cond.wait(st) {
                        Ok(g) => g,
                        Err(e) => e.into_inner(),
                    };
                    continue;
                }
                let deadline = st
                    .dirty_since
                    .map(|t| t + shared.debounce)
                    .unwrap_or_else(Instant::now);
                let now = Instant::now();
                if now >= deadline {
                    break;
                }
                st = match shared.saver_cond.wait_timeout(st, deadline - now) {
                    Ok((g, _)) => g,
                    Err(e) => e.into_inner().0,
                };
            }
        }
        shared.flush();
        // A failed final flush leaves the snapshot pending by design (see `write_snapshot`);
        // on shutdown that pending state must not spin this loop (and hang `Drop`'s join)
        // retrying a store that has just refused the write. One final attempt is the bound.
        if shared.lock_saver().shutdown {
            return;
        }
    }
}

pub struct WatchState {
    shared: Arc<WatchShared>,
    saver_handle: Option<std::thread::JoinHandle<()>>,
}

impl Drop for WatchState {
    fn drop(&mut self) {
        let failed = self.shared.saver_failed.load(Ordering::SeqCst);
        {
            let mut st = self.shared.lock_saver();
            st.shutdown = true;
        }
        self.shared.saver_cond.notify_all();
        if let Some(h) = self.saver_handle.take() {
            let _ = h.join();
        } else if failed {
            // No saver thread ever started: flush synchronously on the way out.
            self.flush();
        }
    }
}

fn watch_key(index: u32) -> String {
    format!("state:{index}")
}

fn stored_profile(store: Option<&plx_nuvio_store::Store>) -> u32 {
    store
        .and_then(|s| s.get(plx_nuvio_store::Table::AccountSession, "session"))
        .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
        .and_then(|v| v["profile_id"].as_str().and_then(|s| s.parse::<u32>().ok()).filter(|n| (1..=6).contains(n)))
        .unwrap_or(1)
}

pub fn now_secs() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

/// Counts live detached worker threads so shutdown can drain them instead of
/// abandoning them holding `Arc<Shim>`/`Arc<Account>` clones (the HTTP server's
/// `LiveGuard` shape): `WorkerGuard` increments at spawn and decrements +
/// notifies on Drop, unwind included. `wait_drained` is bounded by the caller.
pub(crate) struct WorkerCount {
    live: AtomicUsize,
    lock: Mutex<()>,
    drained: Condvar,
}

impl WorkerCount {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(WorkerCount {
            live: AtomicUsize::new(0),
            lock: Mutex::new(()),
            drained: Condvar::new(),
        })
    }

    /// Wait until no guarded worker is live or `deadline` passes. Returns
    /// whether the count reached zero.
    pub(crate) fn wait_drained(&self, deadline: Instant) -> bool {
        let mut guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        while self.live.load(Ordering::SeqCst) > 0 {
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            guard = self
                .drained
                .wait_timeout(guard, deadline - now)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
        true
    }
}

/// One guarded worker's hold on a [`WorkerCount`]. Created before the thread
/// spawns and moved into its closure, so a refused spawn drops it with the
/// closure and the count never leaks.
pub(crate) struct WorkerGuard(Arc<WorkerCount>);

impl WorkerGuard {
    pub(crate) fn new(count: &Arc<WorkerCount>) -> Self {
        count.live.fetch_add(1, Ordering::SeqCst);
        WorkerGuard(Arc::clone(count))
    }
}

impl Drop for WorkerGuard {
    fn drop(&mut self) {
        self.0.live.fetch_sub(1, Ordering::SeqCst);
        let _guard = self.0.lock.lock().unwrap_or_else(|e| e.into_inner());
        self.0.drained.notify_all();
    }
}

impl WatchState {
    pub fn open_with_store(store: Option<Arc<plx_nuvio_store::Store>>, dir: Option<&Path>) -> WatchState {
        // watch state moved from watch.json to the one redb file. The JSON document is unchanged;
        // the old single row is profile 1's state, and the old file is a one-time migration source.
        let index = stored_profile(store.as_deref());
        let loaded = store.as_deref()
            .and_then(|s| s.get(plx_nuvio_store::Table::Watch, &watch_key(index))
                .or_else(|| (index == 1).then(|| s.get(plx_nuvio_store::Table::Watch, "state")).flatten()))
            .and_then(|b| serde_json::from_slice::<WatchFile>(&b).ok())
            .or_else(|| {
                let bytes = crate::legacy::watch_json_bytes(dir)?;
                let parsed = serde_json::from_slice::<WatchFile>(&bytes).ok()?;
                if let Ok(encoded) = serde_json::to_vec(&parsed) {
                    let _ = store.as_deref()?.put(plx_nuvio_store::Table::Watch, &watch_key(1), &encoded);
                }
                Some(parsed)
            });
        let file = Arc::new(loaded.unwrap_or_default());
        let shared = Arc::new(WatchShared {
            store,
            inner: Mutex::new(WatchInner { file: file.clone() }),
            profile: AtomicU32::new(index),
            saver_state: Mutex::new(SaverState {
                saved: Some(file),
                pending: false,
                write_error_logged: false,
                dirty_since: None,
                shutdown: false,
                switching: false,
            }),
            saver_cond: Condvar::new(),
            save_mutex: Mutex::new(()),
            writes: AtomicU64::new(0),
            saver_failed: AtomicBool::new(false),
            debounce: WATCH_SAVE_DEBOUNCE,
            scrobble_gen: AtomicU64::new(0),
        });
        let saver_handle = {
            let saver_shared = Arc::clone(&shared);
            match std::thread::Builder::new().name("pmsshim-watch-save".into()).spawn(move || {
                watch_saver_loop(saver_shared)
            }) {
                Ok(h) => Some(h),
                Err(_) => {
                    shared.saver_failed.store(true, Ordering::SeqCst);
                    None
                }
            }
        };
        WatchState { shared, saver_handle }
    }

    /// Commit any pending snapshot now, off the inner lock. Returns whether a
    /// durable write happened. Synchronous paths (scrobble, watched, removal,
    /// binds, profile switch) call this before returning so their state is
    /// never in the debounced loss class.
    pub(crate) fn flush(&self) -> bool {
        self.shared.flush()
    }

    #[cfg(test)]
    pub(crate) fn durable_writes(&self) -> u64 {
        self.shared.writes.load(Ordering::SeqCst)
    }

    fn dirty_or_flush(&self) {
        if self.shared.saver_failed.load(Ordering::SeqCst) {
            self.shared.flush();
        } else {
            self.shared.mark_dirty();
        }
    }

    /// Swap the active profile's local watch state. Called on the profile worker BEFORE the
    /// account's resume points are pulled, so a switch never merges one person's progress into
    /// another's. The outgoing state is persisted under its own slot first.
    pub fn set_profile(&self, index: u32) {
        let old = self.shared.profile.load(Ordering::SeqCst);
        if old == index {
            return;
        }
        // A fresh slot, or a legacy single row on profile 1, is the only starting state. The
        // watch.json migration is deliberately NOT repeated here — it belongs to first boot.
        // Loaded before any lock: a store read for the incoming slot cannot be
        // affected by the outgoing flush below.
        let loaded = self.shared.store.as_deref()
            .and_then(|s| s.get(plx_nuvio_store::Table::Watch, &watch_key(index))
                .or_else(|| (index == 1).then(|| s.get(plx_nuvio_store::Table::Watch, "state")).flatten()))
            .and_then(|b| serde_json::from_slice::<WatchFile>(&b).ok())
            .unwrap_or_default();
        let loaded = Arc::new(loaded);
        // Hold save_mutex across the swap so the saver cannot capture the old
        // file under the new profile (or vice versa). Mutators park on
        // `switching` and retry on the incoming file.
        let _save = self.shared.save_mutex.lock().unwrap_or_else(|e| e.into_inner());
        {
            let mut st = self.shared.lock_saver();
            st.switching = true;
        }
        let prev = {
            let mut inner = self.shared.lock_inner();
            // Re-check under the locks: another switch may have won the race
            // while this one waited for save_mutex.
            let current = self.shared.profile.swap(index, Ordering::SeqCst);
            if current == index {
                let mut st = self.shared.lock_saver();
                st.switching = false;
                self.shared.saver_cond.notify_all();
                return;
            }
            std::mem::replace(&mut inner.file, Arc::clone(&loaded))
        };
        // Serialize + commit the outgoing snapshot off the inner lock.
        self.shared.write_snapshot(prev, old);
        {
            let mut st = self.shared.lock_saver();
            st.saved = Some(loaded);
            st.pending = false;
            st.dirty_since = None;
            st.switching = false;
        }
        self.shared.saver_cond.notify_all();
    }

    /// The slot whose watch file is seated in memory right now.
    pub fn profile_index(&self) -> u32 {
        self.shared.profile.load(Ordering::SeqCst)
    }

    /// Forget one slot's local watch rows for good. The rows are keyed by slot, not by person,
    /// so a deleted profile's progress would otherwise be inherited by whoever next occupies
    /// the slot. The profile-deletion route refuses the seated slot, so the in-memory file is
    /// normally another slot's; if it somehow IS this slot's, it is emptied under the same
    /// save-mutex discipline `set_profile` uses, and the durable row is removed either way —
    /// a later saver write recreates only an empty row if the slot is ever seated again.
    pub fn purge_slot(&self, index: u32) {
        if let Some(store) = self.shared.store.as_deref() {
            let _ = store.remove(plx_nuvio_store::Table::Watch, &watch_key(index));
            if index == 1 {
                let _ = store.remove(plx_nuvio_store::Table::Watch, "state");
            }
        }
        if self.shared.profile.load(Ordering::SeqCst) != index {
            return;
        }
        let _save = self.shared.save_mutex.lock().unwrap_or_else(|e| e.into_inner());
        {
            let mut st = self.shared.lock_saver();
            st.switching = true;
        }
        let empty = Arc::new(WatchFile::default());
        {
            let mut inner = self.shared.lock_inner();
            inner.file = Arc::clone(&empty);
        }
        {
            let mut st = self.shared.lock_saver();
            st.saved = Some(empty);
            st.pending = false;
            st.dirty_since = None;
            st.switching = false;
        }
        self.shared.saver_cond.notify_all();
    }

    pub fn get(&self, key: RatingKey) -> Watch {
        let g = self.shared.lock_inner();
        g.file.items.get(&key.to_string()).cloned().unwrap_or_default()
    }

    /// One-lock batch form of [`get`](Self::get) for a loop that already knows its keys:
    /// episodes of a show, on-deck candidates. Only keys with a stored item appear in the
    /// map (a missing key reads as `Watch::default()`, exactly what `get` returns).
    pub fn get_many(&self, keys: &[RatingKey]) -> std::collections::HashMap<RatingKey, Watch> {
        let g = self.shared.lock_inner();
        let mut out = std::collections::HashMap::with_capacity(keys.len());
        for key in keys {
            if let Some(w) = g.file.items.get(&key.to_string()) {
                out.insert(*key, w.clone());
            }
        }
        out
    }

    /// In-progress rows restricted to `keys`, newest first — [`in_progress`](Self::in_progress)
    /// without cloning every watch row and row snapshot in the table. Only a matching item's
    /// `Watch` is cloned (its row `Value` is never touched beyond the existence check
    /// `in_progress` also makes), and the sort sees candidates only.
    pub fn in_progress_matching(&self, keys: &std::collections::HashSet<RatingKey>) -> Vec<(RatingKey, Watch)> {
        let g = self.shared.lock_inner();
        let mut v: Vec<(RatingKey, Watch)> = g
            .file
            .items
            .iter()
            .filter(|(_, w)| w.offset_ms > 0)
            .filter_map(|(k, w)| {
                let key: RatingKey = k.parse().ok()?;
                if !keys.contains(&key) || !g.file.rows.contains_key(k) {
                    return None;
                }
                Some((key, w.clone()))
            })
            .collect();
        v.sort_by_key(|(_, w)| -w.last_viewed_at);
        v
    }

    /// A playback position report. Past 90% counts as watched, as PMS does.
    ///
    /// A plain position is the debounced class: it only marks the snapshot
    /// dirty for the single background saver, so a burst of reports costs at
    /// most one whole-file write per debounce window and never holds the
    /// inner lock across serialize/commit (the lock is dropped before either
    /// the dirty mark or — for a watched transition — the synchronous flush).
    /// Crossing 90% IS a watched transition, so it flushes synchronously:
    /// a crash must never resurrect a finished title's resume point.
    pub fn progress(&self, key: RatingKey, offset_ms: i64, duration_ms: i64, row: Option<serde_json::Value>) {
        let ks = key.to_string();
        let stamp = now_secs();
        let outcome = {
            let mut inner = self.shared.lock_inner_mutation();
            let cur = inner.file.items.get(&ks).cloned();
            let new_duration = match &cur {
                Some(w) if duration_ms <= 0 => w.duration_ms,
                _ => duration_ms.max(0),
            };
            let watched = new_duration > 0 && offset_ms * 10 >= new_duration * 9;
            let target_offset = if watched { 0 } else { offset_ms.max(0) };
            let target_view = match &cur {
                Some(w) if watched => w.view_count + 1,
                Some(w) => w.view_count,
                None if watched => 1,
                None => 0,
            };
            let row_changed = match (&row, inner.file.rows.get(&ks)) {
                (Some(r), Some(old)) => r != old,
                (Some(_), None) => true,
                (None, _) => false,
            };
            let changed = match &cur {
                None => true,
                Some(w) => {
                    w.offset_ms != target_offset
                        || w.duration_ms != new_duration
                        || w.view_count != target_view
                        || w.last_viewed_at != stamp
                        || (watched && w.last_stream.is_some())
                        || row_changed
                }
            };
            if !changed {
                return;
            }
            let file = Arc::make_mut(&mut inner.file);
            // A watched crossing ends the resume point, so it takes the same tombstone
            // floor as a manual scrobble: strictly above the previous local stamp and
            // above every account stamp this device has pulled for the key. `now` alone
            // ties the echo of the ≥90% report's own account push (merge ties go to the
            // remote side), which would put the finished title back in Continue Watching
            // on the next pull.
            let seen_stamp = file.remote_stamps.get(&ks).copied().unwrap_or(0);
            let prev_stamp = cur.as_ref().map(|c| c.last_viewed_at).unwrap_or(0);
            let w = file.items.entry(ks.clone()).or_default();
            w.last_viewed_at = if watched {
                stamp
                    .max(prev_stamp.saturating_add(1))
                    .max(seen_stamp.saturating_add(1))
            } else {
                stamp
            };
            w.duration_ms = new_duration;
            if watched {
                w.view_count = target_view;
                w.offset_ms = 0;
                w.last_stream = None;
            } else {
                w.offset_ms = target_offset;
            }
            if let Some(r) = row {
                file.rows.insert(ks, r);
            }
            watched
        };
        if outcome {
            self.shared.flush();
        } else {
            self.dirty_or_flush();
        }
    }

    /// Remember the source just played for this item, so the next resume
    /// re-selects it while it is still offered. Storage only: a viewer picker
    /// choice updates the fingerprint via the same path the player uses.
    /// This is a local preference (losing it only re-ranks the next resume),
    /// so it takes the debounced path like a position.
    pub fn set_last_stream(&self, key: RatingKey, last: LastStream) {
        if last.addon.is_empty() && last.info_hash.is_none() && last.filename.is_none() {
            return;
        }
        let ks = key.to_string();
        let changed = {
            let mut inner = self.shared.lock_inner_mutation();
            if inner.file.items.get(&ks).and_then(|w| w.last_stream.as_ref()) == Some(&last) {
                return;
            }
            let file = Arc::make_mut(&mut inner.file);
            file.items.entry(ks).or_default().last_stream = Some(last);
            true
        };
        if changed {
            self.dirty_or_flush();
        }
    }

    /// The source remembered for this item, if one was played and not cleared.
    pub fn last_stream(&self, key: RatingKey) -> Option<LastStream> {
        self.get(key).last_stream
    }

    /// Forget the remembered source (a finished or removed resume point must
    /// not promote a stale file the viewer no longer wants).
    pub fn clear_last_stream(&self, key: RatingKey) {
        let ks = key.to_string();
        let changed = {
            let mut inner = self.shared.lock_inner_mutation();
            let changed = inner
                .file
                .items
                .get(&ks)
                .is_some_and(|w| w.last_stream.is_some());
            if changed {
                let file = Arc::make_mut(&mut inner.file);
                if let Some(w) = file.items.get_mut(&ks) {
                    w.last_stream = None;
                }
            }
            changed
        };
        if changed {
            self.shared.flush();
        }
    }

    /// Apply a resume point pulled from the account. The newer side wins: a local report made after
    /// the remote one is the truth, so the merge only lands when `last_viewed_at` is at least the
    /// local stamp. Returns whether anything changed (so a caller can log/report a real merge).
    /// A landed merge flushes synchronously (off-lock): the pull stamps its
    /// 15-minute window only after the merge lands, so a merely-dirty merge
    /// could otherwise be lost until the next pull while the stamp already
    /// claims it landed.
    #[cfg(test)]
    pub fn merge_remote(
        &self,
        key: RatingKey,
        offset_ms: i64,
        duration_ms: i64,
        last_viewed_at: i64,
        row: Option<serde_json::Value>,
    ) -> bool {
        if offset_ms <= 0 {
            return false;
        }
        let ks = key.to_string();
        let changed = {
            let mut inner = self.shared.lock_inner_mutation();
            // Record the stamp as seen before any reject below: a later local tombstone
            // floors itself above it (see `remote_stamps`). The reject path flushes it
            // synchronously before returning, so the record survives the relaunch whose
            // pull must lose to that tombstone.
            let seen_new = last_viewed_at > inner.file.remote_stamps.get(&ks).copied().unwrap_or(0);
            if seen_new {
                Arc::make_mut(&mut inner.file)
                    .remote_stamps
                    .insert(ks.clone(), last_viewed_at);
            }
            let cur_stamp = inner.file.items.get(&ks).map(|w| w.last_viewed_at).unwrap_or(0);
            if last_viewed_at < cur_stamp {
                if seen_new {
                    drop(inner);
                    self.shared.flush();
                }
                return false;
            }
            let row_changed = match (&row, inner.file.rows.get(&ks)) {
                (Some(r), Some(old)) => r != old,
                (Some(_), None) => true,
                (None, _) => false,
            };
            let item_changed = match inner.file.items.get(&ks) {
                None => true,
                Some(w) => {
                    w.offset_ms != offset_ms
                        || (duration_ms > 0 && w.duration_ms != duration_ms)
                        || w.last_viewed_at != last_viewed_at
                }
            };
            if !item_changed && !row_changed {
                return true;
            }
            let file = Arc::make_mut(&mut inner.file);
            let w = file.items.entry(ks.clone()).or_default();
            w.offset_ms = offset_ms;
            if duration_ms > 0 {
                w.duration_ms = duration_ms;
            }
            w.last_viewed_at = last_viewed_at;
            if let Some(r) = row {
                file.rows.insert(ks, r);
            }
            true
        };
        if changed {
            self.shared.flush();
        }
        true
    }

    /// Batch form of `merge_remote` + `bind_account_key` for a whole account
    /// pull: one locked pass, one synchronous off-lock flush, instead of two
    /// whole-file writes per merged row. The stamp comparison is re-checked
    /// here under the lock, so only rows that actually land bind their key.
    /// Returns how many rows landed.
    pub fn merge_remotes_and_bind(&self, merges: &[RemoteWatchMerge]) -> usize {
        self.merge_remotes_and_bind_for(self.profile_index(), merges)
    }

    /// [`merge_remotes_and_bind`] for one named profile slot: the batch lands only if that
    /// slot is STILL the seated watch profile when the mutation lock is taken (checked under
    /// the lock, after parking out any switch, so a switch cannot interleave between the
    /// check and the merge). A pull that fetched one viewer's resume points and lands after
    /// the viewer switched must drop them — merging them into the incoming viewer's file is
    /// how the primary's progress appeared under a child profile. Returns 0 on a mismatch.
    pub fn merge_remotes_and_bind_for(&self, profile: u32, merges: &[RemoteWatchMerge]) -> usize {
        let mut applied = 0usize;
        let mut changed_any = false;
        {
            let mut inner = self.shared.lock_inner_mutation();
            if self.shared.profile.load(Ordering::SeqCst) != profile {
                return 0;
            }
            for m in merges {
                if m.offset_ms <= 0 {
                    continue;
                }
                let ks = m.key.to_string();
                // Seen-stamp record before the reject below (see `remote_stamps`): a
                // rejected row's stamp still floors a later local tombstone. Recording
                // marks the batch changed so the record flushes with it, synchronously.
                if m.last_viewed_at > inner.file.remote_stamps.get(&ks).copied().unwrap_or(0) {
                    changed_any = true;
                    Arc::make_mut(&mut inner.file)
                        .remote_stamps
                        .insert(ks.clone(), m.last_viewed_at);
                }
                let cur_stamp = inner.file.items.get(&ks).map(|w| w.last_viewed_at).unwrap_or(0);
                if m.last_viewed_at < cur_stamp {
                    continue;
                }
                applied += 1;
                let bind_key = format!("{}|{}", m.content_id, m.video_id);
                let bind_changed = inner.file.account_keys.get(&bind_key) != Some(&m.key.0);
                let row_changed = match (&m.row, inner.file.rows.get(&ks)) {
                    (Some(r), Some(old)) => r != old,
                    (Some(_), None) => true,
                    (None, _) => false,
                };
                let item_changed = match inner.file.items.get(&ks) {
                    None => true,
                    Some(w) => {
                        w.offset_ms != m.offset_ms
                            || (m.duration_ms > 0 && w.duration_ms != m.duration_ms)
                            || w.last_viewed_at != m.last_viewed_at
                    }
                };
                if item_changed || row_changed || bind_changed {
                    changed_any = true;
                    let file = Arc::make_mut(&mut inner.file);
                    let w = file.items.entry(ks.clone()).or_default();
                    w.offset_ms = m.offset_ms;
                    if m.duration_ms > 0 {
                        w.duration_ms = m.duration_ms;
                    }
                    w.last_viewed_at = m.last_viewed_at;
                    if let Some(r) = &m.row {
                        file.rows.insert(ks, r.clone());
                    }
                    file.account_keys.insert(bind_key, m.key.0);
                }
            }
        }
        if changed_any {
            self.shared.flush();
        }
        applied
    }

    /// Batch-apply pulled watched-history rows: one locked pass, one
    /// synchronous off-lock flush, mirroring `merge_remotes_and_bind`. The
    /// guard is stricter than the resume-point merge — a remote watched row
    /// lands only when its stamp is STRICTLY newer than the local stamp, so a
    /// local mark-unwatched/removal tombstone (stamped when the viewer acted)
    /// always beats an older account watched row, and a landed row mirrors
    /// the local >=90% rule: `view_count` at least 1, no resume point left.
    /// Only rows that land bind their account key. Returns how many landed.
    pub fn merge_watched_remotes(&self, merges: &[RemoteWatchedMerge]) -> usize {
        self.merge_watched_remotes_for(self.profile_index(), merges)
    }

    /// [`merge_watched_remotes`] for one named profile slot — the same seated-profile guard
    /// as [`merge_remotes_and_bind_for`], for the same reason.
    pub fn merge_watched_remotes_for(&self, profile: u32, merges: &[RemoteWatchedMerge]) -> usize {
        let mut applied = 0usize;
        let mut changed_any = false;
        {
            let mut inner = self.shared.lock_inner_mutation();
            if self.shared.profile.load(Ordering::SeqCst) != profile {
                return 0;
            }
            for m in merges {
                let ks = m.key.to_string();
                // Seen-stamp record before the reject below — the same floor source as
                // the resume merge (see `remote_stamps`).
                if m.last_viewed_at > inner.file.remote_stamps.get(&ks).copied().unwrap_or(0) {
                    changed_any = true;
                    Arc::make_mut(&mut inner.file)
                        .remote_stamps
                        .insert(ks.clone(), m.last_viewed_at);
                }
                let cur_stamp = inner.file.items.get(&ks).map(|w| w.last_viewed_at).unwrap_or(0);
                if m.last_viewed_at <= cur_stamp {
                    continue;
                }
                applied += 1;
                let bind_key = format!("{}|{}", m.content_id, m.video_id);
                let bind_changed = inner.file.account_keys.get(&bind_key) != Some(&m.key.0);
                let item_changed = match inner.file.items.get(&ks) {
                    None => true,
                    Some(w) => {
                        w.offset_ms != 0
                            || w.view_count < 1
                            || w.last_viewed_at != m.last_viewed_at
                            || w.last_stream.is_some()
                    }
                };
                if item_changed || bind_changed {
                    changed_any = true;
                    let file = Arc::make_mut(&mut inner.file);
                    let w = file.items.entry(ks).or_default();
                    w.offset_ms = 0;
                    if w.view_count < 1 {
                        w.view_count = 1;
                    }
                    w.last_viewed_at = m.last_viewed_at;
                    w.last_stream = None;
                    file.account_keys.insert(bind_key, m.key.0);
                }
            }
        }
        if changed_any {
            self.bump_scrobble_generation();
            self.shared.flush();
        }
        applied
    }

    /// Remember an account stamp the pull loop saw but rejected on its cheap
    /// stamp gate, before the batch merge could record it (see `remote_stamps`).
    /// A row rejected there is already beaten by the local stamp of the key it
    /// resolved to, but when that key is the bound key it need not be the key a
    /// later local mark lands on — recording it under the bound key keeps the
    /// tombstone floor honest for the identity either way. Debounced like a
    /// position write: a kill inside the window loses the record, and the
    /// tombstone it would have floored degrades to the pre-floor behaviour
    /// rather than losing the mark itself (marks flush synchronously).
    pub fn note_remote_stamp(&self, key: RatingKey, stamp: i64) {
        self.note_remote_stamp_for(self.profile_index(), key, stamp);
    }

    /// [`note_remote_stamp`](Self::note_remote_stamp) for one named profile slot: the note
    /// lands only if that slot is STILL the seated watch profile when the mutation lock is
    /// taken (checked under the lock, after parking out any switch — the same discipline as
    /// [`merge_remotes_and_bind_for`](Self::merge_remotes_and_bind_for)). The account pull
    /// loop notes stamps for rows its cheap gate rejected, outside the profile-guarded batch
    /// merges; without the check a switch landing mid-loop floored the incoming viewer's
    /// tombstones with the outgoing viewer's account stamps.
    pub fn note_remote_stamp_for(&self, profile: u32, key: RatingKey, stamp: i64) {
        let ks = key.to_string();
        let changed = {
            let mut inner = self.shared.lock_inner_mutation();
            if self.shared.profile.load(Ordering::SeqCst) != profile {
                return;
            }
            if stamp > inner.file.remote_stamps.get(&ks).copied().unwrap_or(0) {
                Arc::make_mut(&mut inner.file)
                    .remote_stamps
                    .insert(ks, stamp);
                true
            } else {
                false
            }
        };
        if changed {
            self.dirty_or_flush();
        }
    }

    /// Remember which local item an account resume point was pushed under.
    /// Binding the already-bound key is a no-op with no write at all — the
    /// push path re-binds on every (throttled) push.
    pub fn bind_account_key(&self, content_id: &str, video_id: &str, key: RatingKey) {
        let bind_key = format!("{content_id}|{video_id}");
        let changed = {
            let mut inner = self.shared.lock_inner_mutation();
            if inner.file.account_keys.get(&bind_key) == Some(&key.0) {
                return;
            }
            let file = Arc::make_mut(&mut inner.file);
            file.account_keys.insert(bind_key, key.0);
            true
        };
        if changed {
            self.shared.flush();
        }
    }

    /// Batch form of [`bind_account_key`](Self::bind_account_key): one locked
    /// pass over every `(content_id, video_id, key)` bind and at most one
    /// synchronous flush, for a whole-season scrobble's account push.
    pub fn bind_account_keys(&self, binds: &[(String, String, RatingKey)]) {
        let changed = {
            let mut inner = self.shared.lock_inner_mutation();
            let mut changed = false;
            let mut made_mut = false;
            for (content_id, video_id, key) in binds {
                let bind_key = format!("{content_id}|{video_id}");
                if inner.file.account_keys.get(&bind_key) == Some(&key.0) {
                    continue;
                }
                changed = true;
                if !made_mut {
                    let _ = Arc::make_mut(&mut inner.file);
                    made_mut = true;
                }
                let file = Arc::get_mut(&mut inner.file).expect("made unique above");
                file.account_keys.insert(bind_key, key.0);
            }
            changed
        };
        if changed {
            self.shared.flush();
        }
    }

    pub fn account_key(&self, content_id: &str, video_id: &str) -> Option<RatingKey> {
        let g = self.shared.lock_inner();
        g.file.account_keys.get(&format!("{content_id}|{video_id}")).copied().map(RatingKey)
    }

    /// The current resume-point-ending generation (see `WatchShared::scrobble_gen`).
    /// The timeline worker drops a queued report whose captured generation no
    /// longer matches, instead of resurrecting the position it carried.
    pub fn scrobble_generation(&self) -> u64 {
        self.shared.scrobble_gen.load(Ordering::SeqCst)
    }

    fn bump_scrobble_generation(&self) {
        self.shared.scrobble_gen.fetch_add(1, Ordering::SeqCst);
    }

    pub fn scrobble(&self, key: RatingKey, watched: bool) {
        self.scrobble_many(&[key], watched);
    }

    /// Scrobble a whole show/season in one locked pass and one synchronous
    /// off-lock flush — E episodes are O(1) whole-file writes, not E. The
    /// flush is synchronous because a scrobble is a watched-state transition:
    /// it must never sit in the debounced loss class.
    pub fn scrobble_many(&self, keys: &[RatingKey], watched: bool) {
        let stamp = now_secs();
        let changed = {
            let mut inner = self.shared.lock_inner_mutation();
            let mut changed = false;
            let mut made_mut = false;
            for key in keys {
                let ks = key.to_string();
                // Watched always increments view_count, so it always changes;
                // unwatched changes only a live resume point / nonzero count.
                let item_changed = watched
                    || match inner.file.items.get(&ks) {
                        None => true,
                        Some(w) => w.offset_ms != 0 || w.view_count != 0,
                    };
                if !item_changed {
                    continue;
                }
                changed = true;
                let prev_stamp =
                    inner.file.items.get(&ks).map(|w| w.last_viewed_at).unwrap_or(0);
                let seen_stamp = inner.file.remote_stamps.get(&ks).copied().unwrap_or(0);
                if !made_mut {
                    let _ = Arc::make_mut(&mut inner.file);
                    made_mut = true;
                }
                let file = Arc::get_mut(&mut inner.file).expect("made unique above");
                let w = file.items.entry(ks).or_default();
                w.offset_ms = 0;
                // The transition stamp must be strictly newer than the stamp of the
                // resume point the account last saw from this device: merge ties go
                // to the remote side, so a mark made in the same second as that push
                // would otherwise lose to the push's own echo and the title would
                // re-enter Continue Watching. `now` alone ties in that second, hence
                // the `prev + 1` floor. It must also clear every account stamp this
                // device has ever pulled for the key (`remote_stamps`): those were
                // minted by other clocks, and a TV clock behind theirs would
                // otherwise stamp the tombstone below a pre-mark row that the next
                // pull then resurrects (seen on device). The row carries no resume
                // point any more (`offset_ms == 0` above), so this stamp never
                // affects the Continue Watching ordering, which only sorts live
                // resume points.
                let transition_stamp = stamp
                    .max(prev_stamp.saturating_add(1))
                    .max(seen_stamp.saturating_add(1));
                if watched {
                    w.view_count += 1;
                    w.last_viewed_at = transition_stamp;
                    w.last_stream = None;
                } else {
                    w.view_count = 0;
                    w.last_viewed_at = transition_stamp;
                }
            }
            changed
        };
        if changed {
            self.bump_scrobble_generation();
            self.shared.flush();
        }
    }

    pub fn clear_progress(&self, key: RatingKey) {
        let ks = key.to_string();
        let changed = {
            let mut inner = self.shared.lock_inner_mutation();
            let changed = inner
                .file
                .items
                .get(&ks)
                .is_some_and(|w| w.offset_ms != 0 || w.last_stream.is_some());
            if changed {
                let file = Arc::make_mut(&mut inner.file);
                // As in `scrobble_many`: floor above every account stamp seen for
                // the key, not just above the local stamp and this TV's clock.
                let seen_stamp = file.remote_stamps.get(&ks).copied().unwrap_or(0);
                if let Some(w) = file.items.get_mut(&ks) {
                    w.offset_ms = 0;
                    w.last_stream = None;
                    // Removal tombstone, as in `scrobble_many`: strictly newer
                    // than the stamp of the resume point being removed, so the
                    // account's pre-removal push loses the merge tie instead of
                    // bringing the card back. The row is out of Continue
                    // Watching (`offset_ms == 0`), so the ordering is unaffected.
                    let prev_stamp = w.last_viewed_at;
                    w.last_viewed_at = now_secs()
                        .max(prev_stamp.saturating_add(1))
                        .max(seen_stamp.saturating_add(1));
                }
            }
            changed
        };
        if changed {
            self.bump_scrobble_generation();
            // A removal is correctness-critical (the card must not reappear
            // after a crash), so it flushes synchronously like a scrobble.
            self.shared.flush();
        }
    }

    /// Whether any item carries a resume point, row snapshot or not. The synthetic
    /// Continue Watching seed's emptiness guard: an existing resume point — agent-made
    /// or otherwise — means the store is somebody's watch state, never a blank slate.
    pub fn has_resume_points(&self) -> bool {
        let g = self.shared.lock_inner();
        g.file.items.values().any(|w| w.offset_ms > 0)
    }

    /// Items with a resume point, most recent first, with their row snapshots.
    pub fn in_progress(&self) -> Vec<(RatingKey, Watch, serde_json::Value)> {
        let g = self.shared.lock_inner();
        let mut v: Vec<_> = g
            .file
            .items
            .iter()
            .filter(|(_, w)| w.offset_ms > 0)
            .filter_map(|(k, w)| Some((k.parse().ok()?, w.clone(), g.file.rows.get(k)?.clone())))
            .collect();
        v.sort_by_key(|(_, w, _)| -w.last_viewed_at);
        v
    }

    /// The same resume rows for a profile OTHER than the active one, read straight from that
    /// profile's durable redb row. At a switch boundary `set_profile` has not run yet (it waits for
    /// the watch sink, after the addon fetch), so `inner` still describes the outgoing viewer while
    /// the incoming Home is already being painted. This reads the incoming profile's own key
    /// without touching the shared profile/file, so no person's progress can leak into
    /// another's. A missing or corrupt row is an ordinary cache miss — an empty Vec, never an error.
    // watch state is already durable per profile; the switch hold can paint the
    // incoming viewer's Continue Watching from it instead of waiting for the watch sink.
    pub fn in_progress_for(&self, profile: u32) -> Vec<(RatingKey, Watch, serde_json::Value)> {
        let file = self.file_for_profile(profile);
        let mut v: Vec<_> = file
            .items
            .iter()
            .filter(|(_, w)| w.offset_ms > 0)
            .filter_map(|(k, w)| Some((k.parse().ok()?, w.clone(), file.rows.get(k)?.clone())))
            .collect();
        v.sort_by_key(|(_, w, _)| -w.last_viewed_at);
        v
    }

    /// One profile's durable watch rows for `keys`, read without switching the active profile.
    /// The profile-switch hold uses this to pick the incoming viewer's next episode before the
    /// watch sink swaps `set_profile`.
    pub fn watches_for(&self, profile: u32, keys: &[RatingKey]) -> std::collections::HashMap<RatingKey, Watch> {
        let file = self.file_for_profile(profile);
        keys.iter()
            .filter_map(|key| {
                file.items.get(&key.to_string()).cloned().map(|w| (*key, w))
            })
            .collect()
    }

    /// Recently finished rows (watched, no resume point left), newest first — the Continue
    /// Watching hub uses these to publish a show's next unwatched episode as its on-deck card.
    pub fn recently_finished(&self) -> Vec<(RatingKey, Watch)> {
        let g = self.shared.lock_inner();
        finished_items(&g.file.items)
    }

    /// [`recently_finished`](Self::recently_finished) for a profile being painted during a switch.
    pub fn recently_finished_for(&self, profile: u32) -> Vec<(RatingKey, Watch)> {
        let file = self.file_for_profile(profile);
        finished_items(&file.items)
    }

    /// One profile's durable watch row, read straight from the store. A missing or corrupt row
    /// is an ordinary cache miss. Used by the switch-hold readers so they never touch the active
    /// profile's in-memory state.
    fn file_for_profile(&self, profile: u32) -> WatchFile {
        self.shared.store.as_deref()
            .and_then(|s| {
                s.get(plx_nuvio_store::Table::Watch, &watch_key(profile))
                    .or_else(|| (profile == 1).then(|| s.get(plx_nuvio_store::Table::Watch, "state")).flatten())
            })
            .and_then(|b| serde_json::from_slice::<WatchFile>(&b).ok())
            .unwrap_or_default()
    }
}

fn finished_items(items: &HashMap<String, Watch>) -> Vec<(RatingKey, Watch)> {
    let mut v: Vec<(RatingKey, Watch)> = items
        .iter()
        .filter(|(_, w)| w.offset_ms == 0 && w.view_count > 0 && w.last_viewed_at > 0)
        .filter_map(|(k, w)| Some((k.parse().ok()?, w.clone())))
        .collect();
    v.sort_by_key(|(_, w)| -w.last_viewed_at);
    v
}

/// Pending account-watch pushes, kept durably in the one redb file (`Table::WatchOutbox`)
/// so a failed mirror RPC converges on a later drain instead of silently diverging until
/// some unrelated push happens to re-send that item. The typed encoding lives here, with
/// the rest of the watch state that owns it: `plx_nuvio_store` is deliberately schema-free
/// (opaque bytes, no serde) and this file already owns the `WatchFile` JSON encoding and
/// the injected `Arc<Store>` handle, so a `pins.rs`-style module there would have to grow
/// a hand-rolled text encoding for a payload this file can simply serde.
///
/// Semantics are deliberately narrow — outbox delivery is best-effort convergence, NOT a
/// new correctness leg. The local tombstone floor (`remote_stamps`, above) stays the
/// backstop that stops a stale account row resurrecting a removed/finished item even if
/// every delete below is dropped past its bounds; the outbox only makes the common case
/// (a transient failure) converge without waiting for the next report of that item.
///
/// Coalescing is latest-wins per (family, profile, key): one pending progress op (upsert
/// XOR delete) per `progress_key`, and separately one pending watched op (push XOR
/// delete) per leaf key. The two families are kept apart because a scrobble issues BOTH
/// a watched push/delete AND a progress delete for the same leaf — those are not
/// substitutes, and coalescing across them would drop one of the two RPCs the immediate
/// path makes today. Profile is part of the row key because the push targets the active
/// profile's account history (watch state itself is per profile slot): an op enqueued
/// under one viewer must never be delivered under another, so drain only attempts rows
/// whose profile is still the active one and leaves the rest for that viewer's return.
pub const WATCH_OUTBOX_MAX_OPS: usize = 512;
/// Drain attempts per op before it is dropped. Between attempts the op backs off
/// (`watch_outbox_backoff_ms`), and the 24-hour age bound below usually fires first for
/// an account that fails every time; this bound only exists so a permanently failing
/// account cannot keep an op alive on retries alone either.
pub const WATCH_OUTBOX_MAX_ATTEMPTS: u32 = 8;
/// How long an op may pend before it is dropped as stale, measured from its FIRST
/// enqueue (coalescing refreshes keep the original stamp, so a stream of failing
/// reports for one item cannot keep an op alive forever by refreshing its payload).
const WATCH_OUTBOX_TTL_MS: i64 = 24 * 60 * 60 * 1000;
/// First retry delay after a failed drain, doubled per attempt up to the ceiling.
const WATCH_OUTBOX_BACKOFF_BASE_MS: i64 = 60_000;
const WATCH_OUTBOX_BACKOFF_CEILING_MS: i64 = 60 * 60 * 1000;

/// The exponential retry delay after `attempts` failed drain attempts (attempts >= 1):
/// 60 s, 120 s, 240 s, … capped at one hour. Pure, so the schedule is pinnable in tests.
fn watch_outbox_backoff_ms(attempts: u32) -> i64 {
    let shift = attempts.saturating_sub(1).min(16);
    WATCH_OUTBOX_BACKOFF_BASE_MS
        .saturating_mul(1_i64 << shift)
        .min(WATCH_OUTBOX_BACKOFF_CEILING_MS)
}

/// Which account RPC a pending op replays. The payload fields below are the union of the
/// four RPCs' shapes; fields a kind does not use stay at their zero/`None`/empty defaults,
/// exactly as the immediate call sites leave them unset.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum WatchOutboxKind {
    /// `sync_push_watch_progress` for one entry.
    ProgressUpsert,
    /// `sync_delete_watch_progress` for one `progress_key`.
    ProgressDelete,
    /// `sync_push_watched_items` for one item.
    WatchedPush,
    /// `sync_delete_watched_items` for one leaf key.
    WatchedDelete,
}

impl WatchOutboxKind {
    /// The coalescing family letter in the row key: progress ops coalesce against
    /// progress ops, watched ops against watched ops, never across (see the module
    /// note above on why the families must not merge).
    fn family(self) -> char {
        match self {
            Self::ProgressUpsert | Self::ProgressDelete => 'p',
            Self::WatchedPush | Self::WatchedDelete => 'w',
        }
    }

    /// Whether this op moves a resume point (the kind the scrobble-generation guard
    /// applies to at drain: a queued upsert predating a scrobble must not resurrect
    /// the position the viewer just ended).
    fn is_progress_upsert(self) -> bool {
        matches!(self, Self::ProgressUpsert)
    }
}

impl Default for WatchOutboxKind {
    fn default() -> Self {
        Self::ProgressUpsert
    }
}

/// One pending account-watch push. Mirrors the corresponding `plx_stremio::nuvio` wire
/// row field-for-field, captured at enqueue time from the identity the immediate push
/// bound — so a later identity change (a TMDB id resolving differently) cannot rewrite
/// what this device already failed to send, and drain replays bytes the wire contract
/// already accepted once. Times are unix milliseconds, like the RPCs.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct WatchOutboxOp {
    pub kind: WatchOutboxKind,
    /// The profile slot active when the push failed; drain only delivers under it.
    pub profile: u32,
    /// The coalescing key inside its family: the `progress_key`
    /// (`content_id`, or `content_id_s{season}e{episode}`) for progress ops, and the
    /// same derivation from the leaf's content/season/episode for watched ops (the
    /// documented watched-delete key shape), so both families name one leaf alike.
    pub key: String,
    pub content_id: String,
    /// `"movie"` | `"series"` for the push kinds; empty for deletes, whose RPCs take
    /// no content type (watched delete) or no entry at all (progress delete).
    pub content_type: String,
    /// The film's own id or the episode's addon id (progress upserts only).
    pub video_id: String,
    pub season: Option<i64>,
    pub episode: Option<i64>,
    /// Watched-push rows only; the shim's immediate pushes leave it unset today.
    pub title: Option<String>,
    pub position_ms: i64,
    pub duration_ms: i64,
    pub last_watched_ms: i64,
    pub watched_at_ms: i64,
    /// The watch state's scrobble generation when this op was enqueued. A progress
    /// upsert whose generation has since moved is dropped at drain (see
    /// `WatchOutboxKind::is_progress_upsert`), matching the timeline worker's refusal
    /// to apply a report queued before a scrobble.
    pub scrobble_gen: u64,
    /// Failed DRAIN attempts so far (the immediate failure that enqueued the op is not
    /// counted; coalescing refreshes keep this count).
    pub attempts: u32,
    /// First-enqueue stamp (unix ms); coalescing refreshes preserve it.
    pub enqueued_at_ms: i64,
    /// Earliest unix-ms stamp at which drain may attempt this op again.
    pub next_attempt_at_ms: i64,
}

fn watch_outbox_row_key(family: char, profile: u32, key: &str) -> String {
    format!("{family}:{profile}:{key}")
}

impl WatchOutboxOp {
    fn fresh(
        kind: WatchOutboxKind,
        profile: u32,
        content_id: String,
        content_type: String,
        video_id: String,
        season: Option<i64>,
        episode: Option<i64>,
        scrobble_gen: u64,
        now_ms: i64,
    ) -> Self {
        let key = plx_stremio::nuvio::watch_progress_key(&content_id, season, episode);
        WatchOutboxOp {
            kind,
            profile,
            key,
            content_id,
            content_type,
            video_id,
            season,
            episode,
            scrobble_gen,
            enqueued_at_ms: now_ms,
            next_attempt_at_ms: now_ms,
            ..Default::default()
        }
    }

    pub fn progress_upsert(
        profile: u32,
        content_id: String,
        content_type: String,
        video_id: String,
        season: Option<i64>,
        episode: Option<i64>,
        position_ms: i64,
        duration_ms: i64,
        last_watched_ms: i64,
        scrobble_gen: u64,
        now_ms: i64,
    ) -> Self {
        let mut op = Self::fresh(
            WatchOutboxKind::ProgressUpsert,
            profile,
            content_id,
            content_type,
            video_id,
            season,
            episode,
            scrobble_gen,
            now_ms,
        );
        op.position_ms = position_ms;
        op.duration_ms = duration_ms;
        op.last_watched_ms = last_watched_ms;
        op
    }

    pub fn progress_delete(
        profile: u32,
        content_id: String,
        season: Option<i64>,
        episode: Option<i64>,
        scrobble_gen: u64,
        now_ms: i64,
    ) -> Self {
        Self::fresh(
            WatchOutboxKind::ProgressDelete,
            profile,
            content_id,
            String::new(),
            String::new(),
            season,
            episode,
            scrobble_gen,
            now_ms,
        )
    }

    pub fn watched_push(
        profile: u32,
        content_id: String,
        content_type: String,
        title: Option<String>,
        season: Option<i64>,
        episode: Option<i64>,
        watched_at_ms: i64,
        scrobble_gen: u64,
        now_ms: i64,
    ) -> Self {
        let mut op = Self::fresh(
            WatchOutboxKind::WatchedPush,
            profile,
            content_id,
            content_type,
            String::new(),
            season,
            episode,
            scrobble_gen,
            now_ms,
        );
        op.title = title;
        op.watched_at_ms = watched_at_ms;
        op
    }

    pub fn watched_delete(
        profile: u32,
        content_id: String,
        season: Option<i64>,
        episode: Option<i64>,
        scrobble_gen: u64,
        now_ms: i64,
    ) -> Self {
        Self::fresh(
            WatchOutboxKind::WatchedDelete,
            profile,
            content_id,
            String::new(),
            String::new(),
            season,
            episode,
            scrobble_gen,
            now_ms,
        )
    }

    /// The durable row key: family, profile slot, coalescing key.
    pub fn row_key(&self) -> String {
        watch_outbox_row_key(self.kind.family(), self.profile, &self.key)
    }

    /// Whether this op has outlived its bounds at `now_ms`: older than the TTL from
    /// its first enqueue, or out of drain attempts. A clock behind the enqueue stamp
    /// (negative age) is not expiry — the op simply is not due yet.
    fn is_spent(&self, now_ms: i64) -> bool {
        self.attempts >= WATCH_OUTBOX_MAX_ATTEMPTS
            || now_ms.saturating_sub(self.enqueued_at_ms) > WATCH_OUTBOX_TTL_MS
    }
}

/// What one drain pass did. `dropped` counts ops removed without a successful replay
/// (expired/attempts-spent pruned before the pass, progress upserts whose scrobble
/// generation moved, and ops whose final failed attempt spent them); those spent by a
/// failure are counted in BOTH `failed` and `dropped`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WatchOutboxDrainReport {
    pub attempted: usize,
    pub delivered: usize,
    pub failed: usize,
    pub dropped: usize,
}

/// The durable account-watch outbox over the injected store (`None` keeps the
/// memory-only degradation: enqueue is a no-op and drain attempts nothing, exactly
/// like the watch saver with no store installed).
pub struct WatchOutbox {
    store: Option<Arc<plx_nuvio_store::Store>>,
}

impl WatchOutbox {
    pub fn open_with_store(store: Option<Arc<plx_nuvio_store::Store>>) -> Self {
        WatchOutbox { store }
    }

    fn store(&self) -> Option<&plx_nuvio_store::Store> {
        self.store.as_deref()
    }

    fn decode(bytes: &[u8]) -> Option<WatchOutboxOp> {
        serde_json::from_slice(bytes).ok()
    }

    /// Every decodable row, in row-key order. An undecodable row (a hand edit or a
    /// newer build's future shape) is removed best-effort and skipped: it can never be
    /// replayed safely, and leaving it would wedge the cap accounting forever. The
    /// tombstone floor still covers the local side of such an op.
    fn load_all(&self) -> Vec<(String, WatchOutboxOp)> {
        let Some(store) = self.store() else { return Vec::new() };
        store
            .list(plx_nuvio_store::Table::WatchOutbox)
            .into_iter()
            .filter_map(|(row_key, bytes)| match Self::decode(&bytes) {
                Some(op) => Some((row_key, op)),
                None => {
                    let _ = store.remove(plx_nuvio_store::Table::WatchOutbox, &row_key);
                    plx_base::eventlog::log(&format!(
                        "pmsshim watch outbox: dropped unreadable row {row_key}"
                    ));
                    None
                }
            })
            .collect()
    }

    fn put(&self, op: &WatchOutboxOp) {
        let Some(store) = self.store() else { return };
        match serde_json::to_vec(op) {
            Ok(bytes) => {
                if let Err(error) = store.put(plx_nuvio_store::Table::WatchOutbox, &op.row_key(), &bytes) {
                    plx_base::eventlog::log(&format!(
                        "pmsshim watch outbox: durable put failed for {}: {error}",
                        op.row_key()
                    ));
                }
            }
            Err(error) => {
                plx_base::eventlog::log(&format!(
                    "pmsshim watch outbox: serialize failed for {}: {error}",
                    op.row_key()
                ));
            }
        }
    }

    /// Remove every spent op at `now_ms`, returning how many were dropped. Called at
    /// the head of enqueue and drain so expiry is enforced on the paths that already
    /// touch the table, not by a timer.
    fn prune_spent(&self, now_ms: i64) -> usize {
        let mut dropped = 0usize;
        for (row_key, op) in self.load_all() {
            if op.is_spent(now_ms) {
                if let Some(store) = self.store() {
                    let _ = store.remove(plx_nuvio_store::Table::WatchOutbox, &row_key);
                }
                dropped += 1;
            }
        }
        if dropped > 0 {
            plx_base::eventlog::log(&format!(
                "pmsshim watch outbox: dropped {dropped} spent op(s) (age bound or attempts bound)"
            ));
        }
        dropped
    }

    /// Queue `op` for a later drain, latest-wins per (family, profile, key): a pending
    /// op for the same row is replaced by the new payload/kind, but its first-enqueue
    /// stamp, attempt count and backoff deadline carry over — a repeated failure of the
    /// same item must neither extend the op's life nor make it due sooner than the
    /// backoff already scheduled. Expired ops are pruned first (freeing cap room), and
    /// a NEW row beyond [`WATCH_OUTBOX_MAX_OPS`] drops the oldest pending ops (with a
    /// log line) so a permanently failing account cannot grow the table without bound;
    /// coalescing keeps the table far below the cap in every ordinary failure burst.
    pub fn enqueue(&self, mut op: WatchOutboxOp) {
        let Some(store) = self.store() else { return };
        self.prune_spent(op.enqueued_at_ms);
        let row_key = op.row_key();
        let existing = store
            .get(plx_nuvio_store::Table::WatchOutbox, &row_key)
            .and_then(|bytes| Self::decode(&bytes));
        match existing {
            Some(old) => {
                op.enqueued_at_ms = old.enqueued_at_ms;
                op.attempts = old.attempts;
                op.next_attempt_at_ms = old.next_attempt_at_ms;
            }
            None => {
                let mut rows = self.load_all();
                if rows.len() >= WATCH_OUTBOX_MAX_OPS {
                    rows.sort_by(|a, b| {
                        a.1.enqueued_at_ms
                            .cmp(&b.1.enqueued_at_ms)
                            .then_with(|| a.0.cmp(&b.0))
                    });
                    let excess = rows.len() - WATCH_OUTBOX_MAX_OPS + 1;
                    let mut dropped_keys = Vec::new();
                    for (victim_key, _) in rows.iter().take(excess) {
                        let _ = store.remove(plx_nuvio_store::Table::WatchOutbox, victim_key);
                        dropped_keys.push(victim_key.clone());
                    }
                    plx_base::eventlog::log(&format!(
                        "pmsshim watch outbox: at the {}-op cap, dropped {} oldest op(s): {}",
                        WATCH_OUTBOX_MAX_OPS,
                        excess,
                        dropped_keys.join(", ")
                    ));
                }
            }
        }
        self.put(&op);
    }

    /// Forget any pending progress op for one key (an immediate push/delete for it
    /// just succeeded, superseding whatever is queued — replaying the queued payload
    /// afterwards would regress the account row to the older position).
    pub fn remove_progress(&self, profile: u32, key: &str) {
        self.remove_row(&watch_outbox_row_key('p', profile, key));
    }

    /// Forget any pending watched op for one leaf key (see [`Self::remove_progress`]).
    pub fn remove_watched(&self, profile: u32, key: &str) {
        self.remove_row(&watch_outbox_row_key('w', profile, key));
    }

    fn remove_row(&self, row_key: &str) {
        if let Some(store) = self.store() {
            let _ = store.remove(plx_nuvio_store::Table::WatchOutbox, row_key);
        }
    }

    /// The pending op count; used by callers/tests that pin enqueue/refusal behavior.
    pub fn pending_len(&self) -> usize {
        self.load_all().len()
    }

    /// Remove `row_key` only if it still holds exactly `expected` — a coalescing
    /// refresh that landed while an RPC was in flight is a NEWER op and must survive
    /// this drain's success/failure bookkeeping. Returns whether the row was removed.
    fn remove_if_unchanged(&self, row_key: &str, expected: &WatchOutboxOp) -> bool {
        let Some(store) = self.store() else { return false };
        let current = store
            .get(plx_nuvio_store::Table::WatchOutbox, row_key)
            .and_then(|bytes| Self::decode(&bytes));
        if current.as_ref() != Some(expected) {
            return false;
        }
        self.remove_row(row_key);
        true
    }

    /// One bounded drain pass: prune spent ops, then attempt at most `batch` due ops
    /// for `profile` (oldest first, so per-key order is the coalesced latest payload
    /// and cross-key order is enqueue order), replaying each through `apply`. `apply`
    /// runs with no store lock held and performs the one account RPC for the op; the
    /// caller supplies it (a closure over the account), which keeps this pass testable
    /// over a temp store and keeps every thread/cache policy in the caller. On success
    /// the row is removed (only if unchanged since the snapshot); on failure its
    /// attempts increment and its next attempt is backed off, or it is dropped when
    /// spent. A progress upsert whose scrobble generation moved since enqueue is
    /// dropped without an attempt. This function itself never refuses on
    /// synthetic/signed-out grounds — that gate belongs to the caller, exactly as it
    /// does for the immediate pushes — but a store-less outbox attempts nothing.
    pub fn drain_due<F>(
        &self,
        now_ms: i64,
        profile: u32,
        scrobble_gen: u64,
        batch: usize,
        apply: &mut F,
    ) -> WatchOutboxDrainReport
    where
        F: FnMut(&WatchOutboxOp) -> Result<(), ()>,
    {
        let mut report = WatchOutboxDrainReport::default();
        if self.store().is_none() || batch == 0 {
            return report;
        }
        report.dropped += self.prune_spent(now_ms);
        let mut due: Vec<WatchOutboxOp> = self
            .load_all()
            .into_iter()
            .map(|(_, op)| op)
            .filter(|op| op.profile == profile && op.next_attempt_at_ms <= now_ms)
            .collect();
        due.sort_by(|a, b| {
            a.enqueued_at_ms
                .cmp(&b.enqueued_at_ms)
                .then_with(|| a.row_key().cmp(&b.row_key()))
        });
        for op in due {
            if report.attempted >= batch {
                break;
            }
            if op.kind.is_progress_upsert() && op.scrobble_gen != scrobble_gen {
                if self.remove_if_unchanged(&op.row_key(), &op) {
                    report.dropped += 1;
                }
                continue;
            }
            // Re-read before spending the attempt: an immediate success (or a fresher
            // coalesced enqueue) may have superseded this snapshot while earlier ops
            // were in flight; the newer row is that newer op's own next drain.
            let current = self
                .store()
                .and_then(|s| s.get(plx_nuvio_store::Table::WatchOutbox, &op.row_key()))
                .and_then(|bytes| Self::decode(&bytes));
            if current.as_ref() != Some(&op) {
                continue;
            }
            report.attempted += 1;
            match apply(&op) {
                Ok(()) => {
                    self.remove_if_unchanged(&op.row_key(), &op);
                    report.delivered += 1;
                }
                Err(()) => {
                    report.failed += 1;
                    let mut updated = op.clone();
                    updated.attempts = op.attempts.saturating_add(1);
                    if updated.is_spent(now_ms) {
                        if self.remove_if_unchanged(&op.row_key(), &op) {
                            report.dropped += 1;
                        }
                    } else {
                        updated.next_attempt_at_ms =
                            now_ms.saturating_add(watch_outbox_backoff_ms(updated.attempts));
                        // Write back only over the snapshotted row: a fresher coalesced
                        // payload that landed during the RPC keeps its own bookkeeping.
                        let unchanged = self
                            .store()
                            .and_then(|s| s.get(plx_nuvio_store::Table::WatchOutbox, &op.row_key()))
                            .and_then(|bytes| Self::decode(&bytes));
                        if unchanged.as_ref() == Some(&op) {
                            self.put(&updated);
                        }
                    }
                }
            }
        }
        report
    }
}

/// How long a series' meta is retained. Its `videos` array IS the episode
/// list (`episodes_of` read it), so every series open revalidates it in the
/// background — but the row itself is kept for the full month as the warm
/// start and as the fallback when that revalidation fetch fails, instead of
/// being deleted at a refresh point.
pub const META_TTL_SERIES: Duration = Duration::from_secs(30 * 24 * 3600);
/// A movie's meta does not change once released, so the warm start may keep it far longer.
pub const META_TTL_MOVIE: Duration = Duration::from_secs(30 * 24 * 3600);
/// How long a failed series revalidation suppresses the next attempt (and
/// the window in which a series counts as refresh-due for the facts fill's
/// merge-base choice). Every series open spawns a revalidation regardless
/// of age — opens are user-paced and the flight claim dedups concurrent
/// ones — but against a dead addon the stamp serves the stale row for this
/// window instead of a fetch per open. Movies never revalidate: their meta
/// does not change once released.
pub const META_SERIES_REFRESH_AFTER: Duration = Duration::from_secs(3 * 3600);
/// The minimum gap between background revalidation spawns for one title:
/// a detail open and the row builds behind it share one fetch instead of
/// one per caller.
pub const META_REFRESH_MIN_INTERVAL_SECS: i64 = 60;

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
/// The most titles kept in memory; past it the oldest fetch leaves RAM only —
/// its redb row stays (the store's 50 MiB budget, not this cap, is the disk
/// policy) and `get()` reads it back through. This bounds resident parsed
/// metas and the boot parse, not retention.
const META_ROWS: usize = 1500;

#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct MetaRow {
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
    /// The injected store; `None` is memory-only.
    store: Option<Arc<plx_nuvio_store::Store>>,
    rows: Mutex<HashMap<(String, String), (i64, Arc<plx_stremio::model::Meta>)>>,
    /// When the facts fill last completed for a title with a deterministic answer that
    /// gained it nothing (the age rating TMDB has no answer for). Kept apart from `rows` so
    /// a title with no cached meta at all can still be throttled without pinning a blank
    /// meta row, and so stamping never rewrites the (possibly ~65 KB) meta row or its `at`.
    facts_tried: Mutex<HashMap<(String, String), i64>>,
    /// When the last episode revalidation for a series failed (addon down or
    /// empty answer), in unix seconds. In-memory only: while the stamp is
    /// inside [`META_SERIES_REFRESH_AFTER`], opens serve the stale row
    /// instead of paying a synchronous timeout per open — and woken
    /// single-flight waiters do not each re-lead their own fetch. A
    /// successful insert clears it.
    revalidate_failed: Mutex<HashMap<(String, String), i64>>,
    /// When the last background revalidation for a title was *spawned*, in
    /// unix seconds. Every series open spawns one, but `Shim::meta` is also
    /// called by non-open paths (list row building, on-deck, account pull):
    /// this stamp bounds a title to one spawned fetch per
    /// [`META_REFRESH_MIN_INTERVAL_SECS`] however many callers ask inside the
    /// window. Stamped synchronously at spawn time, before the worker runs.
    revalidate_attempted: Mutex<HashMap<(String, String), i64>>,
    /// When the last episode revalidation for a series succeeded, in unix
    /// seconds. Kept apart from the row's `at` so an unchanged revalidation
    /// can satisfy [`Self::series_refresh_due`] without rewriting a large
    /// redb row; in-memory only, with the row clock as the post-restart
    /// fallback (the first open revalidates in the background anyway).
    revalidated: Mutex<HashMap<(String, String), i64>>,
    /// Bumped by `retain_providers`/`clear` whenever rows are purged en
    /// masse. A `get()` that captured the generation before its durable read
    /// must not republish (or delete) against the new generation: its
    /// snapshot predates the purge and re-pinning it would resurrect a
    /// removed provider's meta.
    generation: AtomicU64,
}

/// How long a gain-nothing facts fill suppresses the next one for the same title. Past it
/// the fill asks again, so a rating a provider publishes later still lands within a week.
pub(crate) const FACTS_RETRY_SECS: i64 = 7 * 24 * 3600;

/// Row-key prefix distinguishing a facts stamp from a meta row inside the one MetaCache
/// table. A meta key is `{type}\t{id}` for the types this cache serves (`movie`/`series`),
/// so a stamp key can never collide with one.
const FACTS_STAMP_PREFIX: &str = "facts-tried\t";

fn facts_stamp_key(type_: &str, id: &str) -> String {
    format!("{FACTS_STAMP_PREFIX}{type_}\t{id}")
}

/// One facts stamp row: when a gain-nothing fill completed, in unix seconds.
#[derive(serde::Serialize, serde::Deserialize)]
struct FactsStampRow {
    at: i64,
}

fn cache_key(type_: &str, id: &str) -> String {
    format!("{type_}\t{id}")
}

/// Decode a row written by this cache. Rows written before the store's TTL envelope was adopted
/// are plain JSON; new rows are `[8-byte big-endian expiry][JSON]` (`cache_put`). Both must reload,
/// or the first boot after the switch would lose the warm start.
// the fork owns both caches and the store; this reads the fork's own two on-disk
// formats so the TTL envelope switch needs no data migration and cannot drop a still-live title.
//
// The format is told apart by inspection, not by trial parse: both row types
// are JSON objects, so a raw row starts with `{` and an enveloped row has
// `{` at offset 8 (the expiry's first byte is a millis timestamp's, never
// `{`). That makes boot pay one parse per row and tells the caller whether
// the row still needs its one-time envelope migration, instead of parsing
// every row again to ask. Anything matching neither shape falls back to the
// old try-both parse, so an unexpected row is judged exactly as before.
fn decode_cached<T: serde::de::DeserializeOwned>(bytes: &[u8]) -> Option<(T, bool)> {
    if bytes.first() == Some(&b'{') {
        return serde_json::from_slice(bytes).ok().map(|row| (row, false));
    }
    if bytes.get(8) == Some(&b'{') {
        return serde_json::from_slice(bytes.get(8..)?).ok().map(|row| (row, true));
    }
    serde_json::from_slice(bytes).ok().map(|row| (row, false))
        .or_else(|| serde_json::from_slice(bytes.get(8..)?).ok().map(|row| (row, true)))
}

/// Remove a boot's worth of expired cache rows in ONE store transaction,
/// instead of one transaction per row.
fn remove_keys(store: Option<&plx_nuvio_store::Store>, table: plx_nuvio_store::Table, keys: &[String]) {
    if keys.is_empty() {
        return;
    }
    if let Some(store) = store {
        let refs: Vec<&str> = keys.iter().map(String::as_str).collect();
        let _ = store.put_many(table, &[], &refs);
    }
}

/// The head of a stored cache row (`type`/`id`/`at`), parsed at boot to pick
/// the newest `cap` rows for RAM without building every row's object graph.
#[derive(serde::Deserialize)]
struct RowHead {
    #[serde(rename = "type")]
    type_: String,
    id: String,
    at: i64,
}

/// The `cap` newest `(at, ident)` pairs, oldest first ordering with the key
/// itself breaking `at` ties — the same order [`trim_to_cap`] evicts by, so
/// boot selection and the legacy trim agree on which rows are newest.
fn newest_idents(live: &[(i64, (String, String))], cap: usize) -> HashSet<(String, String)> {
    let mut sorted: Vec<&(i64, (String, String))> = live.iter().collect();
    sorted.sort();
    sorted
        .iter()
        .skip(sorted.len().saturating_sub(cap))
        .map(|(_, ident)| (*ident).clone())
        .collect()
}

/// Least-probe of a stored meta row for `retain_providers`: only the provider
/// stamp is read, so the addon-change scan does not build every `Meta`.
#[derive(serde::Deserialize)]
struct MetaProviderProbe {
    meta: MetaProviderOnly,
}

#[derive(serde::Deserialize)]
struct MetaProviderOnly {
    #[serde(default)]
    provider: Option<String>,
}

/// Trim a just-loaded cache map to `cap` rows, oldest `at` first, and return
/// the evicted keys (oldest first). Ties on `at` (rows fetched within the same
/// second) break on the key itself, so the trim is deterministic however the
/// hash map happened to iterate. Used only for the legacy-log boot path and
/// memory-only mode now: the stored path selects with [`newest_idents`]
/// instead. Eviction here is memory-only — a trimmed row with a store behind
/// it stays in redb and `get()` reads it back through.
fn trim_to_cap<K, V>(rows: &mut HashMap<K, (i64, V)>, cap: usize) -> Vec<K>
where
    K: Clone + Eq + std::hash::Hash + Ord,
{
    if rows.len() <= cap {
        return Vec::new();
    }
    let mut by_at: Vec<(i64, K)> = rows.iter().map(|(key, (at, _))| (*at, key.clone())).collect();
    by_at.sort();
    let excess = rows.len() - cap;
    let evicted: Vec<K> = by_at.into_iter().take(excess).map(|(_, key)| key).collect();
    for key in &evicted {
        rows.remove(key);
    }
    evicted
}

/// Evict exactly ONE entry from `map`: the one with the minimum stamp, as
/// extracted by `stamp` from its value. Ties keep `HashMap::iter().min_by_key`
/// semantics (first minimum in iteration order wins) — deliberately not the
/// key tie-break [`trim_to_cap`] uses for its batch boot trim. The caller
/// owns the trigger (cap reached, new key only, …); this removes only the
/// in-memory entry and returns its key. The evicted row's durable copy (and
/// facts stamp, for metas) stays in the store — `get()` reads it back
/// through, so eviction is not deletion. An empty map evicts nothing.
pub(crate) fn evict_oldest_by_stamp<K, V, S>(
    map: &mut HashMap<K, V>,
    stamp: impl Fn(&V) -> S,
) -> Option<K>
where
    K: Clone + Eq + std::hash::Hash,
    S: Ord,
{
    let oldest = map.iter().min_by_key(|(_, v)| stamp(v)).map(|(k, _)| k.clone())?;
    map.remove(&oldest);
    Some(oldest)
}

impl MetaCache {
    pub fn open_with_store(store: Option<Arc<plx_nuvio_store::Store>>, dir: Option<&Path>) -> Arc<MetaCache> {
        let now = now_secs();
        let mut rows: HashMap<(String, String), (i64, Arc<plx_stremio::model::Meta>)> = HashMap::new();
        let stored = store.as_deref()
            .map(|s| s.list(plx_nuvio_store::Table::MetaCache))
            .unwrap_or_default();
        // Facts stamps share this table under their own key prefix; they load into their own
        // map below and must not be read as meta rows (or taken for a reason to skip the
        // legacy migration under them).
        let (stamp_stored, stored): (Vec<_>, Vec<_>) =
            stored.into_iter().partition(|(key, _)| key.starts_with(FACTS_STAMP_PREFIX));
        if stored.is_empty() {
            // Legacy JSONL migration (one-time): every live row is written to
            // the store enveloped, and only the newest [`META_ROWS`] are
            // parsed into RAM — the rest stay durable for read-through.
            let (legacy, _skipped) = crate::legacy::meta_jsonl(dir);
            // Fold last-line-wins into the map first (expired lines skipped,
            // as before), then write each distinct row once — not one redb
            // transaction per log line.
            for row in legacy {
                if now.saturating_sub(row.at) >= meta_ttl(&row.type_) {
                    continue;
                }
                rows.insert((row.type_.clone(), row.id.clone()), (row.at, Arc::new(row.meta)));
            }
            if let Some(store) = store.as_deref() {
                for ((type_, id), (at, meta)) in &rows {
                    let row = MetaRow { type_: type_.clone(), id: id.clone(), at: *at, meta: (**meta).clone() };
                    if let Ok(bytes) = serde_json::to_vec(&row) {
                        let _ = store.cache_put(
                            plx_nuvio_store::NuvioCache::Meta,
                            &cache_key(type_, id),
                            Duration::from_secs(meta_ttl(type_) as u64),
                            &bytes,
                        );
                    }
                }
            }
            let _ = trim_to_cap(&mut rows, META_ROWS);
        } else {
            // Stored path. Boot probes only each row's head (`type`/`id`/`at`)
            // to expire and to rank by `at`, then fully parses just the
            // newest [`META_ROWS`] into RAM. Rows past the cap keep their
            // redb row — the store budget sheds them, `get()` reads them
            // back — so boot parses O(cap) metas, not O(table).
            let mut live: Vec<(i64, (String, String))> = Vec::new();
            let mut by_store_key: HashMap<String, ((String, String), bool, bool)> = HashMap::new();
            let mut expired_keys: Vec<String> = Vec::new();
            for (key, bytes) in &stored {
                let Some((head, enveloped)) = decode_cached::<RowHead>(bytes) else { continue };
                // The store key must name the head's ident (every writer
                // derives one from the other). A mismatch is a corrupt or
                // foreign row: batch-delete it with the expired below rather
                // than loading it under an identity `get()` can never ask
                // for. With the check, idents are unique by construction —
                // store keys are unique and each ident comes from its key.
                let key_ident = key.split_once('\t').map(|(t, i)| (t, i));
                if key_ident != Some((head.type_.as_str(), head.id.as_str())) {
                    expired_keys.push(key.clone());
                    continue;
                }
                if now.saturating_sub(head.at) >= meta_ttl(&head.type_) {
                    // Expired rows left in the store kept their (large) JSON
                    // forever and the 50 MiB cleanup mistook them for
                    // far-future rows; delete them here, batched below.
                    expired_keys.push(key.clone());
                    continue;
                }
                // A legacy envelope can expire long before the row's hard TTL
                // (series rows written by the pre-30d build carry a 6 h
                // envelope). Those are rewritten below to at + hard TTL, so
                // the store budget pass sheds by the row's real expiry.
                let envelope_stale = enveloped && bytes.get(..8).is_some_and(|raw| {
                    let expiry_ms = u64::from_be_bytes(raw.try_into().unwrap_or_default());
                    let hard_ms = (head.at.saturating_add(meta_ttl(&head.type_)) as u64).saturating_mul(1000);
                    expiry_ms < hard_ms
                });
                let ident = (head.type_, head.id);
                live.push((head.at, ident.clone()));
                by_store_key.insert(key.clone(), (ident, enveloped, envelope_stale));
            }
            remove_keys(store.as_deref(), plx_nuvio_store::Table::MetaCache, &expired_keys);
            let selected = newest_idents(&live, META_ROWS);
            let mut corrupt_keys: Vec<String> = Vec::new();
            for (key, bytes) in &stored {
                let Some((ident, enveloped, envelope_stale)) = by_store_key.get(key) else { continue };
                let needs_rewrite = !enveloped || *envelope_stale;
                let selected_row = selected.contains(ident);
                if selected_row {
                    let Some((row, _)) = decode_cached::<MetaRow>(bytes) else {
                        corrupt_keys.push(key.clone());
                        continue;
                    };
                    if needs_rewrite {
                        // One-time envelope migration: plain-JSON rows gain an
                        // envelope, stale-envelope rows are extended to
                        // at + hard TTL. Steady-state rows write nothing.
                        if let (Some(store), Ok(out)) = (store.as_deref(), serde_json::to_vec(&row)) {
                            let remaining = (row.at + meta_ttl(&row.type_) - now).max(0) as u64;
                            let _ = store.cache_put(
                                plx_nuvio_store::NuvioCache::Meta,
                                key,
                                Duration::from_secs(remaining),
                                &out,
                            );
                        }
                    }
                    rows.insert((row.type_, row.id), (row.at, Arc::new(row.meta)));
                } else if needs_rewrite {
                    // Past the RAM cap but still live: migrate its envelope
                    // too, so the budget pass can shed it by expiry later.
                    let Some((row, _)) = decode_cached::<MetaRow>(bytes) else {
                        corrupt_keys.push(key.clone());
                        continue;
                    };
                    if let (Some(store), Ok(out)) = (store.as_deref(), serde_json::to_vec(&row)) {
                        let remaining = (row.at + meta_ttl(&row.type_) - now).max(0) as u64;
                        let _ = store.cache_put(
                            plx_nuvio_store::NuvioCache::Meta,
                            key,
                            Duration::from_secs(remaining),
                            &out,
                        );
                    }
                }
            }
            // Head-live but body-corrupt rows we fully parsed: delete them
            // batched instead of letting them displace valid rows at every
            // boot. (Past-cap enveloped rows are not body-parsed here; `get()`
            // deletes those on read.)
            remove_keys(store.as_deref(), plx_nuvio_store::Table::MetaCache, &corrupt_keys);
        }
        // Facts stamps: keep the ones still inside the retry window, delete the rest in the
        // same batched pass. A meta row written before stamps existed simply has no stamp
        // row and loads as never attempted. Stamps are kept for every title with one,
        // in RAM or only on disk — residency no longer decides throttling.
        let mut facts_tried: HashMap<(String, String), i64> = HashMap::new();
        let mut expired_stamp_keys: Vec<String> = Vec::new();
        for (key, bytes) in stamp_stored {
            let Some((row, _)) = decode_cached::<FactsStampRow>(&bytes) else { continue };
            let Some(rest) = key.strip_prefix(FACTS_STAMP_PREFIX) else { continue };
            let Some((type_, id)) = rest.split_once('\t') else { continue };
            if now.saturating_sub(row.at) >= FACTS_RETRY_SECS {
                expired_stamp_keys.push(key);
            } else {
                facts_tried.insert((type_.to_string(), id.to_string()), row.at);
            }
        }
        remove_keys(store.as_deref(), plx_nuvio_store::Table::MetaCache, &expired_stamp_keys);
        Arc::new(MetaCache { store, rows: Mutex::new(rows), facts_tried: Mutex::new(facts_tried), revalidate_failed: Mutex::new(HashMap::new()), revalidate_attempted: Mutex::new(HashMap::new()), revalidated: Mutex::new(HashMap::new()), generation: AtomicU64::new(0) })
    }

    /// The cached meta for a title: RAM first, then the durable row. A
    /// durable hit is republished into RAM (evicting the oldest past
    /// [`META_ROWS`]) so a reopened title is hot again; the redb read and
    /// JSON parse happen outside the lock, mirroring `SubtitleCache::get`.
    /// An expired durable row (by the row's own `at` clock) is deleted and
    /// reads as a miss. No store installed means RAM only, as before.
    pub fn get(&self, type_: &str, id: &str) -> Option<Arc<plx_stremio::model::Meta>> {
        let key = (type_.to_string(), id.to_string());
        {
            let mut rows = self.rows.lock().unwrap_or_else(|e| e.into_inner());
            match rows.get(&key) {
                Some((at, meta)) if now_secs().saturating_sub(*at) < meta_ttl(type_) => {
                    return Some(Arc::clone(meta));
                }
                Some(_) => {
                    rows.remove(&key);
                }
                None => {}
            }
        }
        let store = self.store.as_deref()?;
        // Captured before the durable read: if a purge (`retain_providers`/
        // `clear`) lands while we read, this snapshot predates it — serve it
        // to this one in-flight caller, but neither republish nor delete.
        let generation = self.generation.load(Ordering::SeqCst);
        let store_key = cache_key(type_, id);
        let bytes = store.get(plx_nuvio_store::Table::MetaCache, &store_key)?;
        let purged_mid_read = || self.generation.load(Ordering::SeqCst) != generation;
        let Some((row, _)) = decode_cached::<MetaRow>(&bytes) else {
            // Undecodable: a miss either way. Delete only the exact bytes we
            // read (a fresher insert may have landed since), never blindly.
            if !purged_mid_read() && store.get(plx_nuvio_store::Table::MetaCache, &store_key).as_deref() == Some(&bytes[..]) {
                let _ = store.remove(plx_nuvio_store::Table::MetaCache, &store_key);
            }
            return None;
        };
        if row.type_ != type_ || row.id != id {
            return None;
        }
        if now_secs().saturating_sub(row.at) >= meta_ttl(type_) {
            if !purged_mid_read() && store.get(plx_nuvio_store::Table::MetaCache, &store_key).as_deref() == Some(&bytes[..]) {
                let _ = store.remove(plx_nuvio_store::Table::MetaCache, &store_key);
            }
            return None;
        }
        let meta = Arc::new(row.meta);
        if purged_mid_read() {
            return Some(meta);
        }
        let mut rows = self.rows.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((at, existing)) = rows.get(&key) {
            if now_secs().saturating_sub(*at) < meta_ttl(type_) {
                // A fresher insert landed during the durable read; it wins.
                return Some(Arc::clone(existing));
            }
        }
        if !rows.contains_key(&key) && rows.len() >= META_ROWS {
            let _ = evict_oldest_by_stamp(&mut rows, |(at, _)| *at);
        }
        rows.insert(key, (row.at, Arc::clone(&meta)));
        Some(meta)
    }

    /// The purge generation (see the `generation` field): callers capture it
    /// before a fetch and skip the insert when it moved, so a fetch that
    /// started before a `retain_providers`/`clear` purge cannot resurrect
    /// the purged row.
    pub(crate) fn generation(&self) -> u64 {
        self.generation.load(Ordering::SeqCst)
    }

    /// The `at` clock of the live row for a title, RAM first, then the
    /// durable row's head — the fallback matters when a read-through hit was
    /// served without republishing (purge raced it) or the RAM entry was
    /// evicted between `get()` and this read.
    pub(crate) fn row_at(&self, type_: &str, id: &str) -> Option<i64> {
        {
            let rows = self.rows.lock().unwrap_or_else(|e| e.into_inner());
            if let Some((at, _)) = rows.get(&(type_.to_string(), id.to_string())) {
                return Some(*at);
            }
        }
        let bytes = self.store.as_deref()?.get(
            plx_nuvio_store::Table::MetaCache,
            &cache_key(type_, id),
        )?;
        let (head, _) = decode_cached::<RowHead>(&bytes)?;
        (head.type_ == type_ && head.id == id).then_some(head.at)
    }

    /// Record a failed episode revalidation for a series (see the
    /// `revalidate_failed` field). Stamps older than the refresh window are
    /// pruned on write, as in `stamp_facts_attempt_at`.
    pub(crate) fn note_revalidate_failed(&self, type_: &str, id: &str) {
        let now = now_secs();
        let mut failed = self.revalidate_failed.lock().unwrap_or_else(|e| e.into_inner());
        failed.retain(|_, at| now.saturating_sub(*at) < META_SERIES_REFRESH_AFTER.as_secs() as i64);
        failed.insert((type_.to_string(), id.to_string()), now);
    }

    /// Whether a failed revalidation stamp is still inside its window: opens
    /// serve the stale row meanwhile instead of spawning another fetch
    /// against a dead addon. Checked before every background spawn.
    pub(crate) fn revalidate_suppressed(&self, type_: &str, id: &str) -> bool {
        let failed = self.revalidate_failed.lock().unwrap_or_else(|e| e.into_inner());
        match failed.get(&(type_.to_string(), id.to_string())) {
            Some(at) => now_secs().saturating_sub(*at) < META_SERIES_REFRESH_AFTER.as_secs() as i64,
            None => false,
        }
    }

    /// Whether a background revalidation for this title was spawned inside
    /// [`META_REFRESH_MIN_INTERVAL_SECS`]: callers serve the cached row
    /// meanwhile instead of spawning another fetch.
    pub(crate) fn revalidate_recently_attempted(&self, type_: &str, id: &str) -> bool {
        let attempted = self.revalidate_attempted.lock().unwrap_or_else(|e| e.into_inner());
        match attempted.get(&(type_.to_string(), id.to_string())) {
            Some(at) => now_secs().saturating_sub(*at) < META_REFRESH_MIN_INTERVAL_SECS,
            None => false,
        }
    }

    /// Stamp a background revalidation spawn for this title at `now`,
    /// pruning stamps older than the minimum interval, as in
    /// `note_revalidate_failed`.
    pub(crate) fn note_revalidate_attempt(&self, type_: &str, id: &str) {
        let now = now_secs();
        let mut attempted = self.revalidate_attempted.lock().unwrap_or_else(|e| e.into_inner());
        attempted.retain(|_, at| now.saturating_sub(*at) < META_REFRESH_MIN_INTERVAL_SECS);
        attempted.insert((type_.to_string(), id.to_string()), now);
    }

    /// Record a successful episode revalidation for a title without rewriting
    /// its meta row, and clear any failed-revalidation stamp. Entries older
    /// than [`META_SERIES_REFRESH_AFTER`] are pruned on write.
    pub(crate) fn note_revalidated(&self, type_: &str, id: &str) {
        let key = (type_.to_string(), id.to_string());
        self.revalidate_failed
            .lock().unwrap_or_else(|e| e.into_inner())
            .remove(&key);
        let now = now_secs();
        let mut stamps = self.revalidated.lock().unwrap_or_else(|e| e.into_inner());
        stamps.retain(|_, at| now.saturating_sub(*at) < META_SERIES_REFRESH_AFTER.as_secs() as i64);
        stamps.insert(key, now);
    }

    /// Whether a series row's episode list is at least
    /// [`META_SERIES_REFRESH_AFTER`] old (and no failed revalidation is
    /// suppressing): the facts fill's cue to base its merge on a fresh
    /// answer instead of the cached row. Movies never revalidate.
    pub(crate) fn series_refresh_due(&self, type_: &str, id: &str) -> bool {
        if type_ != "series" {
            return false;
        }
        if self.revalidate_suppressed(type_, id) {
            return false;
        }
        let Some(at) = self.row_at(type_, id) else { return false };
        let key = (type_.to_string(), id.to_string());
        let last = self.revalidated
            .lock().unwrap_or_else(|e| e.into_inner())
            .get(&key)
            .copied()
            .map_or(at, |revalidated| at.max(revalidated));
        now_secs().saturating_sub(last) >= META_SERIES_REFRESH_AFTER.as_secs() as i64
    }

    pub fn insert(self: &Arc<Self>, type_: &str, id: &str, meta: Arc<plx_stremio::model::Meta>) {
        self.insert_at(type_, id, meta, now_secs());
    }

    /// Insert preserving an existing row clock instead of stamping `now`:
    /// for a patch that filled blank fields on a fetched row (the TMDB
    /// enrichment write-back), where re-stamping would falsely present the
    /// row's episode list as just-refreshed and suppress its revalidation.
    pub(crate) fn insert_with_at(
        self: &Arc<Self>,
        type_: &str,
        id: &str,
        meta: Arc<plx_stremio::model::Meta>,
        at: i64,
    ) {
        self.insert_at(type_, id, meta, at);
    }

    fn insert_at(
        self: &Arc<Self>,
        type_: &str,
        id: &str,
        meta: Arc<plx_stremio::model::Meta>,
        at: i64,
    ) {
        let key = (type_.to_string(), id.to_string());
        {
            let mut rows = self.rows.lock().unwrap_or_else(|e| e.into_inner());
            if !rows.contains_key(&key) && rows.len() >= META_ROWS {
                // Memory eviction only: the evicted row's redb copy stays
                // (the store budget is the disk policy) and `get()` reads
                // it back through, facts stamp included.
                let _ = evict_oldest_by_stamp(&mut rows, |(at, _)| *at);
            }
            rows.insert(key.clone(), (at, Arc::clone(&meta)));
        }
        // A landed write clears any failed-revalidation stamp for the title.
        self.revalidate_failed
            .lock().unwrap_or_else(|e| e.into_inner())
            .remove(&key);
        let row = MetaRow { type_: type_.to_string(), id: id.to_string(), at, meta: (*meta).clone() };
        if let (Some(store), Ok(bytes)) = (self.store.as_deref(), serde_json::to_vec(&row)) {
            // Envelope runs to at + hard TTL, not now + TTL: identical for a
            // fresh insert, and correct for a clock-preserving patch.
            let remaining = (at + meta_ttl(type_) - now_secs()).max(0) as u64;
            let _ = store.cache_put(
                plx_nuvio_store::NuvioCache::Meta,
                &cache_key(type_, id),
                Duration::from_secs(remaining),
                &bytes,
            );
        }
        // A fresh write supersedes any gain-nothing stamp for the title: the
        // next fill asks again instead of honouring a throttle recorded
        // against the older answer. The stamp row is removed only when one
        // was actually present, so an ordinary insert stays one transaction.
        if self.take_facts_stamp(&key) {
            if let Some(store) = self.store.as_deref() {
                let _ = store.remove(plx_nuvio_store::Table::MetaCache, &facts_stamp_key(type_, id));
            }
        }
    }

    fn take_facts_stamp(&self, key: &(String, String)) -> bool {
        self.facts_tried.lock().unwrap_or_else(|e| e.into_inner()).remove(key).is_some()
    }

    /// When the facts fill last completed for this title with a deterministic answer that
    /// gained it nothing, if it did within the retry window's memory.
    pub(crate) fn facts_attempt_at(&self, type_: &str, id: &str) -> Option<i64> {
        self.facts_tried
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&(type_.to_string(), id.to_string()))
            .copied()
    }

    /// Whether a gain-nothing fill for this title completed less than
    /// [`FACTS_RETRY_SECS`] ago, so asking again now would only re-download the answers
    /// that already gained nothing.
    pub(crate) fn facts_recently_tried(&self, type_: &str, id: &str) -> bool {
        match self.facts_attempt_at(type_, id) {
            Some(at) => now_secs().saturating_sub(at) < FACTS_RETRY_SECS,
            None => false,
        }
    }

    /// Stamp a gain-nothing facts fill for this title at the current time.
    pub(crate) fn stamp_facts_attempt(self: &Arc<Self>, type_: &str, id: &str) {
        self.stamp_facts_attempt_at(type_, id, now_secs());
    }

    /// Stamp a gain-nothing facts fill for this title at `at`, durably, in one locked pass
    /// that also prunes every other stamp older than the retry window (and removes their
    /// rows). Only the tiny stamp row is written — the meta row, its `at` clock included,
    /// is untouched, so the title's meta still expires on its original schedule. The stamp
    /// row carries the window as its TTL envelope, so the store's own purge drops it once
    /// the window passes even if the title is never asked again.
    pub(crate) fn stamp_facts_attempt_at(self: &Arc<Self>, type_: &str, id: &str, at: i64) {
        let key = (type_.to_string(), id.to_string());
        let pruned: Vec<(String, String)> = {
            let mut tried = self.facts_tried.lock().unwrap_or_else(|e| e.into_inner());
            let pruned: Vec<(String, String)> = tried
                .iter()
                .filter(|(_, stamp)| at.saturating_sub(**stamp) >= FACTS_RETRY_SECS)
                .map(|(k, _)| k.clone())
                .collect();
            for k in &pruned {
                tried.remove(k);
            }
            tried.insert(key, at);
            pruned
        };
        if let Some(store) = self.store.as_deref() {
            if let Ok(bytes) = serde_json::to_vec(&FactsStampRow { at }) {
                let _ = store.cache_put(
                    plx_nuvio_store::NuvioCache::Meta,
                    &facts_stamp_key(type_, id),
                    Duration::from_secs(FACTS_RETRY_SECS as u64),
                    &bytes,
                );
            }
            for (t, i) in &pruned {
                let _ = store.remove(plx_nuvio_store::Table::MetaCache, &facts_stamp_key(t, i));
            }
        }
    }

    /// Forget everything — the addon set changed, so the metas may describe other content.
    /// Facts stamps go with the rows: a provider set that just changed may now be the one
    /// that has the fact a gain-nothing stamp recorded against the old set.
    pub fn clear(self: &Arc<Self>) {
        // Bump first: an in-flight read-through `get()` must not republish
        // a row this clear is wiping.
        self.generation.fetch_add(1, Ordering::SeqCst);
        self.rows.lock().unwrap_or_else(|e| e.into_inner()).clear();
        self.facts_tried.lock().unwrap_or_else(|e| e.into_inner()).clear();
        self.revalidated.lock().unwrap_or_else(|e| e.into_inner()).clear();
        if let Some(store) = self.store.as_deref() {
            let _ = plx_nuvio_store::clear_table_in(store, plx_nuvio_store::Table::MetaCache);
        }
    }

    /// Drop only the rows a provider set can no longer answer, and keep everything still
    /// reachable warm. `keep` is the set of enabled provider transport URLs **plus the baked
    /// providers** the shim always has (Cinemeta and Nuvio Catalog), so disabling an installed
    /// addon whose data the baked one still serves loses nothing.
    ///
    /// A row with no provider stamp — written by a build before provenance existed, or by a test
    /// fake — cannot be proven still valid, so it is dropped on a meta-set change. Returns how
    /// many rows went, for one log line.
    ///
    /// Both tiers are scanned: RAM rows by their parsed provider, durable-only
    /// rows (past [`META_ROWS`], now readable through `get()`) by a provider
    /// probe over the stored table. Without the durable scan a removed
    /// addon's metas would survive in redb and read back through.
    pub fn retain_providers(self: &Arc<Self>, keep: &std::collections::HashSet<String>) -> usize {
        // Bump first: an in-flight read-through `get()` holding a snapshot
        // from a provider that is leaving must not republish it.
        self.generation.fetch_add(1, Ordering::SeqCst);
        let mut dropped: Vec<(String, String)> = {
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
        let already: HashSet<(String, String)> = dropped.iter().cloned().collect();
        // RAM is authoritative for rows it still holds: a kept RAM row whose
        // durable copy probes "gone" (its `cache_put` failed, leaving an
        // older row) must not lose the durable row or its stamp from under
        // the live RAM entry.
        let ram_kept: HashSet<(String, String)> = self.rows
            .lock().unwrap_or_else(|e| e.into_inner())
            .keys().cloned().collect();
        if let Some(store) = self.store.as_deref() {
            for (key, bytes) in store.list(plx_nuvio_store::Table::MetaCache) {
                if key.starts_with(FACTS_STAMP_PREFIX) {
                    continue;
                }
                let Some((type_, id)) = key.split_once('\t') else { continue };
                let ident = (type_.to_string(), id.to_string());
                if already.contains(&ident) || ram_kept.contains(&ident) {
                    continue;
                }
                // Undecodable as a probe reads as unstamped: dropped, like a
                // row with no provider (it could never be proven valid).
                let provider = decode_cached::<MetaProviderProbe>(&bytes)
                    .and_then(|(probe, _)| probe.meta.provider);
                if provider.as_deref().is_none_or(|p| !keep.contains(p)) {
                    dropped.push(ident);
                }
            }
        }
        // A dropped row's gain-nothing stamp goes with it; a retained row keeps its stamp,
        // recorded against the providers that are still reachable.
        {
            let mut tried = self.facts_tried.lock().unwrap_or_else(|e| e.into_inner());
            for key in &dropped {
                tried.remove(key);
            }
        }
        {
            let mut revalidated = self.revalidated.lock().unwrap_or_else(|e| e.into_inner());
            for key in &dropped {
                revalidated.remove(key);
            }
        }
        if let Some(store) = self.store.as_deref() {
            for (type_, id) in &dropped {
                let _ = store.remove(plx_nuvio_store::Table::MetaCache, &cache_key(type_, id));
                let _ = store.remove(plx_nuvio_store::Table::MetaCache, &facts_stamp_key(type_, id));
            }
        }
        dropped.len()
    }

}

/// TMDB enrichment does not change once a title is out: a cast and a trailer are as stable as the
/// movie's meta, so it is kept as long as a movie's meta is.
pub const ENRICH_TTL: Duration = Duration::from_secs(30 * 24 * 3600);
/// The most enrichments kept in memory; past it the oldest leaves RAM only —
/// its redb row stays (the store budget is the disk policy) and `get()`
/// reads it back through, as in `MetaCache`.
const ENRICH_ROWS: usize = 1500;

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
/// The display header of a title, kept beside its enrichment so a detail row can be
/// built from the one canonical (IMDb-keyed) record with no TMDB or addon fetch —
/// the fields `tmdb_details_row`/`tmdb_show_details_row` derive from a live details
/// answer, plus the facts only an addon meta carries (certification, IMDb rating).
/// URLs are stored as the live builders emit them. `None` on rows written before
/// the header existed: they refresh once and gain one.
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct TitleHeader {
    pub title: String,
    pub poster: Option<String>,
    pub backdrop: Option<String>,
    pub logo: Option<String>,
    pub overview: Option<String>,
    pub genres: Vec<String>,
    pub release_date: Option<String>,
    /// Runtime in milliseconds as the live row publishes it (`0` when TMDB named none).
    pub runtime_ms: i64,
    /// The IMDb id behind this title, when resolved — the external-facing identity
    /// streams, subtitles, markers, and the Nuvio account all require.
    pub imdb_id: Option<String>,
    pub certification: Option<String>,
    pub imdb_rating: Option<String>,
}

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
    /// TMDB's audience `vote_average` (0–10) from the same details answer, published on the
    /// detail row as the `themoviedb://image.rating` audience score. `None` is only meaningful
    /// together with `score_fetched`: a completed fetch for a title TMDB has no vote for.
    pub score: Option<f64>,
    /// Whether a completed TMDB fetch was ever asked for the vote. Rows written before the
    /// score was kept deserialize with this `false` (the container default), so the detail
    /// read treats them as incomplete and refreshes once — exactly like a row missing its
    /// related shelf — while a fetched-without-vote row (`score_fetched`, no score) is
    /// complete and never refetches on every open.
    pub score_fetched: bool,
    /// Whether this fetch kept cast at the wide cap (20 billed). Rows written
    /// while the cap was 10 deserialize with this `false` (the container
    /// default), so the detail read treats them as incomplete and refreshes
    /// once — the same one-time convergence `score_fetched` gave the vote.
    /// A fetch TMDB answered with no cast still sets it: the cap was applied,
    /// there was simply nobody to keep.
    pub cast_wide: bool,
    /// The display header for the canonical-record detail build (`None` on rows
    /// written before it was kept — those refresh once and gain one).
    pub header: Option<TitleHeader>,
}

impl Enrichment {
    // The per-request clones here are inherent while the cache entry is shared and the
    // row must own its Values; Arc-sharing the fields would change this struct's serde
    // persistence shape (it is the durable redb row), so it stays as-is deliberately.
    pub fn apply(&self, row: &mut serde_json::Value) {
        if let Some(roles) = &self.roles {
            row["Role"] = roles.clone();
        }
        if let Some(extras) = &self.extras {
            row["Extras"] = extras.clone();
        }
        merge_tmdb_rating(row, self.score);
    }

    /// Whether this row answers a detail open without another TMDB fetch: the related shelf
    /// and the raw videos are kept, the vote was asked for at least once (see
    /// `score_fetched` for why a voteless answer still counts as complete), and the cast
    /// was kept at the wide cap (see `cast_wide`).
    pub fn is_complete(&self) -> bool {
        self.related.is_some() && self.videos.is_some() && self.score_fetched && self.cast_wide
    }
}

/// Merge TMDB's audience vote into a row's `Rating[]` as
/// `{type:"audience", value:<vote_average>, image:"themoviedb://image.rating"}` — the shape the
/// shared converter already ranks and prints as a percentage — without clobbering the IMDb /
/// Rotten Tomatoes entries `preview_row` emitted. A missing or non-positive vote emits no
/// entry: PMS omits a score it does not have, and 0 means absent downstream.
///
/// When the row has no `Rating[]` yet, the flat critic/audience pair (the only scores such a
/// row carries) is promoted into entries first, so creating the array cannot silently drop
/// the flat IMDb audience score the converter would otherwise have read.
pub fn merge_tmdb_rating(row: &mut serde_json::Value, score: Option<f64>) {
    let Some(score) = score.filter(|score| score.is_finite() && *score > 0.0) else {
        return;
    };
    let entry = serde_json::json!({
        "type": "audience",
        "value": score,
        "image": "themoviedb://image.rating",
    });
    match row["Rating"].as_array_mut() {
        Some(ratings) => {
            if let Some(existing) = ratings
                .iter_mut()
                .find(|r| r["image"] == "themoviedb://image.rating")
            {
                existing["value"] = serde_json::json!(score);
            } else {
                ratings.push(entry);
            }
        }
        None => {
            let mut ratings = Vec::new();
            if let Some(value) = row["rating"].as_f64().filter(|v| *v > 0.0) {
                if let Some(image) = row["ratingImage"].as_str().filter(|i| !i.is_empty()) {
                    ratings.push(serde_json::json!({"type": "critic", "value": value, "image": image}));
                }
            }
            if let Some(value) = row["audienceRating"].as_f64().filter(|v| *v > 0.0) {
                let image = row["audienceRatingImage"]
                    .as_str()
                    .filter(|i| !i.is_empty())
                    .unwrap_or("imdb://image.rating");
                ratings.push(serde_json::json!({"type": "audience", "value": value, "image": image}));
            }
            ratings.push(entry);
            row["Rating"] = serde_json::Value::Array(ratings);
        }
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct EnrichRow {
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
    /// The injected store; `None` is memory-only.
    store: Option<Arc<plx_nuvio_store::Store>>,
    rows: Mutex<HashMap<(String, String), (i64, Arc<Enrichment>)>>,
    /// Bumped by `clear` whenever rows are purged en masse, as in
    /// `MetaCache`: a `get()` whose durable snapshot predates the bump must
    /// not republish it into RAM.
    generation: AtomicU64,
}

impl EnrichCache {
    pub fn open_with_store(store: Option<Arc<plx_nuvio_store::Store>>, dir: Option<&Path>) -> Arc<EnrichCache> {
        let now = now_secs();
        let mut rows: HashMap<(String, String), (i64, Arc<Enrichment>)> = HashMap::new();
        let stored = store.as_deref()
            .map(|s| s.list(plx_nuvio_store::Table::EnrichCache))
            .unwrap_or_default();
        if stored.is_empty() {
            // Legacy JSONL migration (one-time), as in MetaCache::open_with_store:
            // every live row is written enveloped; only the newest
            // [`ENRICH_ROWS`] are parsed into RAM.
            // Fold last-line-wins first, then write each distinct row once,
            // as in `MetaCache::open_with_store`.
            for row in crate::legacy::enrich_jsonl(dir) {
                if now.saturating_sub(row.at) >= ENRICH_TTL.as_secs() as i64 {
                    continue;
                }
                rows.insert((row.type_.clone(), row.id.clone()), (row.at, Arc::new(row.enrich)));
            }
            if let Some(store) = store.as_deref() {
                for ((type_, id), (at, enrich)) in &rows {
                    let row = EnrichRow { type_: type_.clone(), id: id.clone(), at: *at, enrich: (**enrich).clone() };
                    if let Ok(bytes) = serde_json::to_vec(&row) {
                        let _ = store.cache_put(
                            plx_nuvio_store::NuvioCache::Enrich,
                            &cache_key(type_, id),
                            ENRICH_TTL,
                            &bytes,
                        );
                    }
                }
            }
            let _ = trim_to_cap(&mut rows, ENRICH_ROWS);
        } else {
            // Stored path, as in MetaCache::open_with_store: probe heads to
            // expire and rank, fully parse only the newest [`ENRICH_ROWS`]
            // into RAM, and leave the rest in redb for read-through (the
            // store budget sheds them; an expired row never reopened must
            // not occupy it forever, hence the batched expiry deletion).
            let mut live: Vec<(i64, (String, String))> = Vec::new();
            let mut by_store_key: HashMap<String, ((String, String), bool)> = HashMap::new();
            let mut expired_keys: Vec<String> = Vec::new();
            for (key, bytes) in &stored {
                let Some((head, enveloped)) = decode_cached::<RowHead>(bytes) else { continue };
                // Store-key/head identity check and batched deletion, as in
                // `MetaCache::open_with_store`.
                let key_ident = key.split_once('\t').map(|(t, i)| (t, i));
                if key_ident != Some((head.type_.as_str(), head.id.as_str())) {
                    expired_keys.push(key.clone());
                    continue;
                }
                if now.saturating_sub(head.at) >= ENRICH_TTL.as_secs() as i64 {
                    expired_keys.push(key.clone());
                    continue;
                }
                let ident = (head.type_, head.id);
                live.push((head.at, ident.clone()));
                by_store_key.insert(key.clone(), (ident, enveloped));
            }
            remove_keys(store.as_deref(), plx_nuvio_store::Table::EnrichCache, &expired_keys);
            let selected = newest_idents(&live, ENRICH_ROWS);
            let mut corrupt_keys: Vec<String> = Vec::new();
            for (key, bytes) in &stored {
                let Some((ident, enveloped)) = by_store_key.get(key) else { continue };
                if !selected.contains(ident) && *enveloped {
                    continue;
                }
                let Some((row, _)) = decode_cached::<EnrichRow>(bytes) else {
                    corrupt_keys.push(key.clone());
                    continue;
                };
                if !enveloped {
                    // One-time envelope migration for plain-JSON rows.
                    if let (Some(store), Ok(out)) = (store.as_deref(), serde_json::to_vec(&row)) {
                        let _ = store.cache_put(
                            plx_nuvio_store::NuvioCache::Enrich,
                            key,
                            ENRICH_TTL,
                            &out,
                        );
                    }
                }
                if selected.contains(ident) {
                    rows.insert((row.type_, row.id), (row.at, Arc::new(row.enrich)));
                }
            }
            // Head-live but body-corrupt rows fully parsed here: delete
            // batched, as in `MetaCache::open_with_store`.
            remove_keys(store.as_deref(), plx_nuvio_store::Table::EnrichCache, &corrupt_keys);
        }
        Arc::new(EnrichCache { store, rows: Mutex::new(rows), generation: AtomicU64::new(0) })
    }

    /// The cached enrichment for a title: RAM first, then the durable row,
    /// republished into RAM on a hit — as in `MetaCache::get`. An expired
    /// durable row (by its own `at`) is deleted and reads as a miss.
    pub fn get(&self, type_: &str, id: &str) -> Option<Arc<Enrichment>> {
        let key = (type_.to_string(), id.to_string());
        {
            let mut rows = self.rows.lock().unwrap_or_else(|e| e.into_inner());
            match rows.get(&key) {
                Some((at, enrich)) if now_secs().saturating_sub(*at) < ENRICH_TTL.as_secs() as i64 => {
                    return Some(Arc::clone(enrich));
                }
                Some(_) => {
                    rows.remove(&key);
                }
                None => {}
            }
        }
        let store = self.store.as_deref()?;
        // Generation guard as in `MetaCache::get`: a `clear` landing during
        // the durable read must not see its snapshot republished.
        let generation = self.generation.load(Ordering::SeqCst);
        let store_key = cache_key(type_, id);
        let bytes = store.get(plx_nuvio_store::Table::EnrichCache, &store_key)?;
        let purged_mid_read = || self.generation.load(Ordering::SeqCst) != generation;
        let Some((row, _)) = decode_cached::<EnrichRow>(&bytes) else {
            if !purged_mid_read() && store.get(plx_nuvio_store::Table::EnrichCache, &store_key).as_deref() == Some(&bytes[..]) {
                let _ = store.remove(plx_nuvio_store::Table::EnrichCache, &store_key);
            }
            return None;
        };
        if row.type_ != type_ || row.id != id {
            return None;
        }
        if now_secs().saturating_sub(row.at) >= ENRICH_TTL.as_secs() as i64 {
            if !purged_mid_read() && store.get(plx_nuvio_store::Table::EnrichCache, &store_key).as_deref() == Some(&bytes[..]) {
                let _ = store.remove(plx_nuvio_store::Table::EnrichCache, &store_key);
            }
            return None;
        }
        let enrich = Arc::new(row.enrich);
        if purged_mid_read() {
            return Some(enrich);
        }
        let mut rows = self.rows.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((at, existing)) = rows.get(&key) {
            if now_secs().saturating_sub(*at) < ENRICH_TTL.as_secs() as i64 {
                return Some(Arc::clone(existing));
            }
        }
        if !rows.contains_key(&key) && rows.len() >= ENRICH_ROWS {
            let _ = evict_oldest_by_stamp(&mut rows, |(at, _)| *at);
        }
        rows.insert(key, (row.at, Arc::clone(&enrich)));
        Some(enrich)
    }

    /// The RAM-resident row for one TMDB id, whichever id form it was stored under
    /// (the canonical IMDb id, or a legacy `tmdb:<id>` key) — the in-memory half of
    /// canonical resolution. An IMDb-keyed row wins over a legacy twin. Durable-only
    /// rows evicted from RAM are found through the permanent reverse map instead
    /// (`shim_tmdb_ids`), so this scan never touches the store.
    pub fn find_by_tmdb_id(&self, type_: &str, tmdb_id: u64) -> Option<(String, Arc<Enrichment>)> {
        let rows = self.rows.lock().unwrap_or_else(|e| e.into_inner());
        let mut found: Option<(String, Arc<Enrichment>)> = None;
        for ((t, id), (at, enrich)) in rows.iter() {
            if t == type_ && enrich.tmdb_id == tmdb_id && now_secs().saturating_sub(*at) < ENRICH_TTL.as_secs() as i64 {
                let prefer = id.starts_with("tt");
                match &found {
                    Some((existing_id, _)) if !existing_id.starts_with("tt") && !prefer => {}
                    _ => found = Some((id.clone(), Arc::clone(enrich))),
                }
                if prefer {
                    break;
                }
            }
        }
        found
    }

    /// Drop one title's row from RAM and the durable store (the legacy-key cleanup
    /// when a canonical IMDb record supersedes a `tmdb:<id>`-keyed twin). The
    /// generation bump keeps an in-flight `get` that already read the durable bytes
    /// from republishing the removed row into RAM, as `clear` does.
    pub fn remove(&self, type_: &str, id: &str) {
        self.generation.fetch_add(1, Ordering::SeqCst);
        self.rows.lock().unwrap_or_else(|e| e.into_inner()).remove(&(type_.to_string(), id.to_string()));
        if let Some(store) = self.store.as_deref() {
            let _ = store.remove(plx_nuvio_store::Table::EnrichCache, &cache_key(type_, id));
        }
    }

    pub fn insert(self: &Arc<Self>, type_: &str, id: &str, enrich: Enrichment) {
        let at = now_secs();
        let key = (type_.to_string(), id.to_string());
        // Serialize the durable row by reference BEFORE wrapping: the former code cloned
        // the whole enrichment twice (once for the `Arc`, once for the row) although the
        // owned value is dead after this call. Borrowed serialization is byte-identical.
        #[derive(serde::Serialize)]
        struct EnrichRowRef<'a> {
            #[serde(rename = "type")]
            type_: &'a str,
            id: &'a str,
            at: i64,
            enrich: &'a Enrichment,
        }
        let bytes = serde_json::to_vec(&EnrichRowRef { type_, id, at, enrich: &enrich }).ok();
        {
            let mut rows = self.rows.lock().unwrap_or_else(|e| e.into_inner());
            if !rows.contains_key(&key) && rows.len() >= ENRICH_ROWS {
                let _ = evict_oldest_by_stamp(&mut rows, |(at, _)| *at);
            }
            rows.insert(key, (at, Arc::new(enrich)));
        }
        if let (Some(store), Some(bytes)) = (self.store.as_deref(), bytes) {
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

    /// Append recommendation pages the Related shelf fetched to top a
    /// franchise-short shelf up to ten (see `related_hub`), so the next open
    /// builds the shelf from disk again instead of paying the extra pages on
    /// every visit. Ids already kept are not duplicated, and a call that
    /// appends nothing writes nothing. Only the cached related path persists
    /// this way — the fresh path runs before any row exists to append to.
    ///
    /// Accepted race: a concurrent `enrich_row` insert carrying a page-1-only
    /// related list can land after this append and overwrite it (the same
    /// clone-insert window `remember_collection` already lives with). That
    /// costs one re-top-up on a later open; no wrong shelf is ever served
    /// from it, because the cached path re-derives survivors on every read.
    pub fn remember_related_movies(
        self: &Arc<Self>,
        type_: &str,
        id: &str,
        extra: &[plx_stremio::addons_tmdb::TmdbMovie],
    ) {
        let Some(current) = self.get(type_, id) else { return };
        if !matches!(&current.related, Some(RelatedSource::Movies(_))) {
            return;
        }
        let mut updated = (*current).clone();
        let mut appended = false;
        if let Some(RelatedSource::Movies(list)) = updated.related.as_mut() {
            for movie in extra {
                if !list.iter().any(|kept| kept.id == movie.id) {
                    list.push(movie.clone());
                    appended = true;
                }
            }
        }
        if appended {
            self.insert(type_, id, updated);
        }
    }

    /// Forget everything — the addon set changed, so a type and id may now name other content.
    pub fn clear(self: &Arc<Self>) {
        // Bump first, as in `MetaCache::clear`: no in-flight read-through
        // may republish a row this clear is wiping.
        self.generation.fetch_add(1, Ordering::SeqCst);
        self.rows.lock().unwrap_or_else(|e| e.into_inner()).clear();
        if let Some(store) = self.store.as_deref() {
            let _ = plx_nuvio_store::clear_table_in(store, plx_nuvio_store::Table::EnrichCache);
        }
    }

}

/// Each test gets its own temp store and passes it in: no process-wide install, so a
/// test's rows can never answer another test's cache. Shared by the `shim_store`,
/// `shim_facts` and `shim_on_deck` tests so there is one temp-store helper, not one per file.
#[cfg(test)]
pub(crate) fn test_store() -> Arc<plx_nuvio_store::Store> {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("nuvio-shim-test-store-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    plx_nuvio_store::Store::open_at(&dir.join("t.redb")).unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;
    static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());
    fn serial() -> std::sync::MutexGuard<'static, ()> {
        SERIAL.lock().unwrap_or_else(|e| e.into_inner())
    }
    use std::path::PathBuf;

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
        let store = test_store();
        let _ = plx_nuvio_store::clear_table_in(&store, plx_nuvio_store::Table::MetaCache);
        let dir = meta_scratch("restart");
        let cache = MetaCache::open_with_store(Some(store.clone()), Some(&dir));
        cache.insert("movie", "tt1", Arc::new(meta("tt1", "Kept")));
        drop(cache);
        let reopened = MetaCache::open_with_store(Some(store.clone()), Some(&dir));
        let got = reopened.get("movie", "tt1").expect("the row survived the restart");
        assert_eq!(got.name, "Kept");
    }

    #[test]
    fn meta_rows_get_a_ttl_envelope_and_expired_ones_leave_the_store() {
        let _serial = serial();
        let store = test_store();
        let _ = plx_nuvio_store::clear_table_in(&store, plx_nuvio_store::Table::MetaCache);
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
        let cache = MetaCache::open_with_store(Some(store.clone()), None);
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
        let reopened = MetaCache::open_with_store(Some(store.clone()), None);
        assert_eq!(reopened.get("movie", "tt-live").unwrap().name, "Live", "the enveloped row reloads");
    }

    #[test]
    fn both_row_formats_load_and_expired_rows_of_either_format_leave_the_store() {
        let _serial = serial();
        let store = test_store();
        let _ = plx_nuvio_store::clear_table_in(&store, plx_nuvio_store::Table::MetaCache);
        let row = |id: &str, at: i64, name: &str| MetaRow {
            type_: "movie".into(), id: id.into(), at, meta: meta(id, name),
        };
        let old = now_secs() - META_TTL_MOVIE.as_secs() as i64 - 3600;
        // Raw pre-envelope rows, live and expired.
        for r in [row("tt-raw", now_secs(), "Raw"), row("tt-raw-old", old, "Raw Old")] {
            store.put(plx_nuvio_store::Table::MetaCache, &cache_key(&r.type_, &r.id), &serde_json::to_vec(&r).unwrap()).unwrap();
        }
        // Enveloped rows (the store's own cache_put), live and expired by `at`.
        for r in [row("tt-env", now_secs(), "Env"), row("tt-env-old", old, "Env Old")] {
            store.cache_put(plx_nuvio_store::NuvioCache::Meta, &cache_key(&r.type_, &r.id), META_TTL_MOVIE, &serde_json::to_vec(&r).unwrap()).unwrap();
        }
        let cache = MetaCache::open_with_store(Some(store.clone()), None);
        assert_eq!(cache.get("movie", "tt-raw").unwrap().name, "Raw");
        assert_eq!(cache.get("movie", "tt-env").unwrap().name, "Env");
        assert!(cache.get("movie", "tt-raw-old").is_none());
        assert!(cache.get("movie", "tt-env-old").is_none());
        for id in ["tt-raw-old", "tt-env-old"] {
            assert!(store.get(plx_nuvio_store::Table::MetaCache, &cache_key("movie", id)).is_none(),
                "{id} expired in either format must leave the store");
        }
        // The raw live row gained its envelope; the enveloped one kept it.
        for id in ["tt-raw", "tt-env"] {
            let wrapped = store.get(plx_nuvio_store::Table::MetaCache, &cache_key("movie", id)).unwrap();
            assert_eq!(wrapped.get(8), Some(&b'{'), "{id} is enveloped after open");
        }

        // Same two formats through the enrichment cache's decode path.
        let _ = plx_nuvio_store::clear_table_in(&store, plx_nuvio_store::Table::EnrichCache);
        let erow = |id: &str, at: i64| EnrichRow {
            type_: "movie".into(), id: id.into(), at, enrich: enrich(id),
        };
        let eold = now_secs() - ENRICH_TTL.as_secs() as i64 - 3600;
        let raw = erow("tt-eraw", now_secs());
        store.put(plx_nuvio_store::Table::EnrichCache, &cache_key(&raw.type_, &raw.id), &serde_json::to_vec(&raw).unwrap()).unwrap();
        let env_old = erow("tt-eenv-old", eold);
        store.cache_put(plx_nuvio_store::NuvioCache::Enrich, &cache_key(&env_old.type_, &env_old.id), ENRICH_TTL, &serde_json::to_vec(&env_old).unwrap()).unwrap();
        let cache = EnrichCache::open_with_store(Some(store.clone()), None);
        assert!(cache.get("movie", "tt-eraw").is_some());
        assert!(cache.get("movie", "tt-eenv-old").is_none());
        assert!(store.get(plx_nuvio_store::Table::EnrichCache, &cache_key("movie", "tt-eenv-old")).is_none());
    }

    /// **The RAM cap survives a restart; retention does not stop at it.**
    /// Opening loads only the newest [`META_ROWS`] into memory, but rows past
    /// the cap keep their redb row (raw seeded rows gain their envelope too)
    /// and `get()` reads them back through, republishing them into RAM.
    /// The disk policy is the store's 50 MiB budget shedding, not this cap.
    #[test]
    fn meta_rows_past_the_cap_leave_memory_at_open_but_read_through_from_the_store() {
        let _serial = serial();
        let store = test_store();
        let _ = plx_nuvio_store::clear_table_in(&store, plx_nuvio_store::Table::MetaCache);
        let total = META_ROWS + 3;
        let now = now_secs();
        let seeded: Vec<(String, Vec<u8>)> = (0..total)
            .map(|i| {
                let id = format!("tt-trim-{i:04}");
                let row = MetaRow {
                    type_: "movie".into(),
                    id: id.clone(),
                    at: now - (total as i64 - i as i64),
                    meta: meta(&id, "Trim"),
                };
                (cache_key("movie", &id), serde_json::to_vec(&row).unwrap())
            })
            .collect();
        store.put_many(plx_nuvio_store::Table::MetaCache, &seeded, &[]).unwrap();
        // A facts stamp for the oldest row: residency past the cap must not
        // decide throttling, so it survives the open below.
        store.cache_put(
            plx_nuvio_store::NuvioCache::Meta,
            &facts_stamp_key("movie", "tt-trim-0000"),
            Duration::from_secs(FACTS_RETRY_SECS as u64),
            &serde_json::to_vec(&FactsStampRow { at: now }).unwrap(),
        ).unwrap();

        let cache = MetaCache::open_with_store(Some(store.clone()), None);
        assert_eq!(
            cache.rows.lock().unwrap_or_else(|e| e.into_inner()).len(),
            META_ROWS,
            "only the newest rows are parsed into RAM at open"
        );
        {
            // Membership BEFORE any get(): newest-first selection is pinned
            // here, not by get() (which succeeds via read-through either way).
            let rows = cache.rows.lock().unwrap_or_else(|e| e.into_inner());
            for i in 0..3 {
                let id = format!("tt-trim-{i:04}");
                assert!(!rows.contains_key(&("movie".to_string(), id.clone())), "{id} is past the cap, out of RAM at open");
            }
            assert!(
                rows.contains_key(&("movie".to_string(), "tt-trim-0003".to_string())),
                "the boundary row (newest cap-th) is in RAM at open"
            );
        }
        assert!(cache.facts_recently_tried("movie", "tt-trim-0000"), "the oldest row's stamp survives open");
        assert_eq!(
            store.list(plx_nuvio_store::Table::MetaCache).len(),
            total + 1,
            "rows past the cap (plus the stamp) stay in the store for read-through"
        );
        let oldest_wrapped = store.get(plx_nuvio_store::Table::MetaCache, &cache_key("movie", "tt-trim-0000")).unwrap();
        assert_eq!(oldest_wrapped.get(8), Some(&b'{'), "a past-cap raw row still gains its envelope at open");
        for i in 0..3 {
            let id = format!("tt-trim-{i:04}");
            assert_eq!(
                cache.get("movie", &id).map(|m| m.name.clone()),
                Some("Trim".to_string()),
                "{id} is past the RAM cap but reads through from the store"
            );
            assert!(
                cache.rows.lock().unwrap_or_else(|e| e.into_inner())
                    .contains_key(&( "movie".to_string(), id.clone())),
                "{id} is republished into RAM by the read-through hit"
            );
            assert_eq!(
                cache.rows.lock().unwrap_or_else(|e| e.into_inner()).len(),
                META_ROWS,
                "republishing evicts the oldest RAM row; the cap holds"
            );
        }
        let newest = format!("tt-trim-{:04}", total - 1);
        assert!(cache.get("movie", &newest).is_some(), "the newest row is in RAM from open");
        drop(cache);

        let reopened = MetaCache::open_with_store(Some(store.clone()), None);
        assert_eq!(
            reopened.rows.lock().unwrap_or_else(|e| e.into_inner()).len(),
            META_ROWS,
            "a second open still parses only the cap into RAM"
        );
        assert!(reopened.get("movie", "tt-trim-0000").is_some(), "the oldest row still reads through after a restart");
    }

    /// A durable row that lands behind the cache's back (or outlives its RAM
    /// entry) is served read-through while live, and deleted — not served —
    /// once the row's own `at` clock passes its TTL, envelope notwithstanding.
    #[test]
    fn an_expired_durable_meta_row_reads_as_a_miss_and_is_deleted() {
        let _serial = serial();
        let store = test_store();
        let _ = plx_nuvio_store::clear_table_in(&store, plx_nuvio_store::Table::MetaCache);
        let cache = MetaCache::open_with_store(Some(store.clone()), None);
        let stale = MetaRow {
            type_: "movie".into(),
            id: "tt-stale-durable".into(),
            at: now_secs() - META_TTL_MOVIE.as_secs() as i64 - 3600,
            meta: meta("tt-stale-durable", "Stale"),
        };
        store.cache_put(
            plx_nuvio_store::NuvioCache::Meta,
            &cache_key("movie", "tt-stale-durable"),
            META_TTL_MOVIE,
            &serde_json::to_vec(&stale).unwrap(),
        ).unwrap();
        assert!(cache.get("movie", "tt-stale-durable").is_none(), "past its movie month, envelope aside");
        assert!(
            store.get(plx_nuvio_store::Table::MetaCache, &cache_key("movie", "tt-stale-durable")).is_none(),
            "the expired durable row is deleted on read-through"
        );
    }

    /// `retain_providers` must purge durable-only rows too: a meta past the
    /// RAM cap whose provider left cannot be allowed to read back through.
    #[test]
    fn retain_providers_purges_durable_only_rows_whose_provider_left() {
        let _serial = serial();
        let store = test_store();
        let _ = plx_nuvio_store::clear_table_in(&store, plx_nuvio_store::Table::MetaCache);
        let cache = MetaCache::open_with_store(Some(store.clone()), None);
        let mut kept = meta("tt-kept-provider", "Kept");
        kept.provider = Some("keep://a".into());
        cache.insert("movie", "tt-kept-provider", Arc::new(kept));
        let mut gone = meta("tt-gone-provider", "Gone");
        gone.provider = Some("gone://b".into());
        let gone_row = MetaRow {
            type_: "movie".into(),
            id: "tt-gone-provider".into(),
            at: now_secs(),
            meta: gone,
        };
        store.cache_put(
            plx_nuvio_store::NuvioCache::Meta,
            &cache_key("movie", "tt-gone-provider"),
            META_TTL_MOVIE,
            &serde_json::to_vec(&gone_row).unwrap(),
        ).unwrap();
        // The gone row is durable-ONLY in this cache (seeded behind its back).
        // Do not get() it here: that would republish it into RAM and the
        // retain below would pass via the RAM scan alone, leaving the
        // durable scan unpinned.
        assert!(
            !cache.rows.lock().unwrap_or_else(|e| e.into_inner())
                .contains_key(&("movie".to_string(), "tt-gone-provider".to_string())),
            "the gone row starts durable-only"
        );

        let keep: HashSet<String> = ["keep://a".to_string()].into_iter().collect();
        let dropped = cache.retain_providers(&keep);
        assert_eq!(dropped, 1, "only the gone provider's row went");
        assert!(cache.get("movie", "tt-gone-provider").is_none(), "and it cannot read back through");
        assert!(
            store.get(plx_nuvio_store::Table::MetaCache, &cache_key("movie", "tt-gone-provider")).is_none(),
            "its durable row is deleted, not just its RAM entry"
        );
        assert!(cache.get("movie", "tt-kept-provider").is_some(), "the kept provider's row survives");
    }

    /// The enrichment mirror of the expired-durable pin: an expired row
    /// seeded behind the cache's back reads as a miss and is deleted.
    #[test]
    fn an_expired_durable_enrich_row_reads_as_a_miss_and_is_deleted() {
        let _serial = serial();
        let store = test_store();
        let _ = plx_nuvio_store::clear_table_in(&store, plx_nuvio_store::Table::EnrichCache);
        let cache = EnrichCache::open_with_store(Some(store.clone()), None);
        let stale = EnrichRow {
            type_: "movie".into(),
            id: "tt-stale-enrich".into(),
            at: now_secs() - ENRICH_TTL.as_secs() as i64 - 3600,
            enrich: enrich("tt-stale-enrich"),
        };
        store.cache_put(
            plx_nuvio_store::NuvioCache::Enrich,
            &cache_key("movie", "tt-stale-enrich"),
            ENRICH_TTL,
            &serde_json::to_vec(&stale).unwrap(),
        ).unwrap();
        assert!(cache.get("movie", "tt-stale-enrich").is_none(), "past its month, envelope aside");
        assert!(
            store.get(plx_nuvio_store::Table::EnrichCache, &cache_key("movie", "tt-stale-enrich")).is_none(),
            "the expired durable row is deleted on read-through"
        );
    }

    /// Boot selection breaks equal-`at` ties on the ident, exactly as the
    /// legacy `trim_to_cap` eviction does: smallest idents leave RAM first.
    #[test]
    fn meta_boot_selection_breaks_equal_at_ties_on_the_ident() {
        let _serial = serial();
        let store = test_store();
        let _ = plx_nuvio_store::clear_table_in(&store, plx_nuvio_store::Table::MetaCache);
        let total = META_ROWS + 2;
        let at = now_secs();
        let seeded: Vec<(String, Vec<u8>)> = (0..total)
            .map(|i| {
                let id = format!("tt-tie-{i:04}");
                let row = MetaRow {
                    type_: "movie".into(),
                    id: id.clone(),
                    at,
                    meta: meta(&id, "Tie"),
                };
                (cache_key("movie", &id), serde_json::to_vec(&row).unwrap())
            })
            .collect();
        store.put_many(plx_nuvio_store::Table::MetaCache, &seeded, &[]).unwrap();

        let cache = MetaCache::open_with_store(Some(store.clone()), None);
        let rows = cache.rows.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(rows.len(), META_ROWS);
        for i in 0..2 {
            let id = format!("tt-tie-{i:04}");
            assert!(!rows.contains_key(&("movie".to_string(), id.clone())), "{id} (smallest ident) leaves RAM first");
        }
        assert!(
            rows.contains_key(&("movie".to_string(), "tt-tie-0002".to_string())),
            "the boundary ident is kept"
        );
        drop(rows);
        assert!(cache.get("movie", "tt-tie-0000").is_some(), "the tied-out row still reads through");
    }

    /// A legacy-log migration into a real store past the cap: every live line
    /// lands in redb once (folded), only the newest cap are parsed into RAM,
    /// and the oldest reads back through.
    #[test]
    fn a_legacy_meta_log_past_the_cap_migrates_all_live_rows_to_the_store() {
        let _serial = serial();
        let store = test_store();
        let _ = plx_nuvio_store::clear_table_in(&store, plx_nuvio_store::Table::MetaCache);
        let dir = meta_scratch("trim-store");
        let total = META_ROWS + 2;
        let now = now_secs();
        let text = (0..total)
            .map(|i| {
                let id = format!("tt-sctrim-{i:04}");
                serde_json::to_string(&MetaRow {
                    type_: "movie".into(),
                    id: id.clone(),
                    at: now - (total as i64 - i as i64),
                    meta: meta(&id, "Trim"),
                })
                .unwrap()
            })
            .collect::<Vec<_>>()
            .join("\n");
        std::fs::write(dir.join("meta-cache.jsonl"), text).unwrap();

        let cache = MetaCache::open_with_store(Some(store.clone()), Some(&dir));
        assert_eq!(
            cache.rows.lock().unwrap_or_else(|e| e.into_inner()).len(),
            META_ROWS,
            "only the newest rows are in RAM"
        );
        assert_eq!(
            store.list(plx_nuvio_store::Table::MetaCache).len(),
            total,
            "every live legacy row migrated to the store"
        );
        assert!(
            !cache.rows.lock().unwrap_or_else(|e| e.into_inner())
                .contains_key(&("movie".to_string(), "tt-sctrim-0000".to_string())),
            "the oldest legacy row is durable-only at open"
        );
        assert!(cache.get("movie", "tt-sctrim-0000").is_some(), "and reads through");
    }

    /// Memory-only open (no injected store) trims the in-memory cap the same
    /// way, from the legacy log; there is simply no durable row to delete.
    #[test]
    fn a_memory_only_meta_cache_trims_to_the_cap_at_open() {
        let _serial = serial();
        let dir = meta_scratch("trim-memory");
        let total = META_ROWS + 1;
        let now = now_secs();
        let text = (0..total)
            .map(|i| {
                let id = format!("tt-mtrim-{i:04}");
                serde_json::to_string(&MetaRow {
                    type_: "movie".into(),
                    id: id.clone(),
                    at: now - (total as i64 - i as i64),
                    meta: meta(&id, "Trim"),
                })
                .unwrap()
            })
            .collect::<Vec<_>>()
            .join("\n");
        std::fs::write(dir.join("meta-cache.jsonl"), text).unwrap();
        let cache = MetaCache::open_with_store(None, Some(&dir));
        assert_eq!(cache.rows.lock().unwrap_or_else(|e| e.into_inner()).len(), META_ROWS);
        assert!(cache.get("movie", "tt-mtrim-0000").is_none(), "the oldest row is trimmed");
        assert!(
            cache.get("movie", &format!("tt-mtrim-{:04}", total - 1)).is_some(),
            "the newest row survives"
        );
    }

    /// The enrichment counterpart of the meta pin: past [`ENRICH_ROWS`] the
    /// oldest rows leave RAM at open but stay in the store, readable through.
    #[test]
    fn enrich_rows_past_the_cap_leave_memory_at_open_but_read_through_from_the_store() {
        let _serial = serial();
        let store = test_store();
        let _ = plx_nuvio_store::clear_table_in(&store, plx_nuvio_store::Table::EnrichCache);
        let total = ENRICH_ROWS + 3;
        let now = now_secs();
        let seeded: Vec<(String, Vec<u8>)> = (0..total)
            .map(|i| {
                let id = format!("tt-etrim-{i:04}");
                let row = EnrichRow {
                    type_: "movie".into(),
                    id: id.clone(),
                    at: now - (total as i64 - i as i64),
                    enrich: enrich(&id),
                };
                (cache_key("movie", &id), serde_json::to_vec(&row).unwrap())
            })
            .collect();
        store.put_many(plx_nuvio_store::Table::EnrichCache, &seeded, &[]).unwrap();

        let cache = EnrichCache::open_with_store(Some(store.clone()), None);
        assert_eq!(
            cache.rows.lock().unwrap_or_else(|e| e.into_inner()).len(),
            ENRICH_ROWS,
            "only the newest rows are parsed into RAM at open"
        );
        {
            // Membership BEFORE any get(), pinning newest-first selection.
            let rows = cache.rows.lock().unwrap_or_else(|e| e.into_inner());
            for i in 0..3 {
                let id = format!("tt-etrim-{i:04}");
                assert!(!rows.contains_key(&("movie".to_string(), id.clone())), "{id} is past the cap, out of RAM at open");
            }
            assert!(
                rows.contains_key(&("movie".to_string(), "tt-etrim-0003".to_string())),
                "the boundary row is in RAM at open"
            );
        }
        assert_eq!(
            store.list(plx_nuvio_store::Table::EnrichCache).len(),
            total,
            "rows past the cap stay in the store for read-through"
        );
        let oldest_wrapped = store.get(plx_nuvio_store::Table::EnrichCache, &cache_key("movie", "tt-etrim-0000")).unwrap();
        assert_eq!(oldest_wrapped.get(8), Some(&b'{'), "a past-cap raw row still gains its envelope at open");
        for i in 0..3 {
            let id = format!("tt-etrim-{i:04}");
            assert!(cache.get("movie", &id).is_some(), "{id} reads through from the store");
            assert!(
                cache.rows.lock().unwrap_or_else(|e| e.into_inner())
                    .contains_key(&("movie".to_string(), id.clone())),
                "{id} is republished into RAM by the read-through hit"
            );
        }
        let newest = format!("tt-etrim-{:04}", total - 1);
        assert!(cache.get("movie", &newest).is_some(), "the newest row is in RAM from open");
        drop(cache);

        let reopened = EnrichCache::open_with_store(Some(store.clone()), None);
        assert_eq!(
            reopened.rows.lock().unwrap_or_else(|e| e.into_inner()).len(),
            ENRICH_ROWS,
            "a second open still parses only the cap into RAM"
        );
        assert!(reopened.get("movie", "tt-etrim-0000").is_some(), "the oldest row still reads through");
    }

    /// A series row is *kept* for the month but its episode list is owed a
    /// revalidation on open once past the refresh window; a movie's meta
    /// never changes, so it is simply kept for the month and never due.
    #[test]
    fn a_series_meta_refreshes_its_episodes_after_hours_but_is_kept_for_a_month() {
        let _serial = serial();
        let store = test_store();
        let _ = plx_nuvio_store::clear_table_in(&store, plx_nuvio_store::Table::MetaCache);
        let dir = meta_scratch("expiry");
        let refresh_ago = META_SERIES_REFRESH_AFTER.as_secs() as i64 + 3600;
        let months_ago = META_TTL_MOVIE.as_secs() as i64 + 3600;
        let row = |type_: &str, id: &str, name: &str, at: i64| MetaRow {
            type_: type_.into(),
            id: id.into(),
            at,
            meta: plx_stremio::model::Meta { type_: type_.into(), ..meta(id, name) },
        };
        let text = [
            row("series", "tt1", "Ancient Show", now_secs() - months_ago),
            row("series", "tt6", "Stale Show", now_secs() - refresh_ago),
            row("movie", "tt2", "Old Movie", now_secs() - refresh_ago),
            row("movie", "tt3", "Ancient Movie", now_secs() - months_ago),
            row("series", "tt4", "Fresh Show", now_secs()),
        ]
        .iter()
        .map(|row| serde_json::to_string(row).unwrap())
        .chain(std::iter::once("{\"type\":\"movie\",\"id\":\"tt5\",\"at\":0".into()))
        .collect::<Vec<_>>()
        .join("\n");
        std::fs::write(dir.join("meta-cache.jsonl"), text).unwrap();
        let cache = MetaCache::open_with_store(Some(store.clone()), Some(&dir));
        assert!(cache.get("series", "tt1").is_none(), "a series past its hard month is gone");
        assert_eq!(cache.get("series", "tt6").unwrap().name, "Stale Show", "past the refresh window the row stays as fallback");
        assert!(cache.series_refresh_due("series", "tt6"), "and an open owes it an episode revalidate");
        assert_eq!(cache.get("movie", "tt2").unwrap().name, "Old Movie", "a movie keeps for a month");
        assert!(!cache.series_refresh_due("movie", "tt2"), "movies never revalidate");
        assert!(cache.get("movie", "tt3").is_none(), "a movie past its month");
        assert_eq!(cache.get("series", "tt4").unwrap().name, "Fresh Show");
        assert!(!cache.series_refresh_due("series", "tt4"), "a fresh series is not due");
    }

    #[test]
    fn clearing_the_cache_forgets_the_file_too() {
        let _serial = serial();
        let store = test_store();
        let _ = plx_nuvio_store::clear_table_in(&store, plx_nuvio_store::Table::MetaCache);
        let dir = meta_scratch("clear");
        let cache = MetaCache::open_with_store(Some(store.clone()), Some(&dir));
        cache.insert("movie", "tt5", Arc::new(meta("tt5", "Gone")));
        cache.clear();
        assert!(cache.get("movie", "tt5").is_none());
        assert!(store.get(plx_nuvio_store::Table::MetaCache, &cache_key("movie", "tt5")).is_none(),
            "the redb row is gone with the memory");
    }

    fn row_at(cache: &MetaCache, type_: &str, id: &str) -> i64 {
        cache.rows.lock().unwrap_or_else(|e| e.into_inner())[&(type_.to_string(), id.to_string())].0
    }

    /// **A facts stamp is durable and touches nothing else.** Stamping a gain-nothing fill
    /// must not rewrite the meta row: its `at` (the 30-day clock), art and provider are
    /// exactly as inserted, in memory and after a reopen — only the stamp survives beside it.
    #[test]
    fn a_facts_stamp_survives_a_reopen_without_touching_the_meta_row() {
        let _serial = serial();
        let store = test_store();
        let _ = plx_nuvio_store::clear_table_in(&store, plx_nuvio_store::Table::MetaCache);
        let cache = MetaCache::open_with_store(Some(store.clone()), None);
        let mut m = meta("tt-stampkeep", "Kept");
        m.provider = Some("https://v3-cinemeta.strem.io".into());
        m.background = Some("https://images.metahub.space/background/medium/tt0068646/img".into());
        cache.insert("movie", "tt-stampkeep", Arc::new(m));
        let at_before = row_at(&cache, "movie", "tt-stampkeep");

        cache.stamp_facts_attempt("movie", "tt-stampkeep");
        let stamp = cache.facts_attempt_at("movie", "tt-stampkeep").expect("the stamp landed");
        assert_eq!(row_at(&cache, "movie", "tt-stampkeep"), at_before, "stamping kept the meta row's clock");
        drop(cache);

        let reopened = MetaCache::open_with_store(Some(store.clone()), None);
        assert_eq!(reopened.facts_attempt_at("movie", "tt-stampkeep"), Some(stamp), "the stamp survived the restart");
        assert!(reopened.facts_recently_tried("movie", "tt-stampkeep"));
        assert_eq!(row_at(&reopened, "movie", "tt-stampkeep"), at_before);
        let got = reopened.get("movie", "tt-stampkeep").expect("the meta row is unchanged");
        assert_eq!(got.provider.as_deref(), Some("https://v3-cinemeta.strem.io"));
        assert_eq!(got.background.as_deref(), Some("https://images.metahub.space/background/medium/tt0068646/img"));
    }

    /// **Rows written before facts stamps existed load as never attempted.** The stamp is a
    /// separate row beside the meta row, so an older row (plain JSON, exactly as the previous
    /// build wrote it) has no stamp beside it and the fill asks as it always did.
    #[test]
    fn a_meta_row_written_before_facts_stamps_loads_as_never_tried() {
        let _serial = serial();
        let store = test_store();
        let _ = plx_nuvio_store::clear_table_in(&store, plx_nuvio_store::Table::MetaCache);
        let row = MetaRow { type_: "movie".into(), id: "tt-oldrow".into(), at: now_secs(), meta: meta("tt-oldrow", "Old") };
        store.put(
            plx_nuvio_store::Table::MetaCache,
            &cache_key(&row.type_, &row.id),
            &serde_json::to_vec(&row).unwrap(),
        ).unwrap();
        let cache = MetaCache::open_with_store(Some(store.clone()), None);
        assert_eq!(cache.get("movie", "tt-oldrow").unwrap().name, "Old");
        assert_eq!(cache.facts_attempt_at("movie", "tt-oldrow"), None);
        assert!(!cache.facts_recently_tried("movie", "tt-oldrow"));
    }

    /// **Stamps prune by age, yield to a gain write, and clear with the cache.** Writing a
    /// fresh stamp drops every stamp older than the window (memory and store alike); a meta
    /// write for a stamped title clears its stamp; clearing the cache (an addon change)
    /// clears them all, so a new provider set is asked at once.
    #[test]
    fn facts_stamps_prune_yield_to_a_gain_and_clear_with_the_cache() {
        let _serial = serial();
        let store = test_store();
        let _ = plx_nuvio_store::clear_table_in(&store, plx_nuvio_store::Table::MetaCache);
        let cache = MetaCache::open_with_store(Some(store.clone()), None);

        cache.stamp_facts_attempt_at("movie", "tt-pruned", now_secs() - FACTS_RETRY_SECS - 3600);
        assert_eq!(cache.facts_attempt_at("movie", "tt-pruned").map(|at| at < now_secs()), Some(true));
        cache.stamp_facts_attempt("movie", "tt-fresh");
        assert_eq!(cache.facts_attempt_at("movie", "tt-pruned"), None, "the older stamp pruned on write");
        assert!(store.get(plx_nuvio_store::Table::MetaCache, &facts_stamp_key("movie", "tt-pruned")).is_none(),
            "its durable row went with it");
        assert!(!cache.facts_recently_tried("movie", "tt-pruned"));

        cache.insert("movie", "tt-fresh", Arc::new(meta("tt-fresh", "Gained")));
        assert_eq!(cache.facts_attempt_at("movie", "tt-fresh"), None, "a gain write clears the stamp");
        assert!(store.get(plx_nuvio_store::Table::MetaCache, &facts_stamp_key("movie", "tt-fresh")).is_none());

        cache.stamp_facts_attempt("movie", "tt-fresh");
        cache.stamp_facts_attempt("series", "tt-fresh-show");
        cache.clear();
        assert_eq!(cache.facts_attempt_at("movie", "tt-fresh"), None);
        assert_eq!(cache.facts_attempt_at("series", "tt-fresh-show"), None);
        assert!(store.get(plx_nuvio_store::Table::MetaCache, &facts_stamp_key("series", "tt-fresh-show")).is_none());
    }

    fn enrich(tag: &str) -> Enrichment {
        Enrichment {
            roles: Some(serde_json::json!([{"name": tag}])),
            extras: Some(serde_json::json!({"Video": [{"title": tag}]})),
            ..Default::default()
        }
    }

    /// A stored row from before the vote was kept has no `score`/`score_fetched` keys: it
    /// deserializes with neither, reads as incomplete (so the next detail open refreshes it
    /// once), and a fetched-without-vote row reads as complete.
    #[test]
    fn a_pre_vote_enrichment_row_deserializes_incomplete() {
        let legacy: Enrichment = serde_json::from_value(serde_json::json!({
            "tmdb_id": 157336,
            "related": {"Movies": []},
            "videos": {"results": []},
        })).unwrap();
        assert_eq!(legacy.score, None);
        assert!(!legacy.score_fetched);
        assert!(!legacy.is_complete(), "a pre-vote row refreshes once");
        let fetched: Enrichment = serde_json::from_value(serde_json::json!({
            "tmdb_id": 157336,
            "related": {"Movies": []},
            "videos": {"results": []},
            "score_fetched": true,
            "cast_wide": true,
        })).unwrap();
        assert!(fetched.is_complete(), "fetched-without-vote is complete, not a refetch loop");
        // A pre-wide-cast row (the same shape, minus `cast_wide`) is incomplete
        // the same way a pre-vote row is: it refreshes once and gains cast 11..20.
        let narrow: Enrichment = serde_json::from_value(serde_json::json!({
            "tmdb_id": 157336,
            "related": {"Movies": []},
            "videos": {"results": []},
            "score_fetched": true,
        })).unwrap();
        assert!(!narrow.cast_wide);
        assert!(!narrow.is_complete(), "a pre-wide-cast row refreshes once");
    }

    #[test]
    fn an_enrichment_is_there_after_a_restart() {
        let _serial = serial();
        let store = test_store();
        let _ = plx_nuvio_store::clear_table_in(&store, plx_nuvio_store::Table::EnrichCache);
        let dir = meta_scratch("enrich-restart");
        let cache = EnrichCache::open_with_store(Some(store.clone()), Some(&dir));
        cache.insert("movie", "tt1", enrich("Kept Actor"));
        drop(cache);
        let reopened = EnrichCache::open_with_store(Some(store.clone()), Some(&dir));
        let got = reopened.get("movie", "tt1").expect("the enrichment survived the restart");
        assert_eq!(got.roles.as_ref().unwrap()[0]["name"], "Kept Actor");
        assert_eq!(got.extras.as_ref().unwrap()["Video"][0]["title"], "Kept Actor");
    }

    #[test]
    fn an_enrichment_expires_after_its_month() {
        let _serial = serial();
        let store = test_store();
        let _ = plx_nuvio_store::clear_table_in(&store, plx_nuvio_store::Table::EnrichCache);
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
        let cache = EnrichCache::open_with_store(Some(store.clone()), Some(&dir));
        assert!(cache.get("movie", "tt1").is_none(), "past the month");
        assert!(cache.get("movie", "tt2").is_some(), "within it");
    }

    #[test]
    fn enrich_rows_get_a_ttl_envelope_and_expired_ones_leave_the_store() {
        let _serial = serial();
        let store = test_store();
        let _ = plx_nuvio_store::clear_table_in(&store, plx_nuvio_store::Table::EnrichCache);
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
        let cache = EnrichCache::open_with_store(Some(store.clone()), None);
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
        let store = test_store();
        let _ = plx_nuvio_store::clear_table_in(&store, plx_nuvio_store::Table::Keys);
        let dir = std::env::temp_dir().join(format!("pmsshim-keys-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let a = Ident::Title { type_: "movie".into(), id: "tt1".into() };
        let b = Ident::Episode { series: "tt2".into(), video: "tt2:1:3".into() };
        let (ka, kb) = {
            let k = Keys::open_with_store(Some(store.clone()), Some(&dir));
            (k.key_of(&a), k.key_of(&b))
        };
        assert_eq!(ka, RatingKey(FIRST_KEY));
        let k = Keys::open_with_store(Some(store.clone()), Some(&dir));
        assert_eq!(k.key_of(&b), kb);
        assert_eq!(k.ident(ka), Some(a));
        assert_eq!(k.key_of(&Ident::Season { series: "tt2".into(), n: 1 }), RatingKey(FIRST_KEY + 2));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn legacy_whole_table_keys_migrate_forward_without_changing_assignments() {
        let _serial = serial();
        let store = test_store();
        let _ = plx_nuvio_store::clear_table_in(&store, plx_nuvio_store::Table::Keys);
        // The old on-disk format, exactly as the previous build wrote it: one
        // `ids` row holding a JSON array of encoded idents in slot order,
        // including one undecodable line whose slot must survive.
        let legacy: Vec<String> = [
            "t\tmovie\ttt1".to_string(),
            "s\ttt2\t1".to_string(),
            "e\ttt2\ttt2:1:3".to_string(),
            "not-an-ident".to_string(),
        ]
        .to_vec();
        store.put(
            plx_nuvio_store::Table::Keys,
            "ids",
            &serde_json::to_vec(&legacy).unwrap(),
        )
        .unwrap();
        let k = Keys::open_with_store(Some(store.clone()), None);
        let a = Ident::Title { type_: "movie".into(), id: "tt1".into() };
        let season = Ident::Season { series: "tt2".into(), n: 1 };
        let episode = Ident::Episode { series: "tt2".into(), video: "tt2:1:3".into() };
        assert_eq!(k.key_of(&a), RatingKey(FIRST_KEY));
        assert_eq!(k.key_of(&season), RatingKey(FIRST_KEY + 1));
        assert_eq!(k.key_of(&episode), RatingKey(FIRST_KEY + 2));
        assert_eq!(
            k.ident(RatingKey(FIRST_KEY + 3)),
            Some(placeholder(3)),
            "the undecodable slot keeps its number"
        );
        assert_eq!(
            k.key_of(&Ident::Title { type_: "movie".into(), id: "tt-new".into() }),
            RatingKey(FIRST_KEY + 4),
            "the next new key continues after the migrated slots"
        );
        // Migration consumed the legacy row into per-key rows.
        assert!(
            store.get(plx_nuvio_store::Table::Keys, "ids").is_none(),
            "the legacy whole-table row is gone after migration"
        );
        assert_eq!(
            store.get(plx_nuvio_store::Table::Keys, &key_row(0)).as_deref(),
            Some(b"t\tmovie\ttt1".as_slice()),
            "the migrated row carries the legacy line verbatim"
        );
        drop(k);
        let reopened = Keys::open_with_store(Some(store.clone()), None);
        assert_eq!(reopened.key_of(&a), RatingKey(FIRST_KEY));
        assert_eq!(reopened.key_of(&episode), RatingKey(FIRST_KEY + 2));
        assert_eq!(reopened.ident(RatingKey(FIRST_KEY + 3)), Some(placeholder(3)));
    }

    #[test]
    fn concurrent_key_of_claims_unique_sequential_keys_and_loses_nothing() {
        let _serial = serial();
        let store = test_store();
        let _ = plx_nuvio_store::clear_table_in(&store, plx_nuvio_store::Table::Keys);
        let keys = Arc::new(Keys::open_with_store(Some(store.clone()), None));
        const THREADS: i64 = 8;
        const PER_THREAD: i64 = 25;
        let shared = Ident::Title { type_: "movie".into(), id: "tt-shared".into() };
        let claimed: Vec<Vec<(Ident, RatingKey)>> = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..THREADS)
                .map(|t| {
                    let keys = Arc::clone(&keys);
                    let shared = shared.clone();
                    scope.spawn(move || {
                        let mut mine = Vec::new();
                        for i in 0..PER_THREAD {
                            let ident = Ident::Title {
                                type_: "movie".into(),
                                id: format!("tt{t}-{i}"),
                            };
                            let key = keys.key_of(&ident);
                            mine.push((ident, key));
                        }
                        // Every thread also claims the same ident: one key only.
                        mine.push((shared.clone(), keys.key_of(&shared)));
                        mine
                    })
                })
                .collect();
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });
        let mut all: Vec<(Ident, RatingKey)> = claimed.into_iter().flatten().collect();
        let total = THREADS * PER_THREAD + 1;
        let key_set: std::collections::HashSet<RatingKey> = all.iter().map(|(_, k)| *k).collect();
        assert_eq!(key_set.len() as i64, total, "every distinct ident got its own key");
        let expected: std::collections::HashSet<RatingKey> =
            (FIRST_KEY..FIRST_KEY + total).map(RatingKey).collect();
        assert_eq!(key_set, expected, "keys are exactly the sequential range");
        // The shared ident was claimed once per thread but assigned one key.
        let shared_keys: std::collections::HashSet<RatingKey> =
            all.iter().filter(|(ident, _)| *ident == shared).map(|(_, k)| *k).collect();
        assert_eq!(shared_keys.len(), 1);
        all.sort_by_key(|(_, k)| *k);
        all.dedup_by_key(|(ident, _)| ident.clone());
        // Every concurrent claim is intact in both directions of this
        // instance's table, and every claimed slot's durable row holds that
        // ident's encoding — no claim was lost between the threads. (A full
        // reopen-and-replay assertion would race the other shim tests that
        // share this process-wide test store and claim from their own `Keys`
        // snapshots; reopen stability itself is pinned by
        // `keys_persist_and_are_stable` and the migration test above.)
        for (ident, key) in &all {
            assert_eq!(keys.ident(*key), Some(ident.clone()));
            let row = key_row((key.0 - FIRST_KEY) as usize);
            assert_eq!(
                store.get(plx_nuvio_store::Table::Keys, &row).as_deref(),
                Some(ident.encode().as_bytes()),
                "durable row for {ident:?} (key {key}) was lost"
            );
        }
        assert_eq!(
            keys.key_of(&Ident::Title { type_: "movie".into(), id: "tt-after".into() }),
            RatingKey(FIRST_KEY + total),
            "no slot was lost or double-claimed across the threads"
        );
    }

    #[test]
    fn progress_past_ninety_percent_marks_watched() {
        let _serial = serial();
        let store = test_store();
        let _ = plx_nuvio_store::clear_table_in(&store, plx_nuvio_store::Table::Watch);
        let w = WatchState::open_with_store(Some(store.clone()), None);
        w.progress(RatingKey(5), 1000, 10_000, Some(serde_json::json!({"ratingKey": "5"})));
        assert_eq!(w.get(RatingKey(5)).offset_ms, 1000);
        assert_eq!(w.in_progress().len(), 1);
        w.progress(RatingKey(5), 9500, 10_000, None);
        assert_eq!(w.get(RatingKey(5)).view_count, 1);
        assert!(w.in_progress().is_empty());
    }

    #[test]
    fn get_many_matches_per_key_gets_and_matching_in_progress_filters() {
        let _serial = serial();
        let store = test_store();
        let _ = plx_nuvio_store::clear_table_in(&store, plx_nuvio_store::Table::Watch);
        let w = WatchState::open_with_store(Some(store.clone()), None);
        w.progress(RatingKey(5), 1000, 10_000, Some(serde_json::json!({"ratingKey": "5"})));
        w.progress(RatingKey(6), 2000, 10_000, Some(serde_json::json!({"ratingKey": "6"})));
        w.progress(RatingKey(7), 3000, 10_000, None);
        let many = w.get_many(&[RatingKey(5), RatingKey(6), RatingKey(99)]);
        for key in [RatingKey(5), RatingKey(6), RatingKey(99)] {
            let batched = many.get(&key).cloned().unwrap_or_default();
            let single = w.get(key);
            assert_eq!(
                (batched.offset_ms, batched.view_count, batched.last_viewed_at),
                (single.offset_ms, single.view_count, single.last_viewed_at),
                "key {key}"
            );
        }
        let keys: std::collections::HashSet<RatingKey> = [RatingKey(5), RatingKey(7)].into_iter().collect();
        let matching = w.in_progress_matching(&keys);
        let matched_keys: Vec<RatingKey> = matching.iter().map(|(k, _)| *k).collect();
        // 7 has no row snapshot, so `in_progress` drops it too; only 5 survives.
        assert_eq!(matched_keys, vec![RatingKey(5)]);
        let all: std::collections::HashSet<RatingKey> = [RatingKey(5), RatingKey(6), RatingKey(7)].into_iter().collect();
        let matching = w.in_progress_matching(&all);
        let expect: Vec<RatingKey> = w.in_progress().iter().map(|(k, _, _)| *k).collect();
        assert_eq!(matching.iter().map(|(k, _)| *k).collect::<Vec<_>>(), expect);
    }

    #[test]
    fn last_stream_survives_a_reopen_and_clears_with_the_resume_point() {
        let _serial = serial();
        let store = test_store();
        let _ = plx_nuvio_store::clear_table_in(&store, plx_nuvio_store::Table::Watch);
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
            let w = WatchState::open_with_store(Some(store.clone()), Some(&dir));
            w.progress(RatingKey(5), 1000, 10_000, None);
            w.set_last_stream(RatingKey(5), last.clone());
        }
        let reopened = WatchState::open_with_store(Some(store.clone()), Some(&dir));
        assert_eq!(reopened.last_stream(RatingKey(5)), Some(last));
        // Empty identity records nothing; a finished title clears its pick.
        reopened.set_last_stream(RatingKey(6), LastStream::default());
        assert_eq!(reopened.last_stream(RatingKey(6)), None);
        reopened.progress(RatingKey(5), 9500, 10_000, None);
        assert_eq!(reopened.last_stream(RatingKey(5)), None, "watched clears the source pick");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_profile_switch_does_not_share_one_persons_resume_with_another() {
        let _serial = serial();
        let store = test_store();
        let _ = plx_nuvio_store::clear_table_in(&store, plx_nuvio_store::Table::Watch);
        let w = WatchState::open_with_store(Some(store.clone()), None);
        w.progress(RatingKey(5), 1000, 10_000, None);
        w.set_profile(2);
        assert_eq!(w.get(RatingKey(5)).offset_ms, 0, "profile 2 must not inherit profile 1's position");
        w.progress(RatingKey(6), 2000, 10_000, None);
        w.set_profile(1);
        assert_eq!(w.get(RatingKey(5)).offset_ms, 1000, "profile 1's row comes back unchanged");
        assert_eq!(w.get(RatingKey(6)).offset_ms, 0);
    }

    #[test]
    fn merge_remote_takes_only_the_newer_side() {
        let _serial = serial();
        let store = test_store();
        let _ = plx_nuvio_store::clear_table_in(&store, plx_nuvio_store::Table::Watch);
        let w = WatchState::open_with_store(Some(store.clone()), None);
        w.progress(RatingKey(7), 1000, 10_000, None);
        let local_stamp = w.get(RatingKey(7)).last_viewed_at;
        // Older than the local report: ignored.
        assert!(!w.merge_remote(RatingKey(7), 4000, 10_000, local_stamp - 60, None));
        assert_eq!(w.get(RatingKey(7)).offset_ms, 1000);
        // Newer: lands, and its row snapshot becomes the Continue Watching row.
        assert!(w.merge_remote(RatingKey(7), 4000, 20_000, local_stamp + 60, Some(serde_json::json!({"ratingKey": "7"}))));
        let got = w.get(RatingKey(7));
        assert_eq!((got.offset_ms, got.duration_ms, got.last_viewed_at), (4000, 20_000, local_stamp + 60));
        assert_eq!(w.in_progress().len(), 1);
        // No resume point: nothing to merge.
        assert!(!w.merge_remote(RatingKey(7), 0, 20_000, local_stamp + 120, None));
        // A finished title keeps its view count but accepts a resume point.
        w.scrobble(RatingKey(8), true);
        assert!(w.merge_remote(RatingKey(8), 2000, 10_000, now_secs() + 60, None));
        assert_eq!((w.get(RatingKey(8)).view_count, w.get(RatingKey(8)).offset_ms), (1, 2000));
    }

    /// Regression: `progress(7, 40%)` is pushed to the account with the local stamp as its
    /// `last_watched`; a later manual mark-unwatched must supersede that push, so the pull of
    /// the pre-scrobble row at exactly that stamp cannot resurrect key 7 into Continue Watching.
    /// The tie is the point: merge ties go to the remote side, so the unwatched tombstone has
    /// to carry a stamp strictly newer than the push it supersedes, even in the same second.
    #[test]
    fn an_unwatched_tombstone_beats_the_pre_scrobble_push_at_the_same_stamp() {
        let _serial = serial();
        let store = test_store();
        let _ = plx_nuvio_store::clear_table_in(&store, plx_nuvio_store::Table::Watch);
        let w = WatchState::open_with_store(Some(store.clone()), None);
        w.progress(RatingKey(7), 4000, 10_000, Some(serde_json::json!({"ratingKey": "7"})));
        let push_stamp = w.get(RatingKey(7)).last_viewed_at;
        assert_eq!(w.in_progress().len(), 1);
        w.scrobble(RatingKey(7), false);
        let tombstone = w.get(RatingKey(7));
        assert_eq!((tombstone.offset_ms, tombstone.view_count), (0, 0));
        assert!(
            tombstone.last_viewed_at > push_stamp,
            "the unwatched tombstone must be strictly newer than the push it supersedes \
             (stamp {} vs push {})",
            tombstone.last_viewed_at,
            push_stamp
        );
        assert!(w.in_progress().is_empty());
        // The pre-scrobble push comes back at its own stamp: it must not re-enter.
        let _ = w.merge_remote(RatingKey(7), 4000, 10_000, push_stamp, None);
        assert_eq!(w.get(RatingKey(7)).offset_ms, 0, "the stale push must not resurrect the resume point");
        assert!(w.in_progress().is_empty(), "key 7 must stay out of Continue Watching");
    }

    /// Same tie, through the batch pull merge (`merge_remotes_and_bind`) the account pull uses.
    #[test]
    fn an_unwatched_tombstone_beats_the_pre_scrobble_push_in_the_batch_merge() {
        let _serial = serial();
        let store = test_store();
        let _ = plx_nuvio_store::clear_table_in(&store, plx_nuvio_store::Table::Watch);
        let w = WatchState::open_with_store(Some(store.clone()), None);
        w.progress(RatingKey(7), 4000, 10_000, Some(serde_json::json!({"ratingKey": "7"})));
        let push_stamp = w.get(RatingKey(7)).last_viewed_at;
        w.scrobble(RatingKey(7), false);
        let applied = w.merge_remotes_and_bind(&[RemoteWatchMerge {
            key: RatingKey(7),
            offset_ms: 4000,
            duration_ms: 10_000,
            last_viewed_at: push_stamp,
            row: None,
            content_id: "tt0133093".into(),
            video_id: "tt0133093".into(),
        }]);
        assert_eq!(applied, 0, "the pre-scrobble push loses to the tombstone");
        assert_eq!(w.get(RatingKey(7)).offset_ms, 0);
        assert!(w.in_progress().is_empty());
    }

    /// Control for the tombstone: a watched scrobble still stamps at once and a genuinely
    /// newer remote resume point still lands on the finished title, keeping its view count.
    #[test]
    fn a_watched_scrobble_keeps_existing_merge_semantics_for_newer_rows() {
        let _serial = serial();
        let store = test_store();
        let _ = plx_nuvio_store::clear_table_in(&store, plx_nuvio_store::Table::Watch);
        let w = WatchState::open_with_store(Some(store.clone()), None);
        w.progress(RatingKey(9), 4000, 10_000, Some(serde_json::json!({"ratingKey": "9"})));
        let push_stamp = w.get(RatingKey(9)).last_viewed_at;
        w.scrobble(RatingKey(9), true);
        assert_eq!((w.get(RatingKey(9)).view_count, w.get(RatingKey(9)).offset_ms), (1, 0));
        // The pre-scrobble push at its own stamp does not resurrect the finished title either:
        // the watched transition supersedes it exactly like the unwatched tombstone.
        let _ = w.merge_remote(RatingKey(9), 4000, 10_000, push_stamp, None);
        assert_eq!(w.get(RatingKey(9)).offset_ms, 0, "the watched transition beats its own pre-scrobble push");
        // But a newer remote row is a later viewing decision and still lands.
        assert!(w.merge_remote(RatingKey(9), 2000, 10_000, push_stamp + 3600, None));
        assert_eq!((w.get(RatingKey(9)).view_count, w.get(RatingKey(9)).offset_ms), (1, 2000));
    }

    /// Clock-skew resurrection (seen on device): an account stamp minted by a clock
    /// ahead of this TV's lands, the viewer then ends the resume point (unwatched,
    /// removal, watched, or a natural ≥90% finish), and the next pull presents the
    /// SAME pre-mark row. Every resume-ending transition floors its stamp above the
    /// highest account stamp ever pulled for the key, so the row loses however far
    /// ahead its clock was — `max(now, prev + 1)` on this TV's clock alone loses.
    #[test]
    fn a_resume_ending_mark_floors_above_ahead_clock_account_stamps() {
        let _serial = serial();
        let store = test_store();
        let _ = plx_nuvio_store::clear_table_in(&store, plx_nuvio_store::Table::Watch);
        let w = WatchState::open_with_store(Some(store.clone()), None);
        let profile = w.profile_index();
        let ahead = now_secs() + 10_000;
        let batch = |key: RatingKey, stamp: i64| {
            vec![RemoteWatchMerge {
                key,
                offset_ms: 5_000,
                duration_ms: 100_000,
                last_viewed_at: stamp,
                row: Some(serde_json::json!({"ratingKey": key.to_string()})),
                content_id: format!("tt-floor-{key}"),
                video_id: format!("tt-floor-{key}"),
            }]
        };
        // Mark-unwatched path.
        assert_eq!(w.merge_remotes_and_bind_for(profile, &batch(RatingKey(8801), ahead)), 1);
        w.scrobble(RatingKey(8801), false);
        assert!(
            w.get(RatingKey(8801)).last_viewed_at > ahead,
            "unwatched tombstone must clear the ahead-clock stamp"
        );
        assert_eq!(w.merge_remotes_and_bind_for(profile, &batch(RatingKey(8801), ahead)), 0,
            "the pre-mark row must not resurrect after mark-unwatched");
        assert_eq!(w.get(RatingKey(8801)).offset_ms, 0);
        // Remove-from-Continue-Watching path.
        assert_eq!(w.merge_remotes_and_bind_for(profile, &batch(RatingKey(8802), ahead)), 1);
        w.clear_progress(RatingKey(8802));
        assert!(w.get(RatingKey(8802)).last_viewed_at > ahead);
        assert_eq!(w.merge_remotes_and_bind_for(profile, &batch(RatingKey(8802), ahead)), 0,
            "the pre-removal row must not resurrect");
        assert_eq!(w.get(RatingKey(8802)).offset_ms, 0);
        // Mark-watched path.
        assert_eq!(w.merge_remotes_and_bind_for(profile, &batch(RatingKey(8803), ahead)), 1);
        w.scrobble(RatingKey(8803), true);
        assert!(w.get(RatingKey(8803)).last_viewed_at > ahead);
        assert_eq!(w.merge_remotes_and_bind_for(profile, &batch(RatingKey(8803), ahead)), 0,
            "the pre-mark resume row must not resurrect a watched title into CW");
        // Natural finish path (timeline progress crossing ≥90%).
        assert_eq!(w.merge_remotes_and_bind_for(profile, &batch(RatingKey(8804), ahead)), 1);
        w.progress(RatingKey(8804), 95_000, 100_000, None);
        assert_eq!(w.get(RatingKey(8804)).offset_ms, 0);
        assert!(w.get(RatingKey(8804)).last_viewed_at > ahead,
            "the finish stamp must clear the ahead-clock stamp");
        assert_eq!(w.merge_remotes_and_bind_for(profile, &batch(RatingKey(8804), ahead)), 0);
    }

    /// A stamp the pull loop noted without merging (its cheap gate rejected the
    /// row) floors a later tombstone exactly like a merged stamp does.
    #[test]
    fn a_noted_remote_stamp_floors_a_later_tombstone() {
        let _serial = serial();
        let store = test_store();
        let _ = plx_nuvio_store::clear_table_in(&store, plx_nuvio_store::Table::Watch);
        let w = WatchState::open_with_store(Some(store.clone()), None);
        let ahead = now_secs() + 10_000;
        w.note_remote_stamp(RatingKey(8805), ahead);
        w.scrobble(RatingKey(8805), false);
        assert!(w.get(RatingKey(8805)).last_viewed_at > ahead,
            "the tombstone must clear a noted-but-unmerged account stamp");
    }

    /// A rolled-back key claim frees its ident for re-claiming at the tail while the failed
    /// slot stays a placeholder (later keys never shift). This pins the in-memory mechanics
    /// `Keys::key_of` runs when its durable put fails; the put-failure path itself needs a
    /// fault-injecting store the process-wide test store cannot be.
    #[test]
    fn a_rolled_back_key_claim_is_reclaimable_at_the_tail() {
        let mut inner = KeysInner::default();
        let ident = Ident::Title { type_: "movie".into(), id: "tt-rollback".into() };
        let (index, _) = inner.claim(&ident);
        let other = Ident::Title { type_: "movie".into(), id: "tt-kept".into() };
        let (kept_index, _) = inner.claim(&other);
        inner.rollback_claim(index, &ident);
        assert_eq!(inner.by_key[index], placeholder(index), "the failed slot is a placeholder, not a shift");
        assert!(!inner.by_ident.contains_key(&ident), "the ident mapping is rolled back");
        assert_eq!(inner.by_ident.get(&other), Some(&RatingKey(FIRST_KEY + kept_index as i64)), "later claims are untouched");
        let (reclaimed, _) = inner.claim(&ident);
        assert_eq!(reclaimed, kept_index + 1, "the ident re-claims at the tail");
        assert_eq!(inner.by_key[reclaimed], ident);
        // Rolling back a slot that is no longer the ident's mapping is a no-op for the mapping.
        inner.rollback_claim(index, &ident);
        assert_eq!(inner.by_ident.get(&ident), Some(&RatingKey(FIRST_KEY + reclaimed as i64)));
    }

    /// The worker count behind `Shim::shutdown_workers`: guards count up at
    /// spawn and down on drop — including a panicking thread's unwind — and
    /// `wait_drained` reports the deadline honestly instead of hanging.
    #[test]
    fn worker_guards_count_and_drain_including_panic_unwind() {
        let count = WorkerCount::new();
        assert!(count.wait_drained(Instant::now()));
        let guard = WorkerGuard::new(&count);
        assert_eq!(count.live.load(Ordering::SeqCst), 1);
        assert!(
            !count.wait_drained(Instant::now() + Duration::from_millis(30)),
            "a live guard holds the drain open past the deadline"
        );
        drop(guard);
        assert_eq!(count.live.load(Ordering::SeqCst), 0);
        assert!(count.wait_drained(Instant::now()));

        let panicking = Arc::clone(&count);
        let thread = std::thread::spawn(move || {
            let _guard = WorkerGuard::new(&panicking);
            panic!("worker boom");
        });
        assert!(thread.join().is_err());
        assert_eq!(count.live.load(Ordering::SeqCst), 0, "unwind released the guard");
        assert!(count.wait_drained(Instant::now()));
    }

    /// The write-failure branch of `write_snapshot`, exercised through the one failure the
    /// injected-store seam can honestly produce without a fault-injecting redb (the concrete
    /// `Store` has no failure hook, and `nuvio-store` is outside this lane): no store at all.
    /// The Err result must NOT stamp the snapshot saved — it stays pending for the saver's
    /// retry, no durable write is counted, and the in-memory position is untouched.
    #[test]
    fn a_write_with_no_store_stays_pending_instead_of_being_stamped_saved() {
        let w = WatchState::open_with_store(None, None);
        w.progress(RatingKey(17), 1234, 100_000, Some(serde_json::json!({"ratingKey": "17"})));
        assert!(!w.flush(), "an absent store is a failed write, not a committed one");
        assert_eq!(w.durable_writes(), 0, "no put was attempted against a store");
        assert!(w.shared.lock_saver().pending, "the snapshot stays pending for retry");
        assert_eq!(w.get(RatingKey(17)).offset_ms, 1234, "the in-memory position is unaffected");
    }

    /// `note_remote_stamp_for` with a profile that is not seated records nothing (a pull
    /// loop's rejected-row notes must not floor the incoming viewer's tombstones after a
    /// mid-loop switch); with the seated profile it records exactly like the plain note.
    #[test]
    fn a_remote_stamp_note_for_an_unseated_profile_records_nothing() {
        let _serial = serial();
        let store = test_store();
        let _ = plx_nuvio_store::clear_table_in(&store, plx_nuvio_store::Table::Watch);
        let w = WatchState::open_with_store(Some(store.clone()), None);
        let seated = w.profile_index();
        let ahead = now_secs() + 10_000;
        w.note_remote_stamp_for(seated + 100, RatingKey(8806), ahead);
        w.scrobble(RatingKey(8806), false);
        assert!(
            w.get(RatingKey(8806)).last_viewed_at < ahead,
            "an unseated profile's stamp note floored the seated profile's tombstone"
        );
        w.note_remote_stamp_for(seated, RatingKey(8807), ahead);
        w.scrobble(RatingKey(8807), false);
        assert!(
            w.get(RatingKey(8807)).last_viewed_at > ahead,
            "the seated profile's stamp note still floors its tombstone"
        );
    }

    /// Remove-from-Continue-Watching control: `clear_progress` at the same stamp as the
    /// pre-removal push must win the tie, or the removed card comes back on the next pull.
    #[test]
    fn a_cleared_resume_point_beats_its_pre_removal_push_at_the_same_stamp() {
        let _serial = serial();
        let store = test_store();
        let _ = plx_nuvio_store::clear_table_in(&store, plx_nuvio_store::Table::Watch);
        let w = WatchState::open_with_store(Some(store.clone()), None);
        w.progress(RatingKey(10), 4000, 10_000, Some(serde_json::json!({"ratingKey": "10"})));
        let push_stamp = w.get(RatingKey(10)).last_viewed_at;
        w.clear_progress(RatingKey(10));
        assert!(
            w.get(RatingKey(10)).last_viewed_at > push_stamp,
            "the removal tombstone must be strictly newer than the push it supersedes"
        );
        assert!(w.in_progress().is_empty());
        let _ = w.merge_remote(RatingKey(10), 4000, 10_000, push_stamp, None);
        assert_eq!(w.get(RatingKey(10)).offset_ms, 0, "the pre-removal push must not bring the card back");
        assert!(w.in_progress().is_empty());
    }

    /// A strictly newer remote watched row ends a stale local resume point (the
    /// >=90% local rule mirrored); an older or equal one — in particular one
    /// older than a local unwatched tombstone — lands nothing and binds nothing.
    #[test]
    fn a_remote_watched_row_needs_a_strictly_newer_stamp_to_land() {
        let _serial = serial();
        let store = test_store();
        let _ = plx_nuvio_store::clear_table_in(&store, plx_nuvio_store::Table::Watch);
        let w = WatchState::open_with_store(Some(store.clone()), None);
        w.progress(RatingKey(20), 4000, 10_000, Some(serde_json::json!({"ratingKey": "20"})));
        let local_stamp = w.get(RatingKey(20)).last_viewed_at;
        // Equal stamp: not strictly newer, does not land.
        let equal = vec![RemoteWatchedMerge {
            key: RatingKey(20), last_viewed_at: local_stamp,
            content_id: "tt-rw".into(), video_id: "tt-rw".into(),
        }];
        assert_eq!(w.merge_watched_remotes(&equal), 0, "a tie does not land a watched row");
        assert_eq!(w.get(RatingKey(20)).offset_ms, 4000);
        // Strictly newer: lands, clears the resume point, view_count at least 1, binds.
        let newer = vec![RemoteWatchedMerge {
            key: RatingKey(20), last_viewed_at: local_stamp + 3600,
            content_id: "tt-rw".into(), video_id: "tt-rw".into(),
        }];
        assert_eq!(w.merge_watched_remotes(&newer), 1);
        let got = w.get(RatingKey(20));
        assert_eq!((got.view_count, got.offset_ms, got.last_viewed_at), (1, 0, local_stamp + 3600));
        assert!(w.in_progress().is_empty());
        assert_eq!(w.account_key("tt-rw", "tt-rw"), Some(RatingKey(20)));

        // A local unwatched tombstone beats an older remote watched row.
        w.progress(RatingKey(21), 4000, 10_000, Some(serde_json::json!({"ratingKey": "21"})));
        let push_stamp = w.get(RatingKey(21)).last_viewed_at;
        w.scrobble(RatingKey(21), false);
        let older = vec![RemoteWatchedMerge {
            key: RatingKey(21), last_viewed_at: push_stamp,
            content_id: "tt-older".into(), video_id: "tt-older".into(),
        }];
        assert_eq!(w.merge_watched_remotes(&older), 0, "the tombstone beats the older watched row");
        assert_eq!(w.get(RatingKey(21)).view_count, 0);
        assert_eq!(w.account_key("tt-older", "tt-older"), None, "a losing row binds nothing");
    }

    #[test]
    fn progress_persists_identically_after_flush_and_reopen() {
        let _serial = serial();
        let store = test_store();
        let _ = plx_nuvio_store::clear_table_in(&store, plx_nuvio_store::Table::Watch);
        let w = WatchState::open_with_store(Some(store.clone()), None);
        w.progress(RatingKey(11), 12_345, 100_000, Some(serde_json::json!({"ratingKey": "11", "name": "Film"})));
        assert!(w.flush(), "a pending position must write on flush");
        let reopened = WatchState::open_with_store(Some(store.clone()), None);
        let got = reopened.get(RatingKey(11));
        assert_eq!((got.offset_ms, got.duration_ms, got.view_count), (12_345, 100_000, 0));
        assert_eq!(got.last_viewed_at, w.get(RatingKey(11)).last_viewed_at);
        let rows = reopened.in_progress();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].0, RatingKey(11));
        assert_eq!(rows[0].2["name"], "Film");
    }

    #[test]
    fn rapid_progress_reports_coalesce_to_one_write_per_flush() {
        let _serial = serial();
        let store = test_store();
        let _ = plx_nuvio_store::clear_table_in(&store, plx_nuvio_store::Table::Watch);
        let w = WatchState::open_with_store(Some(store.clone()), None);
        let baseline = w.durable_writes();
        for i in 0..50 {
            w.progress(RatingKey(12), 1_000 + i * 100, 1_000_000, None);
        }
        assert_eq!(
            w.durable_writes(),
            baseline,
            "50 rapid position reports must not rewrite the file 50 times (debounce window)"
        );
        assert!(w.flush(), "the coalesced position must still land");
        assert_eq!(w.durable_writes(), baseline + 1, "one flush = one whole-file write");
        assert!(!w.flush(), "a flush with nothing pending writes nothing");
        assert_eq!(w.durable_writes(), baseline + 1);
        let reopened = WatchState::open_with_store(Some(store.clone()), None);
        assert_eq!(reopened.get(RatingKey(12)).offset_ms, 1_000 + 49 * 100, "the latest position is the durable one");
    }

    #[test]
    fn a_pending_position_is_flushed_when_the_state_is_dropped() {
        let _serial = serial();
        let store = test_store();
        let _ = plx_nuvio_store::clear_table_in(&store, plx_nuvio_store::Table::Watch);
        {
            let w = WatchState::open_with_store(Some(store.clone()), None);
            w.progress(RatingKey(13), 7_500, 100_000, None);
            assert_eq!(w.durable_writes(), 0, "still inside the debounce window");
        }
        let reopened = WatchState::open_with_store(Some(store.clone()), None);
        assert_eq!(reopened.get(RatingKey(13)).offset_ms, 7_500, "drop is the graceful-shutdown flush");
    }

    #[test]
    fn scrobble_and_watched_transitions_are_durable_without_any_flush() {
        let _serial = serial();
        let store = test_store();
        let _ = plx_nuvio_store::clear_table_in(&store, plx_nuvio_store::Table::Watch);
        let w = WatchState::open_with_store(Some(store.clone()), None);
        // E episodes scrobbled as one batch = exactly one whole-file write.
        let keys: Vec<RatingKey> = (100..120).map(RatingKey).collect();
        let baseline = w.durable_writes();
        w.scrobble_many(&keys, true);
        assert_eq!(w.durable_writes(), baseline + 1, "20 scrobbles, one durable write");
        // No flush()/drain on `w`: a fresh instance reads only the store.
        let reopened = WatchState::open_with_store(Some(store.clone()), None);
        for k in &keys {
            assert_eq!(reopened.get(*k).view_count, 1, "key {k} scrobble must be durable at once");
        }
        // A progress report crossing 90% is a watched transition: sync too.
        w.progress(RatingKey(14), 95_000, 100_000, None);
        let reopened = WatchState::open_with_store(Some(store.clone()), None);
        assert_eq!(reopened.get(RatingKey(14)).view_count, 1, "past-90% watched transition must be durable at once");
        assert_eq!(reopened.get(RatingKey(14)).offset_ms, 0);
    }

    /// The pull-merge race seen on device: a pull fetched for profile 1 lands after the
    /// viewer switched to profile 2, and without the seated-profile guard its rows merge
    /// into profile 2's file — the primary's whole Continue Watching under a child profile.
    #[test]
    fn a_pull_merge_for_the_outgoing_profile_lands_nothing_after_a_switch() {
        let _serial = serial();
        let store = test_store();
        let _ = plx_nuvio_store::clear_table_in(&store, plx_nuvio_store::Table::Watch);
        let w = WatchState::open_with_store(Some(store.clone()), None);
        let stamp = now_secs() + 60;
        let batch = vec![RemoteWatchMerge {
            key: RatingKey(300),
            offset_ms: 5_000,
            duration_ms: 100_000,
            last_viewed_at: stamp,
            row: Some(serde_json::json!({"ratingKey": "300"})),
            content_id: "tt-race".into(),
            video_id: "tt-race".into(),
        }];
        // Fetched for slot 1, but the seated watch profile is now slot 2: nothing lands.
        w.set_profile(2);
        assert_eq!(w.profile_index(), 2);
        assert_eq!(w.merge_remotes_and_bind_for(1, &batch), 0,
            "the outgoing profile's pull must not merge into the incoming viewer's file");
        assert_eq!(w.get(RatingKey(300)).offset_ms, 0);
        assert_eq!(w.account_key("tt-race", "tt-race"), None);
        // The same batch for the seated profile lands normally.
        assert_eq!(w.merge_remotes_and_bind_for(2, &batch), 1);
        assert_eq!(w.get(RatingKey(300)).offset_ms, 5_000);
        // Watched-history merges carry the same guard.
        let watched = vec![RemoteWatchedMerge {
            key: RatingKey(301),
            last_viewed_at: stamp,
            content_id: "tt-race-w".into(),
            video_id: "tt-race-w".into(),
        }];
        assert_eq!(w.merge_watched_remotes_for(1, &watched), 0);
        assert_eq!(w.get(RatingKey(301)).view_count, 0);
        assert_eq!(w.merge_watched_remotes_for(2, &watched), 1);
        assert_eq!(w.get(RatingKey(301)).view_count, 1);
    }

    #[test]
    fn binding_an_already_bound_account_key_writes_nothing() {
        let _serial = serial();
        let store = test_store();
        let _ = plx_nuvio_store::clear_table_in(&store, plx_nuvio_store::Table::Watch);
        let w = WatchState::open_with_store(Some(store.clone()), None);
        let baseline = w.durable_writes();
        w.bind_account_key("tt0001", "tt0001", RatingKey(42));
        assert_eq!(w.durable_writes(), baseline + 1, "a new bind persists");
        w.bind_account_key("tt0001", "tt0001", RatingKey(42));
        w.bind_account_key("tt0001", "tt0001", RatingKey(42));
        assert_eq!(w.durable_writes(), baseline + 1, "re-binding the same key must not rewrite the file");
        assert_eq!(w.account_key("tt0001", "tt0001"), Some(RatingKey(42)));
        w.bind_account_key("tt0001", "tt0001", RatingKey(43));
        assert_eq!(w.durable_writes(), baseline + 2, "a DIFFERENT bind persists");
        assert_eq!(w.account_key("tt0001", "tt0001"), Some(RatingKey(43)));
    }

    #[test]
    fn a_pull_batch_merges_and_binds_in_one_write() {
        let _serial = serial();
        let store = test_store();
        let _ = plx_nuvio_store::clear_table_in(&store, plx_nuvio_store::Table::Watch);
        let w = WatchState::open_with_store(Some(store.clone()), None);
        let stamp = now_secs() + 60;
        let batch: Vec<RemoteWatchMerge> = (0..5)
            .map(|i| RemoteWatchMerge {
                key: RatingKey(200 + i),
                offset_ms: 1_000 * (i + 1),
                duration_ms: 100_000,
                last_viewed_at: stamp,
                row: Some(serde_json::json!({"ratingKey": (200 + i).to_string()})),
                content_id: format!("tt-batch-{i}"),
                video_id: format!("tt-batch-{i}"),
            })
            .collect();
        let baseline = w.durable_writes();
        assert_eq!(w.merge_remotes_and_bind(&batch), 5);
        assert_eq!(w.durable_writes(), baseline + 1, "5 merges + 5 binds = one write, not ten");
        for i in 0..5 {
            assert_eq!(w.account_key(&format!("tt-batch-{i}"), &format!("tt-batch-{i}")), Some(RatingKey(200 + i)));
            assert_eq!(w.get(RatingKey(200 + i)).offset_ms, 1_000 * (i + 1));
        }
        // A stale row in a later batch loses and binds nothing.
        let stale = vec![RemoteWatchMerge {
            key: RatingKey(200),
            offset_ms: 9_999,
            duration_ms: 100_000,
            last_viewed_at: stamp - 120,
            row: None,
            content_id: "tt-stale".into(),
            video_id: "tt-stale".into(),
        }];
        assert_eq!(w.merge_remotes_and_bind(&stale), 0);
        assert_eq!(w.account_key("tt-stale", "tt-stale"), None);
        assert_eq!(w.get(RatingKey(200)).offset_ms, 1_000);
    }

    // ---- account-watch outbox -------------------------------------------------

    fn outbox_progress(content_id: &str, position_ms: i64, gen: u64, now_ms: i64) -> WatchOutboxOp {
        WatchOutboxOp::progress_upsert(
            1,
            content_id.into(),
            "movie".into(),
            content_id.into(),
            None,
            None,
            position_ms,
            100_000,
            now_ms,
            gen,
            now_ms,
        )
    }

    fn outbox_only_op(store: &plx_nuvio_store::Store) -> WatchOutboxOp {
        let rows = store.list(plx_nuvio_store::Table::WatchOutbox);
        assert_eq!(rows.len(), 1, "expected exactly one pending op");
        WatchOutbox::decode(&rows[0].1).expect("the pending row decodes")
    }

    #[test]
    fn watch_outbox_coalesces_latest_wins_per_family_and_profile() {
        let _serial = serial();
        let store = test_store();
        let outbox = WatchOutbox::open_with_store(Some(store.clone()));
        outbox.enqueue(outbox_progress("tt0001", 100, 3, 1_000_000));
        // One failed drain: attempts=1 and the first backoff deadline is set.
        let mut fail = |_: &WatchOutboxOp| -> Result<(), ()> { Err(()) };
        let report = outbox.drain_due(1_000_000, 1, 3, 16, &mut fail);
        assert_eq!((report.attempted, report.delivered, report.failed), (1, 0, 1));
        let op = outbox_only_op(&store);
        assert_eq!(op.attempts, 1);
        assert_eq!(op.next_attempt_at_ms, 1_000_000 + 60_000);

        // A fresher failing report for the same item replaces the payload but keeps
        // the first-enqueue stamp, the attempt count and the backoff deadline.
        outbox.enqueue(outbox_progress("tt0001", 200, 3, 1_010_000));
        let op = outbox_only_op(&store);
        assert_eq!(op.kind, WatchOutboxKind::ProgressUpsert);
        assert_eq!(op.position_ms, 200, "latest payload wins");
        assert_eq!(op.enqueued_at_ms, 1_000_000, "the age bound runs from the first failure");
        assert_eq!(op.attempts, 1);
        assert_eq!(op.next_attempt_at_ms, 1_060_000);

        // A progress delete for the same key supersedes the upsert in the same row.
        outbox.enqueue(WatchOutboxOp::progress_delete(1, "tt0001".into(), None, None, 3, 1_020_000));
        let op = outbox_only_op(&store);
        assert_eq!(op.kind, WatchOutboxKind::ProgressDelete);

        // The watched family is a SEPARATE row for the same leaf: a scrobble issues
        // both RPCs, so neither may coalesce the other away.
        outbox.enqueue(WatchOutboxOp::watched_push(
            1, "tt0001".into(), "movie".into(), None, None, None, 1_020_000, 3, 1_020_000,
        ));
        assert_eq!(outbox.pending_len(), 2, "progress delete + watched push coexist");
        outbox.enqueue(WatchOutboxOp::watched_delete(1, "tt0001".into(), None, None, 3, 1_030_000));
        assert_eq!(outbox.pending_len(), 2, "watched delete replaces the watched push only");
        let watched = WatchOutbox::decode(
            &store.get(plx_nuvio_store::Table::WatchOutbox, "w:1:tt0001").expect("watched row"),
        )
        .expect("decodes");
        assert_eq!(watched.kind, WatchOutboxKind::WatchedDelete);

        // A different profile's op for the same title is its own row.
        outbox.enqueue(WatchOutboxOp::progress_upsert(
            2, "tt0001".into(), "movie".into(), "tt0001".into(), None, None, 300, 100_000, 1_030_000,
            3, 1_030_000,
        ));
        assert_eq!(outbox.pending_len(), 3);

        // The rows are durable bytes in the one store: a fresh handle reads them back.
        let reopened = WatchOutbox::open_with_store(Some(store.clone()));
        assert_eq!(reopened.pending_len(), 3);
    }

    #[test]
    fn watch_outbox_drain_delivers_removes_and_backs_off_on_failure() {
        let _serial = serial();
        let store = test_store();
        let outbox = WatchOutbox::open_with_store(Some(store.clone()));
        outbox.enqueue(outbox_progress("tt-a", 100, 0, 5_000_000));
        outbox.enqueue(WatchOutboxOp::watched_push(
            1, "tt-b".into(), "movie".into(), None, None, None, 5_000_000, 0, 5_000_001,
        ));

        let seen = std::cell::RefCell::new(Vec::new());
        let mut apply = |op: &WatchOutboxOp| -> Result<(), ()> {
            seen.borrow_mut().push(op.clone());
            if op.kind == WatchOutboxKind::ProgressUpsert { Ok(()) } else { Err(()) }
        };
        let report = outbox.drain_due(5_000_100, 1, 0, 16, &mut apply);
        assert_eq!((report.attempted, report.delivered, report.failed, report.dropped), (2, 1, 1, 0));
        let applied = seen.borrow();
        assert_eq!(applied.len(), 2, "both due ops were attempted, oldest first");
        assert_eq!(applied[0].content_id, "tt-a");
        assert_eq!(applied[0].position_ms, 100, "the replayed payload is the queued entry");
        drop(applied);

        assert_eq!(outbox.pending_len(), 1, "the delivered op is gone, the failed one remains");
        let remaining = outbox_only_op(&store);
        assert_eq!(remaining.kind, WatchOutboxKind::WatchedPush);
        assert_eq!(remaining.attempts, 1);
        assert_eq!(remaining.next_attempt_at_ms, 5_000_100 + 60_000, "first backoff is 60 s");

        // Not due yet: a drain before the deadline attempts nothing.
        let mut succeed = |_: &WatchOutboxOp| -> Result<(), ()> { Ok(()) };
        let report = outbox.drain_due(5_000_200, 1, 0, 16, &mut succeed);
        assert_eq!(report.attempted, 0);

        // Due at the deadline: it lands and the outbox empties.
        let report = outbox.drain_due(5_060_100, 1, 0, 16, &mut succeed);
        assert_eq!((report.attempted, report.delivered), (1, 1));
        assert_eq!(outbox.pending_len(), 0);
    }

    #[test]
    fn watch_outbox_drops_a_progress_upsert_whose_scrobble_generation_moved() {
        let _serial = serial();
        let store = test_store();
        let outbox = WatchOutbox::open_with_store(Some(store.clone()));
        outbox.enqueue(outbox_progress("tt-gen", 100, 7, 9_000_000));
        let mut succeed = |_: &WatchOutboxOp| -> Result<(), ()> { Ok(()) };
        // A scrobble (generation 8) landed after the enqueue: the queued position
        // predates the viewer's decision and is dropped without an attempt.
        let report = outbox.drain_due(9_000_100, 1, 8, 16, &mut succeed);
        assert_eq!((report.attempted, report.delivered, report.dropped), (0, 0, 1));
        assert_eq!(outbox.pending_len(), 0);

        // A progress DELETE is not a stale position: the generation guard does not
        // apply to it, so it still replays after any later scrobble.
        outbox.enqueue(WatchOutboxOp::progress_delete(1, "tt-gen".into(), None, None, 7, 9_001_000));
        let report = outbox.drain_due(9_001_100, 1, 99, 16, &mut succeed);
        assert_eq!((report.attempted, report.delivered, report.dropped), (1, 1, 0));
        assert_eq!(outbox.pending_len(), 0);
    }

    #[test]
    fn watch_outbox_drops_spent_ops_by_age_and_by_attempts() {
        let _serial = serial();
        let store = test_store();
        let outbox = WatchOutbox::open_with_store(Some(store.clone()));
        let mut succeed = |_: &WatchOutboxOp| -> Result<(), ()> { Ok(()) };

        // Age bound: enqueued just over 24 h ago, pruned before any attempt.
        outbox.enqueue(outbox_progress("tt-old", 100, 0, 10_000_000));
        let report = outbox.drain_due(10_000_000 + WATCH_OUTBOX_TTL_MS + 1, 1, 0, 16, &mut succeed);
        assert_eq!((report.attempted, report.dropped), (0, 1));
        assert_eq!(outbox.pending_len(), 0);

        // Attempts bound: an op already at the attempt ceiling is spent on sight.
        let mut spent = outbox_progress("tt-tried", 100, 0, 20_000_000);
        spent.attempts = WATCH_OUTBOX_MAX_ATTEMPTS;
        outbox.enqueue(spent);
        // Enqueue prunes spent ops first, but this row became spent only as written;
        // the drain's prune is what removes it.
        let report = outbox.drain_due(20_000_100, 1, 0, 16, &mut succeed);
        assert_eq!((report.attempted, report.dropped), (0, 1));
        assert_eq!(outbox.pending_len(), 0);

        // The backoff schedule itself: doubling from 60 s to a one-hour ceiling.
        assert_eq!(watch_outbox_backoff_ms(1), 60_000);
        assert_eq!(watch_outbox_backoff_ms(2), 120_000);
        assert_eq!(watch_outbox_backoff_ms(3), 240_000);
        assert_eq!(watch_outbox_backoff_ms(50), WATCH_OUTBOX_BACKOFF_CEILING_MS);
    }

    #[test]
    fn watch_outbox_drains_only_the_active_profile_and_only_one_batch() {
        let _serial = serial();
        let store = test_store();
        let outbox = WatchOutbox::open_with_store(Some(store.clone()));
        outbox.enqueue(outbox_progress("tt-p1-a", 100, 0, 30_000_000));
        outbox.enqueue(WatchOutboxOp::progress_upsert(
            2, "tt-p2".into(), "movie".into(), "tt-p2".into(), None, None, 100, 100_000, 30_000_001,
            0, 30_000_001,
        ));
        outbox.enqueue(outbox_progress("tt-p1-b", 100, 0, 30_000_002));
        let mut succeed = |_: &WatchOutboxOp| -> Result<(), ()> { Ok(()) };
        let report = outbox.drain_due(30_000_100, 1, 0, 16, &mut succeed);
        assert_eq!(report.delivered, 2, "both profile-1 ops land");
        assert_eq!(outbox.pending_len(), 1, "profile 2's op is left for its own viewer");

        // The batch bound: three more profile-1 ops, a batch of two attempts two.
        for (i, id) in ["tt-p1-c", "tt-p1-d", "tt-p1-e"].into_iter().enumerate() {
            outbox.enqueue(outbox_progress(id, 100, 0, 30_100_000 + i as i64));
        }
        let report = outbox.drain_due(30_200_000, 1, 0, 2, &mut succeed);
        assert_eq!((report.attempted, report.delivered), (2, 2));
        assert_eq!(outbox.pending_len(), 2, "profile 2's op + one profile-1 op remain");
        let report = outbox.drain_due(30_200_100, 1, 0, 16, &mut succeed);
        assert_eq!(report.delivered, 1);
        assert_eq!(outbox.pending_len(), 1, "only profile 2's op is left");
    }

    #[test]
    fn watch_outbox_cap_drops_the_oldest_and_coalescing_never_grows() {
        let _serial = serial();
        let store = test_store();
        let outbox = WatchOutbox::open_with_store(Some(store.clone()));
        let row_key = |id: &str| outbox_progress(id, 100, 0, 0).row_key();
        for i in 0..WATCH_OUTBOX_MAX_OPS {
            outbox.enqueue(outbox_progress(&format!("tt-cap-{i}"), 100, 0, 40_000_000 + i as i64));
        }
        assert_eq!(outbox.pending_len(), WATCH_OUTBOX_MAX_OPS);

        // Refreshing an existing key at the cap coalesces in place: nothing dropped.
        outbox.enqueue(outbox_progress("tt-cap-0", 999, 0, 40_001_000));
        assert_eq!(outbox.pending_len(), WATCH_OUTBOX_MAX_OPS);
        assert!(store.get(plx_nuvio_store::Table::WatchOutbox, &row_key("tt-cap-0")).is_some());

        // A NEW key past the cap drops the oldest pending op (tt-cap-0's row advanced
        // its payload but kept its first-enqueue stamp, so it is still the oldest).
        outbox.enqueue(outbox_progress("tt-cap-new", 100, 0, 40_002_000));
        assert_eq!(outbox.pending_len(), WATCH_OUTBOX_MAX_OPS);
        assert!(
            store.get(plx_nuvio_store::Table::WatchOutbox, &row_key("tt-cap-0")).is_none(),
            "the oldest op was dropped for the new key"
        );
        assert!(store.get(plx_nuvio_store::Table::WatchOutbox, &row_key("tt-cap-new")).is_some());
        assert!(store.get(plx_nuvio_store::Table::WatchOutbox, &row_key("tt-cap-1")).is_some());
    }

    #[test]
    fn watch_outbox_immediate_success_forget_only_its_own_family() {
        let _serial = serial();
        let store = test_store();
        let outbox = WatchOutbox::open_with_store(Some(store.clone()));
        outbox.enqueue(outbox_progress("tt0009", 100, 0, 50_000_000));
        outbox.enqueue(WatchOutboxOp::watched_push(
            1, "tt0009".into(), "movie".into(), None, None, None, 50_000_000, 0, 50_000_000,
        ));
        assert_eq!(outbox.pending_len(), 2);
        // A landed immediate progress push supersedes only the progress row; the
        // queued watched push for the same leaf still has to replay.
        outbox.remove_progress(1, "tt0009");
        assert_eq!(outbox.pending_len(), 1);
        let remaining = outbox_only_op(&store);
        assert_eq!(remaining.kind, WatchOutboxKind::WatchedPush);
        outbox.remove_watched(1, "tt0009");
        assert_eq!(outbox.pending_len(), 0);
        // Forgetting an absent key/profile is a no-op, not an error.
        outbox.remove_progress(2, "tt0009");
        outbox.remove_watched(1, "tt-absent");
        assert_eq!(outbox.pending_len(), 0);
    }
}
