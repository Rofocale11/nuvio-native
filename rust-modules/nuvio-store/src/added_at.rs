//! Local first-seen timestamps for addon content, in the one durable store.
//!
//! Stremio addons do not reliably supply PMS `addedAt`. Nuvio Native records when this install
//! first saw a stable title identity, preserving that value across restarts. The timestamp is
//! local first-seen time, not a claim about when the upstream source added the title.

use crate::{Store, Table};

/// Unix seconds, matching PMS `addedAt`.
///
/// The value is immutable once written, so it is memoized on the `Store`: a
/// memo hit returns without any redb read (the shim asks once per hub row and
/// once per comparison while sorting). The memo is filled lazily per key —
/// never by scanning the table at open — and a cold memo always falls through
/// to redb, so a reopened store answers from the durable row. First sighting
/// holds `added_at_write` across the single redb get/put so concurrent first
/// sightings of one key write at most once and memo and row agree; memo hits
/// never take that lock. A failed put is swallowed exactly as before (the
/// caller still gets `now`), but the value is memoized so repeat sightings in
/// this process stay stable even if the durable write could not land.
pub fn first_seen(store: &Store, key: &str, now_unix: u64) -> u64 {
    if let Some(hit) = memo_get(store, key) {
        return hit;
    }
    let _write = store.added_at_write.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(hit) = memo_get(store, key) {
        return hit;
    }
    let value = match store.get(Table::AddedAt, key).and_then(|b| decode(&b)) {
        Some(existing) => existing,
        None => {
            let _ = store.put(Table::AddedAt, key, &now_unix.to_be_bytes());
            now_unix
        }
    };
    if let Ok(mut memo) = store.added_at_memo.lock() {
        memo.insert(key.to_string(), value);
    }
    value
}

fn memo_get(store: &Store, key: &str) -> Option<u64> {
    store.added_at_memo.lock().unwrap_or_else(|e| e.into_inner()).get(key).copied()
}

fn decode(bytes: &[u8]) -> Option<u64> {
    let raw: [u8; 8] = bytes.try_into().ok()?;
    Some(u64::from_be_bytes(raw))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_seen_is_stable_and_never_moves_backwards() {
        let dir = plx_base::testscratch::process_dir("nuvio-added-at");
        let store = Store::open_at(&dir.join("added.redb")).unwrap();
        assert_eq!(first_seen(&store, "movie:tt1", 100), 100);
        assert_eq!(
            first_seen(&store, "movie:tt1", 200),
            100,
            "later sightings keep first-seen"
        );
        assert_eq!(
            first_seen(&store, "movie:tt1", 50),
            100,
            "clock changes do not rewrite history"
        );
        assert_eq!(
            first_seen(&store, "movie:tt2", 200),
            200,
            "different titles are independent"
        );
        drop(store);
        let reopened = Store::open_at(&dir.join("added.redb")).unwrap();
        assert_eq!(
            first_seen(&reopened, "movie:tt1", 999),
            100,
            "survives restart in nuvio.redb"
        );
    }

    #[test]
    fn memo_hits_answer_without_redb_and_a_cold_memo_reads_the_durable_row() {
        let dir = plx_base::testscratch::process_dir("nuvio-added-at-memo");
        let path = dir.join("added.redb");
        let store = Store::open_at(&path).unwrap();
        assert_eq!(first_seen(&store, "movie:tt1", 100), 100);
        // Rewrite the durable row underneath the memo: the memo hit must win
        // without re-reading redb (a redb read would return 555).
        store.put(Table::AddedAt, "movie:tt1", &555u64.to_be_bytes()).unwrap();
        assert_eq!(first_seen(&store, "movie:tt1", 300), 100, "memo hit, no redb read");
        drop(store);
        // A reopened store has a cold memo and must answer from redb.
        let reopened = Store::open_at(&path).unwrap();
        assert_eq!(first_seen(&reopened, "movie:tt1", 300), 555, "cold memo reads the durable row");
        // Clearing the table (the privacy sweep's path) forgets the memo too:
        // the key is a first sighting again, never resurrected from memory.
        crate::clear_table_in(&reopened, Table::AddedAt).unwrap();
        assert_eq!(first_seen(&reopened, "movie:tt1", 400), 400, "a cleared table is forgotten");
    }

    #[test]
    fn concurrent_first_sightings_agree_and_write_once() {
        let dir = plx_base::testscratch::process_dir("nuvio-added-at-concurrent");
        let store = Store::open_at(&dir.join("added.redb")).unwrap();
        let seen: Vec<u64> = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..8)
                .map(|_| {
                    let store = &store;
                    scope.spawn(move || first_seen(store, "movie:tt1", 100))
                })
                .collect();
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });
        assert!(seen.iter().all(|&v| v == 100), "every sighting agrees: {seen:?}");
        let durable = store.get(Table::AddedAt, "movie:tt1").and_then(|b| decode(&b));
        assert_eq!(durable, Some(100), "the durable row is the agreed value");
        assert_eq!(first_seen(&store, "movie:tt1", 999), 100);
    }
}
