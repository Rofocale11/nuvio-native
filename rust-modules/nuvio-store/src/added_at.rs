//! Local first-seen timestamps for addon content, in the one durable store.
//!
//! Stremio addons do not reliably supply PMS `addedAt`. Nuvio Native records when this install
//! first saw a stable title identity, preserving that value across restarts. The timestamp is
//! local first-seen time, not a claim about when the upstream source added the title.

use crate::{Store, Table};

/// Unix seconds, matching PMS `addedAt`.
pub fn first_seen(store: &Store, key: &str, now_unix: u64) -> u64 {
    if let Some(existing) = store.get(Table::AddedAt, key).and_then(|b| decode(&b)) {
        return existing;
    }
    let value = now_unix;
    let _ = store.put(Table::AddedAt, key, &value.to_be_bytes());
    value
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
}
