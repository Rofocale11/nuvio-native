//! Per-profile Home catalogue preferences: which addon catalogues stand on Home, and in
//! what order. The record is one JSON value in the one redb file's `InstallPrefs` table,
//! beside the per-profile catalogue snapshot (`profile_catalogs:{profile}` in
//! `shim_pms`), keyed `profile_catalog_prefs:{profile}`; the `Shim` methods that load,
//! store and apply it live in `shim_pms` beside `catalog_list`, which owns the list
//! cache they invalidate.
//!
//! The preferences are a lens, never a mutation of the addon set: the snapshot and the
//! backend keep listing every Home-eligible catalogue in addon order, and
//! [`apply_home_catalogs`] filters and permutes that list at read time. Library browsing
//! reads the unfiltered browse list, so hiding a catalogue here only hides its Home
//! shelf. A catalogue the record names that the installed set no longer carries costs
//! nothing: it is filtered out at apply and kept in the record (the writer's merge —
//! appended at the end of the recorded order, so a returning catalogue revives last
//! among the recorded ones, in its recorded hidden/shown state).
//!
//! Writes are rare and user-driven (a toggle or a drop in Settings > Home catalogues):
//! the caller runs on a worker, never on the frame thread. A write busts the cached
//! Home list and moves the content generation the app polls, so Home re-reads without
//! the hidden shelves.

use crate::shim_backend::CatalogInfo;

/// The one record: the catalogue keys in the order Home shows them (empty = the addon
/// order), and the keys hidden from Home. Both name catalogues by their stable
/// `CatalogInfo.key` (`addon-id/type/catalog-id`).
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct HomeCatalogPrefs {
    pub order: Vec<String>,
    pub hidden: Vec<String>,
}

impl HomeCatalogPrefs {
    /// Nothing recorded: every catalogue stands, in the addon order. A stored empty
    /// record (what Reset writes) is this state.
    pub fn is_default(&self) -> bool {
        self.order.is_empty() && self.hidden.is_empty()
    }

    pub fn hides(&self, key: &str) -> bool {
        self.hidden.iter().any(|k| k == key)
    }
}

pub(crate) fn prefs_key(profile: u32) -> String {
    format!("profile_catalog_prefs:{profile}")
}

/// **The effective order of `raw`** (every key in it, hidden ones included, in the
/// order Home would stand them): the recorded order first, restricted to the keys
/// present, then each unrecorded key right after the nearest preceding raw sibling
/// already placed — the same insertion the Library order rules use for an unnamed
/// library (`plx_plex::plex::library_order::place`), so a catalogue a new addon
/// brings lands where its addon-order neighbours already stand, never at an end.
pub fn effective_order(raw: &[String], prefs: &HomeCatalogPrefs) -> Vec<String> {
    let mut placed: Vec<String> = Vec::with_capacity(raw.len());
    for key in &prefs.order {
        if raw.iter().any(|k| k == key) && !placed.iter().any(|k| k == key) {
            placed.push(key.clone());
        }
    }
    for (at, key) in raw.iter().enumerate() {
        if placed.iter().any(|k| k == key) {
            continue;
        }
        let after = raw[..at].iter().rev().find_map(|before| placed.iter().position(|held| held == before));
        match after {
            Some(at) => placed.insert(at + 1, key.clone()),
            None => placed.insert(0, key.clone()),
        }
    }
    placed
}

/// The Home list under `prefs`: the raw catalogues in effective order, hidden removed.
pub(crate) fn apply_home_catalogs(raw: Vec<CatalogInfo>, prefs: &HomeCatalogPrefs) -> Vec<CatalogInfo> {
    if prefs.is_default() {
        return raw;
    }
    let keys: Vec<String> = raw.iter().map(|c| c.key.clone()).collect();
    let order = effective_order(&keys, prefs);
    let mut by_key: std::collections::HashMap<String, CatalogInfo> =
        raw.into_iter().map(|c| (c.key.clone(), c)).collect();
    order
        .into_iter()
        .filter(|key| !prefs.hides(key))
        .filter_map(|key| by_key.remove(&key))
        .collect()
}

/// **What a write stores.** The screen's list is authoritative for the catalogues it
/// shows (`present`, in the addon order): its order replaces the recorded one and its
/// hidden set replaces which present catalogues are hidden — so unhiding works. Keys
/// no present catalogue carries (their addon is gone, or renamed the catalogue) are
/// kept, in their recorded order and hidden state (at the end of the order, so a
/// returning catalogue revives last among the recorded ones); only a Reset (an
/// empty write, which stores the default record) drops them.
pub(crate) fn merged_prefs(
    stored: &HomeCatalogPrefs,
    present: &[String],
    order: Vec<String>,
    hidden: Vec<String>,
) -> HomeCatalogPrefs {
    let present = |key: &str| present.iter().any(|k| k == key);
    let mut merged_order: Vec<String> = Vec::new();
    for key in order.into_iter().chain(stored.order.iter().cloned()) {
        if !merged_order.iter().any(|k| k == &key) {
            merged_order.push(key);
        }
    }
    // Orphans ride at the end, in their recorded order — `effective_order` places a
    // recorded key where it is recorded, so a returning catalogue revives last
    // among the recorded ones.
    let mut merged_hidden: Vec<String> = Vec::new();
    for key in hidden {
        if !merged_hidden.iter().any(|k| k == &key) {
            merged_hidden.push(key);
        }
    }
    for key in &stored.hidden {
        // A present catalogue absent from the write's hidden set is shown again; an
        // absent one's recorded state stands.
        if !present(key) && !merged_hidden.iter().any(|k| k == key) {
            merged_hidden.push(key.clone());
        }
    }
    HomeCatalogPrefs { order: merged_order, hidden: merged_hidden }
}

/// Whether `prefs` says anything over the raw addon order of `present`: the canonical
/// form of "no record", which Reset and a by-hand return to the default both store.
/// The ONE definition of "a preference is in effect" — the shim's canonicalisation,
/// the app's cached custom flag and the screen's Reset row all read it, so an
/// orphan-only record counts the same everywhere (a record naming only absent
/// catalogues still counts: Reset stays offered to clear it).
pub fn says_nothing(prefs: &HomeCatalogPrefs, present: &[String]) -> bool {
    // The canonical empty record (what Reset stores) says nothing by construction —
    // its empty order is the addon order, not a permutation of the present keys.
    if prefs.is_default() {
        return true;
    }
    let recorded: Vec<String> = prefs
        .order
        .iter()
        .filter(|key| present.iter().any(|k| k == *key))
        .cloned()
        .collect();
    let orphans = prefs.order.iter().any(|key| !present.iter().any(|k| k == key))
        || prefs.hidden.iter().any(|key| !present.iter().any(|k| k == key));
    !orphans && recorded == present && prefs.hidden.iter().all(|key| !present.iter().any(|k| k == key))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shim_backend::CatalogInfo;
    use crate::shim_fake::FakeBackend;
    use std::sync::Arc;

    fn keys(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    fn cat(key: &str) -> CatalogInfo {
        CatalogInfo { key: key.into(), title: key.into(), type_: "movie".into(), genres: Vec::new() }
    }

    fn prefs(order: &[&str], hidden: &[&str]) -> HomeCatalogPrefs {
        HomeCatalogPrefs { order: keys(order), hidden: keys(hidden) }
    }

    #[test]
    fn no_record_keeps_the_addon_order() {
        let raw = keys(&["a", "b", "c"]);
        assert_eq!(effective_order(&raw, &HomeCatalogPrefs::default()), raw);
    }

    #[test]
    fn a_recorded_order_permutes_and_orphans_cost_nothing() {
        let raw = keys(&["a", "b", "c"]);
        let order = effective_order(&raw, &prefs(&["c", "gone", "a", "c"], &[]));
        assert_eq!(order, keys(&["c", "a", "b"]));
    }

    #[test]
    fn an_unrecorded_catalogue_lands_behind_its_predecessor() {
        // `x` is new (its addon just landed): the recorded order names only a and c,
        // and x stands between them in the addon order, so it lands right after a.
        let raw = keys(&["a", "x", "c"]);
        assert_eq!(effective_order(&raw, &prefs(&["c", "a"], &[])), keys(&["c", "a", "x"]));
        // A new catalogue before every recorded one lands at the front.
        let raw = keys(&["x", "a", "c"]);
        assert_eq!(effective_order(&raw, &prefs(&["a", "c"], &[])), keys(&["x", "a", "c"]));
    }

    #[test]
    fn applying_hides_and_reorders() {
        let raw = vec![cat("a"), cat("b"), cat("c")];
        let shown = apply_home_catalogs(raw, &prefs(&["c", "b", "a"], &["b"]));
        let got: Vec<&str> = shown.iter().map(|c| c.key.as_str()).collect();
        assert_eq!(got, vec!["c", "a"]);
    }

    #[test]
    fn the_default_applies_as_itself() {
        let raw = vec![cat("a"), cat("b")];
        assert_eq!(apply_home_catalogs(raw.clone(), &HomeCatalogPrefs::default()), raw);
    }

    #[test]
    fn a_write_is_authoritative_for_present_keys_and_keeps_orphans() {
        let stored = prefs(&["gone-order", "b", "a"], &["gone-hidden", "a"]);
        let present = keys(&["a", "b"]);
        // The screen shows a before b and both switched on: a is unhidden, the
        // orphans keep their recorded state for a revival.
        let merged = merged_prefs(&stored, &present, keys(&["b", "a"]), Vec::new());
        assert_eq!(merged.order, keys(&["b", "a", "gone-order"]));
        assert_eq!(merged.hidden, keys(&["gone-hidden"]));
    }

    #[test]
    fn returning_to_the_default_says_nothing() {
        // The stored canonical record (Reset's empty write) says nothing too, even
        // though its empty order is not the present list spelled out.
        assert!(says_nothing(&HomeCatalogPrefs::default(), &keys(&["a", "b"])));
        let present = keys(&["a", "b"]);
        let merged = merged_prefs(&prefs(&["b", "a"], &["a"]), &present, keys(&["a", "b"]), Vec::new());
        assert!(says_nothing(&merged, &present));
        // ...unless an orphan would be dropped by the canonical empty record.
        let merged = merged_prefs(&prefs(&["gone"], &[]), &present, keys(&["a", "b"]), Vec::new());
        assert!(!says_nothing(&merged, &present));
    }

    #[test]
    fn prefs_load_default_and_round_trip_through_the_shim() {
        // Each test builds its own temp store (the shim account tests' pattern): no
        // process-wide store is installed. The fake backend's two catalogues are the
        // whole world here.
        let dir = std::env::temp_dir().join(format!(
            "nuvio-catalog-prefs-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let store = plx_nuvio_store::Store::open_at(&dir.join("t.redb")).unwrap();
        let shim = crate::shim_pms::Shim::new(
            Arc::new(FakeBackend),
            crate::shim_core::Config { store: Some(Arc::clone(&store)), ..Default::default() },
        );
        assert!(shim.home_catalog_prefs().is_default());
        let raw_keys = |s: &crate::shim_pms::Shim| s.catalog_list().iter().map(|c| c.key.clone()).collect::<Vec<_>>();
        assert_eq!(raw_keys(&shim), keys(&["fake/movie/top", "fake/series/top"]));

        // Reverse the order and hide the series catalogue.
        let gen = shim.content_generation();
        assert!(shim.set_home_catalog_prefs(
            keys(&["fake/series/top", "fake/movie/top"]),
            keys(&["fake/series/top"]),
        ));
        assert_eq!(
            shim.home_catalog_prefs(),
            prefs(&["fake/series/top", "fake/movie/top"], &["fake/series/top"])
        );
        assert_eq!(raw_keys(&shim), keys(&["fake/movie/top"]), "the hidden catalogue leaves Home");
        assert!(shim.content_generation() > gen, "a write moves the generation the app polls");

        // Reset (the empty write) returns to the addon order with nothing hidden.
        assert!(shim.set_home_catalog_prefs(Vec::new(), Vec::new()));
        assert!(shim.home_catalog_prefs().is_default());
        assert_eq!(raw_keys(&shim), keys(&["fake/movie/top", "fake/series/top"]));
    }
}
