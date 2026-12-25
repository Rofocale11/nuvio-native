//! Settings ▸ Addons must not perform IO on the frame thread.
//!
//! The upstream `AddonControl` seam is synchronous (`installed()` -> `bool`, `set_enabled()` ->
//! `bool`). The old fork used it directly from the screen's key handler, which put a full
//! `AddonSet` clone, a `nuvio-session.json` write and — worst — five `nuvio.redb` table
//! clear+commit cycles (each an exclusive write transaction and an fsync) on the frame thread.
//! Profiles already solved this class of bug by moving the writes to a worker; addons had no
//! such wrapper.
//!
//! This module keeps a small, frame-safe cached view of `(url, name, enabled)`. Reads clone that
//! vector under a short mutex — no registry, no manifest clone, no IO. A toggle flips the cached
//! row optimistically so the screen's immediate `rebuild()` shows the press, then performs the
//! durable work (backend replace, account prefs write, cache invalidation, warm) on an
//! application worker. `refresh()` is called from the account sink when a profile replaces the
//! whole addon set off-frame.
//!
//! Recorded in `docs/nuvio/MERGE-AUDIT.md`.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use plx_base::eventlog::log;
use plx_plex::plex::nuvio::HomeCatalogRow;

type Row = (String, String, bool);

/// The frame-safe Home catalogues view (Settings > Home catalogues), in the same
/// cached-view pattern as the addon rows above: reads clone under a short mutex,
/// writes flip optimistically and persist on a worker. `raw_order` is the addon
/// order the effective order is laid over, kept so an optimistic write can say
/// whether it landed back at the default.
#[derive(Clone, Default)]
struct CatalogView {
    rows: Vec<HomeCatalogRow>,
    custom: bool,
    raw_order: Vec<String>,
}

struct CatalogShared {
    view: Mutex<CatalogView>,
    shim: Arc<plx_pmsshim::shim_pms::Shim>,
    backend: Arc<plx_pmsshim::AddonBackend>,
    /// Serialises catalogue writes (persist + authoritative re-lay-out) so two
    /// rapid writes cannot land out of order: a worker that finds itself stale
    /// under this lock drops its snapshot instead of overwriting the newer press.
    write_lock: Mutex<()>,
    /// The newest write's sequence, bumped per accepted `set_home_catalogs`.
    write_seq: AtomicU64,
}

fn catalog_view_of(
    set: &plx_stremio::AddonSet,
    prefs: &plx_pmsshim::shim_catalog_prefs::HomeCatalogPrefs,
) -> CatalogView {
    // (key, bare title, addon name) in addon order — the shim's own rows over the
    // GIVEN set (never a backend snapshot): a view rebuilt for an incoming set,
    // before it replaces the live one, must row the incoming catalogues, not the
    // outgoing set's. The title words exactly as the shim words it and the addon
    // line is the manifest's display name, never re-derived here.
    let infos = plx_pmsshim::shim_backend::home_view_rows_of(set);
    let raw_order: Vec<String> = infos.iter().map(|(key, _, _)| key.clone()).collect();
    let order = plx_pmsshim::shim_catalog_prefs::effective_order(&raw_order, prefs);
    let by_key: std::collections::HashMap<&str, &(String, String, String)> =
        infos.iter().map(|row| (row.0.as_str(), row)).collect();
    let rows = order
        .iter()
        .filter_map(|key| by_key.get(key.as_str()))
        .map(|(key, title, addon)| HomeCatalogRow {
            key: key.clone(),
            title: title.clone(),
            addon: addon.clone(),
            shown: !prefs.hides(key),
        })
        .collect();
    // Custom is the shim's own definition (`says_nothing` over the raw order), so
    // the root row, the cache and the shim's canonicalisation never disagree.
    let custom = !plx_pmsshim::shim_catalog_prefs::says_nothing(prefs, &raw_order);
    CatalogView { rows, custom, raw_order }
}

/// Lay `shared`'s view out again over `set` and the shim's current prefs record.
/// Off-frame only (account sink, toggle/boot workers): the prefs read is IO.
fn store_catalog_view(shared: &CatalogShared, set: &plx_stremio::AddonSet) {
    let view = catalog_view_of(set, &shared.shim.home_catalog_prefs());
    if let Ok(mut held) = shared.view.lock() {
        *held = view;
    }
}

fn catalog_shared(
    backend: Arc<plx_pmsshim::AddonBackend>,
    shim: Arc<plx_pmsshim::shim_pms::Shim>,
) -> Arc<CatalogShared> {
    let view = catalog_view_of(&backend.snapshot(), &shim.home_catalog_prefs());
    Arc::new(CatalogShared {
        view: Mutex::new(view),
        shim,
        backend,
        write_lock: Mutex::new(()),
        write_seq: AtomicU64::new(0),
    })
}

fn view_of(set: &plx_stremio::AddonSet) -> Vec<Row> {
    set.addons
        .iter()
        .map(|a| {
            let name = a.display_name.clone().unwrap_or_else(|| a.manifest.name.clone());
            (a.transport_url.clone(), name, !a.disabled)
        })
        .collect()
}

/// The registered control's view, replaceable at `register`: the old OnceLock
/// silently ignored a second registration, leaving `refresh` writing the first
/// control's view while the live control read its own — a permanently stale
/// Settings > Addons list. Replace-on-register keeps exactly one current view.
static VIEW: Mutex<Option<Arc<Mutex<Vec<Row>>>>> = Mutex::new(None);

/// The registered control's catalogues state, replaceable at `register` beside
/// [`VIEW`], for the same reason: one current state, refreshed by `refresh`.
static CATALOG_SHARED: Mutex<Option<Arc<CatalogShared>>> = Mutex::new(None);

/// Refresh the frame-safe view after an off-frame replacement of the whole set (account sink).
pub(crate) fn refresh(set: &plx_stremio::AddonSet) {
    let view = VIEW.lock().unwrap_or_else(|e| e.into_inner()).clone();
    if let Some(view) = view {
        if let Ok(mut rows) = view.lock() {
            *rows = view_of(set);
        }
    }
    // The catalogues view follows the set: laid out over the GIVEN set (callers
    // refresh before `replace`, so a backend snapshot would still describe the
    // outgoing set) under the now-active profile's preferences (the account worker
    // seats that profile before the sink, so the prefs read names the incoming
    // profile). `refresh` runs off-frame, like the set replacement it follows.
    let shared = CATALOG_SHARED.lock().unwrap_or_else(|e| e.into_inner()).clone();
    if let Some(shared) = shared {
        store_catalog_view(&shared, set);
    }
}

/// Register the control. Called at boot with the durable backend already resolved; the initial
/// snapshot here is boot work, not frame work.
pub(crate) fn register(backend: Arc<plx_pmsshim::AddonBackend>, shim: Arc<plx_pmsshim::shim_pms::Shim>) {
    let view = Arc::new(Mutex::new(view_of(&backend.snapshot())));
    *VIEW.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::clone(&view));
    let catalogs = catalog_shared(Arc::clone(&backend), Arc::clone(&shim));
    *CATALOG_SHARED.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::clone(&catalogs));
    plx_plex::plex::nuvio::register_addon_control(Arc::new(Ctl {
        backend,
        shim,
        view,
        catalogs,
    }));
}

struct Ctl {
    backend: Arc<plx_pmsshim::AddonBackend>,
    shim: Arc<plx_pmsshim::shim_pms::Shim>,
    view: Arc<Mutex<Vec<Row>>>,
    catalogs: Arc<CatalogShared>,
}

impl plx_plex::plex::nuvio::AddonControl for Ctl {
    fn installed(&self) -> Vec<Row> {
        // a short lock over a small cached vector. The old implementation read the
        // shim's global RwLock and cloned every manifest here, on the frame thread.
        self.view.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn set_enabled(&self, key: String, enabled: bool) -> bool {
        // Optimistic flip: the screen rebuilds from `installed()` on this same key press, so the
        // toggle must read back as pressed without waiting for the worker.
        {
            let mut rows = self.view.lock().unwrap_or_else(|e| e.into_inner());
            let Some(row) = rows.iter_mut().find(|(url, _, _)| url == &key) else {
                return false;
            };
            row.2 = enabled;
        }

        let backend = Arc::clone(&self.backend);
        let shim = Arc::clone(&self.shim);
        let view = Arc::clone(&self.view);
        let catalogs = Arc::clone(&self.catalogs);
        let k = key.clone();
        plx_base::eventlog::log("nuvio: addon toggle on worker");
        let queued = plx_base::task::spawn("nuvio-addon-toggle", move || {
            // Copy-on-write: mutate an owned copy, then replace the shared set with it.
            let mut set = (*backend.snapshot()).clone();
            let mut found = false;
            for a in set.addons.iter_mut() {
                if a.transport_url == k {
                    a.disabled = !enabled;
                    found = true;
                }
            }
            if !found {
                // Undo the optimistic flip: the key no longer names an installed addon.
                if let Ok(mut rows) = view.lock() {
                    if let Some(row) = rows.iter_mut().find(|(url, _, _)| url == &k) {
                        row.2 = !enabled;
                    }
                }
                log(&format!("nuvio: addon toggle refused — {k} is not installed"));
                return;
            }
            // The catalogues view follows the set being replaced (built over the
            // incoming set, so refresh-before-replace is correct): a disabled
            // addon's catalogues leave the page with the addon.
            store_catalog_view(&catalogs, &set);
            backend.replace(set);
            shim.account.set_addon_enabled(&k, enabled);
            shim.addons_changed();
            shim.warm();
        });
        if queued.is_none() {
            // The OS refused a worker; never leave the cached view claiming a change that did not
            // happen. The screen will rebuild from the restored value on the next poll.
            if let Ok(mut rows) = self.view.lock() {
                if let Some(row) = rows.iter_mut().find(|(url, _, _)| url == &key) {
                    row.2 = !enabled;
                }
            }
            log("nuvio: addon toggle refused — no worker thread available");
            return false;
        }
        true
    }

    fn home_catalogs(&self) -> Vec<HomeCatalogRow> {
        self.catalogs.view.lock().unwrap_or_else(|e| e.into_inner()).rows.clone()
    }

    fn home_catalogs_custom(&self) -> bool {
        self.catalogs.view.lock().unwrap_or_else(|e| e.into_inner()).custom
    }

    fn home_catalog_snapshot(&self) -> (Vec<HomeCatalogRow>, bool) {
        let view = self.catalogs.view.lock().unwrap_or_else(|e| e.into_inner());
        (view.rows.clone(), view.custom)
    }

    fn set_home_catalogs(&self, order: Vec<String>, hidden: Vec<String>) -> bool {
        // Optimistic, in the set_enabled pattern: the screen rebuilds from
        // `home_catalogs()` on this same press, so the drop/toggle must read back
        // at once. The durable write (and the authoritative re-lay-out) follow on
        // a worker; a refused spawn restores the held view.
        let previous = {
            let mut view = self.catalogs.view.lock().unwrap_or_else(|e| e.into_inner());
            let reset = order.is_empty() && hidden.is_empty();
            // An empty Reset write still goes through with no rows (it clears an
            // orphan-only record); any other write over no rows names nothing.
            if view.rows.is_empty() && !reset {
                return false;
            }
            let previous = view.clone();
            if reset {
                // Reset: back to the addon order, everything shown.
                let raw = view.raw_order.clone();
                view.rows.sort_by_key(|row| raw.iter().position(|k| k == &row.key).unwrap_or(usize::MAX));
                for row in &mut view.rows {
                    row.shown = true;
                }
                view.custom = false;
            } else {
                view.rows.sort_by_key(|row| order.iter().position(|k| k == &row.key).unwrap_or(usize::MAX));
                for row in &mut view.rows {
                    row.shown = !hidden.iter().any(|k| k == &row.key);
                }
                // The shim's one definition, over the write as sent (orphans it
                // cannot name ride along in the stored record and are the worker's
                // authoritative re-lay-out to judge, below).
                let supplied = plx_pmsshim::shim_catalog_prefs::HomeCatalogPrefs {
                    order: order.clone(),
                    hidden: hidden.clone(),
                };
                view.custom =
                    !plx_pmsshim::shim_catalog_prefs::says_nothing(&supplied, &view.raw_order);
            }
            previous
        };
        // This write's sequence, taken after the optimistic flip: a worker that
        // finds a newer sequence under the write lock drops its snapshot instead
        // of overwriting the newer press (writers are full order+hidden snapshots).
        let seq = self.catalogs.write_seq.fetch_add(1, Ordering::SeqCst) + 1;

        let shim = Arc::clone(&self.shim);
        let shared = Arc::clone(&self.catalogs);
        plx_base::eventlog::log("nuvio: home catalogues write on worker");
        let queued = plx_base::task::spawn("nuvio-home-catalogues", move || {
            let _gate = shared.write_lock.lock().unwrap_or_else(|e| e.into_inner());
            if shared.write_seq.load(Ordering::SeqCst) != seq {
                return;
            }
            if !shim.set_home_catalog_prefs(order, hidden) {
                log("nuvio: home catalogues write was not stored (see shim log)");
            }
            // The shim's record is now the truth: re-lay the view over it, so an
            // optimistic custom/orphan nuance never outlives the write. Skipped
            // while a profile switch hold is up: the sink's own refresh (over the
            // incoming set, before its replace) already stored the correct view,
            // and recomputing here from the still-outgoing backend snapshot would
            // overwrite it with outgoing rows under the new profile's prefs.
            if !shim.switching_profiles() {
                store_catalog_view(&shared, &shared.backend.snapshot());
            }
        });
        if queued.is_none() {
            if let Ok(mut view) = self.catalogs.view.lock() {
                *view = previous;
            }
            log("nuvio: home catalogues write refused — no worker thread available");
            return false;
        }
        true
    }

    fn sync(&self) -> bool {
        // the documented Nuvio API reads addons with a table GET; the RPC form is
        // a full-replace PUSH that deletes omitted addons and must never be used from this action.
        // One cheap fingerprint read decides whether to re-pull manifests or just refresh shelves.
        let shim = Arc::clone(&self.shim);
        plx_base::eventlog::log("nuvio: addon sync queued on worker");
        plx_base::task::spawn("nuvio-addon-sync", move || {
            let Some(fp) = shim.account.account_addons_fingerprint() else {
                plx_base::eventlog::log(
                    "nuvio: addon sync — account unreachable, keeping the cached set",
                );
                return;
            };
            let changed = shim.store()
                .and_then(|s| s.get(plx_nuvio_store::Table::InstallPrefs, "account_addons_fp"))
                .is_some_and(|old| old != fp.as_bytes());
            if changed {
                plx_base::eventlog::log("nuvio: addon sync — cloud set changed, reloading");
                // The seated profile, not the first: `load_profile(None)` here reinstalled
                // profile 1's set on a secondary profile, so Sync could never apply a
                // share-main-addons flip made account-side.
                shim.account.reload_seated_profile();
            } else {
                plx_base::eventlog::log("nuvio: addon sync — unchanged, refreshing catalogs");
                shim.refresh_catalogs();
            }
        })
        .is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use plx_plex::plex::nuvio::AddonControl;

    /// The regression pin: the old inline `Ctl` read the shim's global RwLock and cloned every
    /// manifest in `installed()`, and performed five redb clear+commit cycles in `set_enabled()`.
    /// Both ran inside the screen's key handler. `FrameScope` makes `#[cfg(test)]`
    /// `assert_may_block` panic if a guarded IO call is restored on this path.
    #[test]
    fn addon_control_does_no_io_on_the_frame_thread() {
        let mut set = plx_stremio::AddonSet::default();
        set.addons.push(plx_stremio::addons::builtin_cinemeta());
        let key = set.addons[0].transport_url.clone();
        let backend = Arc::new(plx_pmsshim::AddonBackend::new(set));
        // testscratch, not a hand-rolled temp dir: the check wrapper fails a
        // binary that leaves anything in its private TMPDIR, and this dir's
        // redb outlives the test on the workers it spawned.
        let dir = plx_base::testscratch::process_dir("nuvio-addon-ctl-test");
        let shim = Arc::new(plx_pmsshim::shim_pms::Shim::new(
            Arc::clone(&backend) as Arc<dyn plx_pmsshim::Backend>,
            plx_pmsshim::Config {
                store: Some(plx_nuvio_store::Store::open_at(&dir.join("t.redb")).unwrap()),
                ..Default::default()
            },
        ));
        let ctl = Ctl {
            backend: Arc::clone(&backend),
            catalogs: catalog_shared(Arc::clone(&backend), Arc::clone(&shim)),
            shim: Arc::clone(&shim),
            view: Arc::new(Mutex::new(view_of(&backend.snapshot()))),
        };

        let _frame = plx_base::task::FrameScope::enter();
        assert_eq!(ctl.installed().len(), 1);

        // The Home catalogues view reads the same cached way: Cinemeta's catalogues
        // stand in addon order, nothing custom recorded, and a write flips the cache
        // before its worker persists. (Before the addon toggle below: disabling the
        // only catalogue addon rightly empties this view, which would race these
        // assertions.)
        let rows = ctl.home_catalogs();
        assert!(!rows.is_empty(), "Cinemeta carries Home catalogues");
        assert!(rows.iter().all(|r| r.shown));
        assert!(rows.iter().all(|r| r.addon == "Cinemeta"), "every row names its addon: {rows:?}");
        assert!(!ctl.home_catalogs_custom());
        let keys: Vec<String> = rows.iter().map(|r| r.key.clone()).collect();
        let mut reversed = keys.clone();
        reversed.reverse();
        assert!(ctl.set_home_catalogs(reversed, vec![keys[0].clone()]));
        let after = ctl.home_catalogs();
        assert_eq!(after[0].key, *keys.last().unwrap(), "the reversed write reads back at once");
        let last = after.last().unwrap();
        assert_eq!(last.key, keys[0]);
        assert!(!last.shown, "the hidden catalogue keeps its place, switched off");
        assert!(after[..after.len() - 1].iter().all(|r| r.shown));

        // And the worker lands it durably: the shim's record holds the write and
        // the authoritative cache reads custom, whoever won the spawn race.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while shim.home_catalog_prefs().hidden != vec![keys[0].clone()] {
            assert!(std::time::Instant::now() < deadline, "the catalogue worker did not persist");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(ctl.home_catalogs_custom(), "the landed record reads custom");

        assert!(ctl.set_enabled(key, false));
        // The cached view flips before the worker returns, so the screen's immediate rebuild
        // still shows the press; durable state follows on the worker.
        assert!(!ctl.installed()[0].2);

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !backend.snapshot().addons[0].disabled {
            assert!(std::time::Instant::now() < deadline, "the toggle worker did not commit");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }
}

#[cfg(test)]
mod view_invariants_tests {
    use super::*;
    use plx_plex::plex::nuvio::AddonControl;

    fn make_ctl(label: &str) -> (Ctl, Arc<plx_pmsshim::AddonBackend>, Arc<plx_pmsshim::shim_pms::Shim>) {
        let mut set = plx_stremio::AddonSet::default();
        set.addons.push(plx_stremio::addons::builtin_cinemeta());
        let backend = Arc::new(plx_pmsshim::AddonBackend::new(set));
        let dir = plx_base::testscratch::process_dir(label);
        let shim = Arc::new(plx_pmsshim::shim_pms::Shim::new(
            Arc::clone(&backend) as Arc<dyn plx_pmsshim::Backend>,
            plx_pmsshim::Config {
                store: Some(plx_nuvio_store::Store::open_at(&dir.join("t.redb")).unwrap()),
                ..Default::default()
            },
        ));
        let ctl = Ctl {
            backend: Arc::clone(&backend),
            catalogs: catalog_shared(Arc::clone(&backend), Arc::clone(&shim)),
            shim: Arc::clone(&shim),
            view: Arc::new(Mutex::new(view_of(&backend.snapshot()))),
        };
        (ctl, backend, shim)
    }

    fn wait<F: Fn() -> bool>(what: &str, check: F) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !check() {
            assert!(std::time::Instant::now() < deadline, "{what}");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    #[test]
    fn reset_restores_addon_order_and_empty_writes_are_refused() {
        let _g = plx_base::testlock::serial();
        let (ctl, _backend, shim) = make_ctl("nuvio-addons-reset");
        let keys: Vec<String> = ctl.home_catalogs().iter().map(|r| r.key.clone()).collect();
        assert!(keys.len() >= 2);
        assert!(ctl.set_home_catalogs(vec![keys[1].clone(), keys[0].clone()], vec![keys[0].clone()]));
        wait("the reorder persists", || shim.home_catalog_prefs().hidden == vec![keys[0].clone()]);
        assert!(ctl.set_home_catalogs(Vec::new(), Vec::new()));
        let reset = ctl.home_catalog_snapshot();
        assert!(!reset.1, "reset is not a custom record");
        assert_eq!(reset.0[0].key, keys[0], "reset returns to addon order");
        assert!(reset.0.iter().all(|r| r.shown), "reset shows every catalogue");
        wait("the reset persists", || shim.home_catalog_prefs().is_default());

        // An empty catalogue view refuses a non-reset write but accepts a reset.
        let mut set = plx_stremio::AddonSet::default();
        set.addons.push(plx_stremio::model::Addon {
            transport_url: "https://no-catalogs.example".into(),
            manifest: plx_stremio::model::Manifest { id: "x".into(), name: "X".into(), ..Default::default() },
            disabled: false,
            display_name: None,
        });
        let backend = Arc::new(plx_pmsshim::AddonBackend::new(set));
        let dir = plx_base::testscratch::process_dir("nuvio-addons-empty");
        let shim = Arc::new(plx_pmsshim::shim_pms::Shim::new(
            Arc::clone(&backend) as Arc<dyn plx_pmsshim::Backend>,
            plx_pmsshim::Config {
                store: Some(plx_nuvio_store::Store::open_at(&dir.join("t.redb")).unwrap()),
                ..Default::default()
            },
        ));
        let empty_ctl = Ctl {
            backend: Arc::clone(&backend),
            catalogs: catalog_shared(Arc::clone(&backend), Arc::clone(&shim)),
            shim,
            view: Arc::new(Mutex::new(view_of(&backend.snapshot()))),
        };
        assert!(empty_ctl.home_catalogs().is_empty());
        assert!(!empty_ctl.set_home_catalogs(vec!["a".into()], Vec::new()), "no rows to name");
        assert!(empty_ctl.set_home_catalogs(Vec::new(), Vec::new()), "reset is still accepted");
    }

    #[test]
    fn disabling_the_catalogue_addon_empties_the_view_and_refresh_updates_both_views() {
        let _g = plx_base::testlock::serial();
        let (ctl, backend, _shim) = make_ctl("nuvio-addons-disable");
        let key = backend.snapshot().addons[0].transport_url.clone();
        assert!(!ctl.home_catalogs().is_empty());
        assert!(ctl.set_enabled(key, false));
        wait("the toggle worker commits", || backend.snapshot().addons[0].disabled);
        wait("the disabled addon's catalogues leave the view", || ctl.home_catalogs().is_empty());
        assert!(ctl.set_enabled("https://not-installed.example".into(), true) == false);

        // refresh() updates the live VIEW and CATALOG_SHARED from the given set.
        let mut set = plx_stremio::AddonSet::default();
        set.addons.push(plx_stremio::addons::builtin_cinemeta());
        set.addons[0].disabled = true;
        plx_plex::plex::nuvio::register_addon_control(Arc::new(Ctl {
            backend: Arc::clone(&backend),
            catalogs: Arc::clone(&ctl.catalogs),
            shim: Arc::clone(&ctl.shim),
            view: Arc::clone(&ctl.view),
        }));
        *VIEW.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::clone(&ctl.view));
        *CATALOG_SHARED.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::clone(&ctl.catalogs));
        refresh(&set);
        assert_eq!(plx_plex::plex::nuvio::installed_addons()[0].2, false, "refresh updates the addon view");
        assert!(ctl.home_catalogs().is_empty(), "refresh updates the catalogues view over the given set");
    }

    #[test]
    fn rapid_catalogue_writes_keep_only_the_newest() {
        let _g = plx_base::testlock::serial();
        let (ctl, _backend, shim) = make_ctl("nuvio-addons-race");
        let keys: Vec<String> = ctl.home_catalogs().iter().map(|r| r.key.clone()).collect();
        assert!(keys.len() >= 2);
        assert!(ctl.set_home_catalogs(vec![keys[1].clone(), keys[0].clone()], Vec::new()));
        assert!(ctl.set_home_catalogs(vec![keys[0].clone(), keys[1].clone()], vec![keys[1].clone()]));
        wait("the newest write wins", || shim.home_catalog_prefs().hidden == vec![keys[1].clone()]);
        assert_eq!(shim.home_catalog_prefs().order, vec![keys[0].clone(), keys[1].clone()]);
    }
}
