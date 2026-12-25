//! **NuvioNative boot**: start the in-process PMS shim (`plx_pmsshim`) over the user's Stremio
//! addons and install it as the app's one server (`plx_base::local_server`), before anything asks
//! for a server or for plex.tv. See `docs/nuvio/ARCHITECTURE.md`.
//!
//! - Every Nuvio Native record (TV addons included) lives in ONE `nuvio.redb`; host addons fall back
//!   to `<data>/addons.json` (`plx_stremio::AddonSet`'s format); Cinemeta + OpenSubtitles
//!   when there is none.
//! - `<runtime dir>/nuvio-import/nuvio-import.json` (written by `tools/nv-import-nuvio.mjs` from the user's Nuvio
//!   install) replaces that set once, is persisted, then deleted.
//! - The shim's watch state, key table, account session and local settings live in the same
//!   `<data>/shim/nuvio.redb`. `<data>` survives an app reinstall only when a persistent writable
//!   directory is available; Developer Mode's last fallback is `/tmp`, so durability across a
//!   reboot depends on which `nuvio_data_dir()` candidate the set grants.
//! - Streams are probed with the bundled FFmpeg at play time ([`prober`]).
//! - Torrents play through a Stremio-compatible streaming server: `<data>/settings.json`'s
//!   `torrentServer`, else an explicitly enabled (`enableTorrents`) local scan.
//!
//! Never logs an addon URL: Nuvio/AIOStreams URLs embed credentials. Hosts at most.

use plx_base::eventlog::log;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::sync::atomic::{AtomicBool, Ordering};

// the synthetic debug mode is a fork-owned child module; the upstream file
// only gains this declaration and the small routed branches below.
mod nuvio_debug;

/// The loopback port the shim prefers. Fixed so the server's origin is the same every boot (the
/// session and the per-server caches key on it); any free port if it is taken.
const PORT: u16 = 32_420;

static HANDLE: OnceLock<plx_pmsshim::Handle> = OnceLock::new();
/// Latched by `boot()` so the boot gate can ask ONCE without a second trigger read.
static SYNTHETIC: AtomicBool = AtomicBool::new(false);

/// a sealed boot (`nuviofake` OR `nuviolive`) takes the dev-PMS identity path
/// instead of the Nuvio account sign-in, so an agent reaches Home with no account in the way.
pub(crate) fn synthetic_boot() -> bool { SYNTHETIC.load(Ordering::Relaxed) }

/// called in `app::boot` BEFORE `session::load`, so even the canonical session
/// reads the private empty store instead of the household's. `nuvio::boot()` then reuses it.
/// Both debug modes are sealed; the live one serves real addons/TMDB into that private store.
pub(crate) fn prepare_store() {
    let synthetic = nuvio_debug::mode().sealed();
    SYNTHETIC.store(synthetic, Ordering::Relaxed);
    if synthetic {
        match plx_nuvio_store::install_ephemeral() {
            Ok(_) => log("nuvio: SYNTHETIC private redb store — household records untouched"),
            Err(e) => log(&format!("nuvio: synthetic store unavailable: {e}")),
        }
    }
}

/// the persisted P2P switch, mirrored into a plain atomic for the frame thread.
/// Screens ask for it before the shim exists (and on controlled boots with no shim at all), so the
/// fallback must never read redb or load the engine from the frame loop. Boot seeds it from the
/// Settings record; the storage worker updates it alongside the shim when the user flips the row.
static P2P_FALLBACK: AtomicBool = AtomicBool::new(true);

/// The running shim, for Settings screens that change addons.
#[allow(dead_code)]
pub(crate) fn handle() -> Option<&'static plx_pmsshim::Handle> {
    HANDLE.get()
}

/// the shim bumps this only when an account pull actually merged a resume point.
/// Home polls it and re-reads its hubs once per observed value; the baseline is captured before the
/// first `/hubs`, not when the `App` literal is built, so a merge racing that fetch is not lost.
pub(crate) fn content_generation() -> Option<u64> {
    handle().map(|h| h.shim.content_generation())
}

/// Revalidate the account's cloud shelves (Continue Watching, My List) when the app returns to
/// the foreground. No-op without a signed-in shim; both pulls land on shim workers and bump
/// `content_generation` only when they actually changed something.
pub(crate) fn refresh_account_cloud() {
    if let Some(handle) = handle() {
        handle.shim.refresh_account_cloud();
    }
}

/// the shim bumps this only when a background series-episode revalidation
/// lands fresh meta. The app polls it once a frame; a move while that
/// series' detail page is open owes the page one re-read (its landing
/// applies in place), so a just-aired episode appears without reopening.
pub(crate) fn meta_refresh_generation() -> Option<u64> {
    handle().map(|h| h.shim.meta_refresh_generation())
}

/// the shim bumps this only when the installed addon roles actually change (a profile
/// switch installing its set, a Settings toggle) — unlike `content_generation` above, which
/// also moves on watch merges. The Live TV store reads it each frame as captured input: a
/// move owes a fresh lineup discovery, because the lineup is built from those catalogs.
pub(crate) fn addon_generation() -> Option<u64> {
    handle().map(|h| h.shim.addon_generation())
}

/// A stub backend for the test handle below: the catalog set the test can swap, everything
/// else empty. Gated to the one consumer (`livetv_routing_tests`, sim + play-feed):
/// a plain `#[cfg(test)]` helper is dead code — denied — in configurations without it.
#[cfg(all(test, feature = "sim", feature = "play-feed"))]
struct TestBackend(Arc<std::sync::Mutex<Vec<plx_pmsshim::shim_backend::CatalogInfo>>>);

#[cfg(all(test, feature = "sim", feature = "play-feed"))]
impl plx_pmsshim::shim_backend::Backend for TestBackend {
    fn catalogs(&self) -> Vec<plx_pmsshim::shim_backend::CatalogInfo> {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
    fn catalog_page(
        &self,
        _key: &str,
        _skip: u32,
        _genre: Option<&str>,
    ) -> plx_pmsshim::shim_backend::Fetch<plx_stremio::model::MetaPreview> {
        plx_pmsshim::shim_backend::Fetch::ok(Vec::new(), 1, 1)
    }
    fn search(&self, _query: &str) -> Vec<(plx_pmsshim::shim_backend::CatalogInfo, Vec<plx_stremio::model::MetaPreview>)> {
        Vec::new()
    }
    fn meta(&self, _type_: &str, _id: &str) -> plx_pmsshim::shim_backend::Fetch<plx_stremio::model::Meta> {
        plx_pmsshim::shim_backend::Fetch::ok(Vec::new(), 0, 1)
    }
    fn streams(
        &self,
        _type_: &str,
        _id: &str,
        _deadline: std::time::Duration,
        _on_batch: &mut dyn FnMut(&[plx_stremio::model::Stream]),
    ) -> Vec<plx_stremio::model::Stream> {
        Vec::new()
    }
    fn subtitles(&self, _type_: &str, _id: &str) -> Vec<plx_stremio::model::Subtitle> {
        Vec::new()
    }
}

/// Test-only: install a synthetic shim as the process handle (once per process) so
/// app-level tests drive the real generation captures (`content_generation` /
/// `addon_generation`) instead of the `None` of an unbooted process. The returned catalogs
/// handle swaps the stub set; a swap plus `addons_changed` is a real addon-set install to
/// both generations. Later tests in the process only ever baseline against the installed
/// handle's current generation.
#[cfg(all(test, feature = "sim", feature = "play-feed"))]
pub(crate) fn install_test_handle(
) -> (Arc<plx_pmsshim::shim_pms::Shim>, Arc<std::sync::Mutex<Vec<plx_pmsshim::shim_backend::CatalogInfo>>>) {
    use std::sync::OnceLock as TestOnceLock;
    static TEST_CATALOGS: TestOnceLock<
        Arc<std::sync::Mutex<Vec<plx_pmsshim::shim_backend::CatalogInfo>>>,
    > = TestOnceLock::new();
    if let (Some(handle), Some(catalogs)) = (HANDLE.get(), TEST_CATALOGS.get()) {
        return (handle.shim.clone(), catalogs.clone());
    }
    let catalogs = TEST_CATALOGS
        .get_or_init(|| {
            Arc::new(std::sync::Mutex::new(vec![plx_pmsshim::shim_backend::CatalogInfo {
                key: "a/movie/top".into(),
                title: "Top".into(),
                type_: "movie".into(),
                genres: Vec::new(),
            }]))
        })
        .clone();
    let backend = Arc::new(TestBackend(catalogs.clone()));
    let cfg = plx_pmsshim::Config { synthetic: true, ..Default::default() };
    let handle = plx_pmsshim::start_on(backend, cfg, "127.0.0.1", 0).expect("test shim binds");
    let shim = handle.shim.clone();
    let _ = HANDLE.set(handle);
    (shim, catalogs)
}

/// the live P2P decision for the frame thread. The shim owns the switch once it
/// exists (a Settings change takes effect without a restart); before then the boot-seeded atomic
/// answers, so no screen ever reads redb or loads the engine from the frame loop.
pub(crate) fn p2p_enabled() -> bool {
    handle().map(|h| h.shim.p2p_enabled())
        .unwrap_or_else(|| P2P_FALLBACK.load(Ordering::Relaxed))
}

/// persist the Settings P2P row in the ONE redb store and apply it to the running
/// shim. Called from the preferences executor on the retained storage worker, never the frame
/// thread. The whole `Settings` value is written back to the SAME key, so the two existing fields
/// keep their on-disk shape while an install without `p2pEnabled` gains the ON default. The reply
/// is the durability of the write: an applied-but-unwritten toggle is never reported as saved.
pub(crate) fn set_p2p_enabled(on: bool) -> bool {
    // Through the running shim's injected store (the boot boundary resolved the same
    // Arc), never the process global: pre-boot there is no handle and the write refuses,
    // exactly as when no store was installed.
    let Some(store) = handle().and_then(|h| h.shim.store()) else { return false; };
    let mut settings: Settings = store
        .get(plx_nuvio_store::Table::LocalSettings, "settings")
        .as_deref()
        .and_then(|bytes| serde_json::from_slice(bytes).ok())
        .unwrap_or_default();
    settings.p2p_enabled = on;
    let durable = serde_json::to_vec(&settings)
        .ok()
        .and_then(|bytes| store.put(plx_nuvio_store::Table::LocalSettings, "settings", &bytes).ok())
        .is_some();
    P2P_FALLBACK.store(on, Ordering::Relaxed);
    if let Some(handle) = handle() {
        handle.shim.set_p2p(on, settings.torrent_server.clone());
    }
    durable
}

/// the data root now lives in `plx_base::paths` so the app, the shim and the
/// in-process storage backend all resolve the SAME single redb file without a circular edge.
fn data_dir() -> PathBuf {
    plx_base::paths::nuvio_data_dir()
}

/// an install that predates the Settings P2P row has no `p2pEnabled` key. It
/// defaults ON so existing installs keep the engine-gated torrent behavior they have today; only
/// an explicit write can turn it off. The other two fields keep their exact on-disk spelling.
fn default_p2p_enabled() -> bool { true }

#[derive(serde::Deserialize, serde::Serialize)]
#[serde(default, rename_all = "camelCase")]
struct Settings {
    torrent_server: Option<String>,
    enable_torrents: bool,
    // the Settings P2P switch lives in this same one-redb value; an absent key
    // reads ON (see `default_p2p_enabled`) so an older install keeps its torrents.
    #[serde(default = "default_p2p_enabled")]
    p2p_enabled: bool,
}

// a derived `Default` would set `p2p_enabled: false` and disagree with the serde
// field default, so a fresh install (no redb record and no settings.json) would silently lose
// torrents. The hand-written impl keeps the two doors in agreement: absent key OR absent record
// both mean ON, while the other two fields keep their ordinary derived values.
impl Default for Settings {
    fn default() -> Self {
        Self { torrent_server: None, enable_torrents: false, p2p_enabled: default_p2p_enabled() }
    }
}

/// `{"local_storage": {"installedAddonUrls": "<raw>", ...}, "profile_id": "1"}`.
fn import(file: &Path) -> Option<plx_stremio::AddonSet> {
    let bytes = std::fs::read(file).ok()?;
    let v: serde_json::Value = match serde_json::from_slice(&bytes) {
        Ok(v) => v,
        Err(_) => {
            log("nuvio: import file is not JSON — ignored");
            return None;
        }
    };
    let ls = &v["local_storage"];
    let raw = |k: &str| ls[k].as_str();
    let profile = v["profile_id"].as_str().or_else(|| raw("activeProfileId").map(|s| s.trim_matches('"'))).unwrap_or("1");
    match plx_stremio::AddonSet::from_nuvio_local_storage(
        raw("installedAddonUrls")?,
        raw("installedAddonEnabledStates"),
        raw("installedAddonDisplayNames"),
        raw("addonManifestCacheV2"),
        profile,
    ) {
        Ok(set) => Some(set),
        Err(e) => {
            log(&format!("nuvio: import failed: {e:?}"));
            None
        }
    }
}

fn describe(set: &plx_stremio::AddonSet) -> String {
    set.addons.iter().map(|a| a.manifest.name.as_str()).collect::<Vec<_>>().join(", ")
}

fn save_addons(set: &plx_stremio::AddonSet, path: &Path) -> bool {
    #[cfg(all(target_os = "linux", target_arch = "arm"))]
    {
        let _ = path;
        set.to_json().ok().is_some_and(|payload| plx_os::storage::client::save_nuvio(payload).is_ok())
    }
    #[cfg(not(all(target_os = "linux", target_arch = "arm")))]
    { set.save(path).is_ok() }
}

fn load_addons(path: &Path) -> Option<plx_stremio::AddonSet> {
    #[cfg(all(target_os = "linux", target_arch = "arm"))]
    {
        match plx_os::storage::client::load_nuvio() {
            Ok(Some(payload)) => {
                log("nuvio: addon configuration restored from the single store");
                return plx_stremio::AddonSet::from_json(&payload);
            }
            Err(_) => log("nuvio: addon storage unavailable; retaining import/cache for retry"),
            Ok(None) => (),
        }
        if let Some(set) = plx_stremio::AddonSet::load(path) {
            if save_addons(&set, path) {
                log("nuvio: addon configuration migrated to the single store");
                let _ = std::fs::remove_file(path);
            }
            return Some(set);
        }
        None
    }
    #[cfg(not(all(target_os = "linux", target_arch = "arm")))]
    { plx_stremio::AddonSet::load(path) }
}

/// Start the shim and install it. Call once, after `plx_net::net::global_init`, before the boot
/// reads its token/origin. A failure leaves the app as upstream (it will ask for a Plex sign-in),
/// which is loud enough to notice and never worse than not starting.
pub(crate) fn boot() {
    // `prepare_store` latched this before the session was read. The second read
    // keeps direct callers (host rigs) correct without touching the trigger a second time on TV.
    // one mode decision drives identity, addons and shim config. `Live` is sealed
    // like `Fake` but uses the real addon backend; `Normal` keeps the stored Nuvio sign-in.
    let mode = nuvio_debug::mode();
    let synthetic = mode.sealed();
    SYNTHETIC.store(synthetic, Ordering::Relaxed);
    let data = data_dir();
    let _ = std::fs::create_dir_all(&data);
    let addons_path = data.join("addons.json");
    // The dev shell and native app have different UIDs. A group-writable, non-sticky
    // handoff directory lets the app remove the dev-owned file after a verified store save.
    // Stable's runtime root is sticky /tmp; a file placed directly there cannot be removed.
    let handoff = plx_base::paths::runtime_dir().join("nuvio-import/nuvio-import.json");
    let import_path = if handoff.is_file() { handoff } else {
        plx_base::paths::runtime_dir().join("nuvio-import.json")
    };
    let mut fresh_import = false;
    let mut imported = None;
    // neither debug boot reads the household's imported addon set. Fake ignores
    // it entirely; Live installs its own PUBLIC addon list below. The log must never name the
    // viewer's addons on either path.
    if mode == nuvio_debug::Mode::Normal && import_path.is_file() {
        if let Some(set) = import(&import_path) {
            log(&format!("nuvio: imported {} addon(s) from Nuvio: {}", set.addons.len(), describe(&set)));
            if !save_addons(&set, &addons_path) {
                log("nuvio: could not persist imported addons");
            } else {
                log("nuvio: imported addon configuration persisted");
                if std::fs::remove_file(&import_path).is_err() {
                    log("nuvio: persisted import retained — removal denied");
                }
            }
            fresh_import = true;
            imported = Some(set);
        }
    }
    let set = match mode {
        nuvio_debug::Mode::Fake => plx_stremio::AddonSet::default(),
        nuvio_debug::Mode::Live => nuvio_debug::public_addons(),
        nuvio_debug::Mode::Normal => imported
            .or_else(|| load_addons(&addons_path))
            .unwrap_or_else(plx_stremio::AddonSet::defaults),
    };
    if mode != nuvio_debug::Mode::Fake {
        log(&format!("nuvio: {} addon(s): {}", set.addons.len(), describe(&set)));
    }
    // one store for the whole app. Published before the shim starts so the
    // shim's key table, watch state and account session land in the SAME file as the canonical
    // session record (the storage backend opens it lazily on its first call).
    // a synthetic boot already has a private empty store; never open the real one.
    // The Arc returned here is the one the shim is opened with (below): the boot
    // seam resolves the store once and hands ownership to the shim, instead of the
    // shim re-reading the process-wide handle per component.
    let store: Option<Arc<plx_nuvio_store::Store>> = if synthetic {
        log("nuvio: synthetic store in use — no household records opened");
        match plx_nuvio_store::install_ephemeral() {
            Ok(s) => Some(s),
            Err(e) => {
                log(&format!("nuvio: synthetic store unavailable: {e}"));
                None
            }
        }
    } else {
        match plx_nuvio_store::install_default() {
            Ok(s) => {
                log("nuvio: single redb store opened");
                Some(s)
            }
            Err(e) => {
                log(&format!("nuvio: redb store unavailable: {e}"));
                None
            }
        }
    };
    let settings_path = data.join("settings.json");
    let settings: Settings = store.as_deref()
        .and_then(|s| s.get(plx_nuvio_store::Table::LocalSettings, "settings"))
        .and_then(|b| serde_json::from_slice(&b).ok())
        .or_else(|| {
            // a synthetic boot takes defaults, never the install's P2P/torrent
            // settings file. `config()` below forces P2P off regardless.
            if synthetic { return None; }
            let from_file = std::fs::read(&settings_path).ok().and_then(|b| serde_json::from_slice(&b).ok());
            if let (Some(s), Some(value)) = (store.as_deref(), from_file.as_ref()) {
                if let Ok(bytes) = serde_json::to_vec(value) {
                    let _ = s.put(plx_nuvio_store::Table::LocalSettings, "settings", &bytes);
                }
            }
            from_file
        })
        .unwrap_or_default();
    // A host simulator normally keeps the torrent engine dormant (the seedpipe facade's
    // host posture). The `nuvioengine` trigger opts one boot into starting it, so the P2P Settings
    // gate and the addon stream picker can be exercised against torrent rows on the host.
    #[cfg(all(feature = "sim", feature = "devtriggers"))]
    if plx_base::devtrig::flag("nuvioengine") {
        if plx_stremio::torrentengine::available() || plx_stremio::torrentengine::start_engine() {
            log("torrentengine: host sim engine started (opt-in)");
        } else {
            log("torrentengine: host sim start_engine failed (opt-in)");
        }
    }
    let cfg = plx_pmsshim::Config {
        store: store.clone(),
        data_dir: Some(data.join("shim")),
        torrent_server: settings.torrent_server.clone(),
        // the persisted Settings switch is now authoritative, but the engine is
        // still the only streaming path, so a build whose engine failed to start never lists picks it
        // cannot play. An absent `p2pEnabled` key deserializes ON, preserving today's behavior.
        p2p_enabled: settings.p2p_enabled && plx_stremio::torrentengine::available(),
        ..Default::default()
    };
    // the devtrig choice was latched before the session was read. Fake gets a
    // private empty store; Live keeps the shim's real cache path inside that private store.
    let cfg = nuvio_debug::config(cfg, mode);
    // the same decision is the frame-thread fallback until the shim is published.
    P2P_FALLBACK.store(cfg.p2p_enabled, Ordering::Relaxed);
    let selection = nuvio_debug::select(set, mode);
    let backend = selection.backend.clone();
    let addons = selection.addons.clone();
    let started = plx_pmsshim::start(backend.clone(), cfg.clone(), PORT).or_else(|_| plx_pmsshim::start(backend.clone(), cfg, 0));
    let handle = match started {
        Ok(h) => h,
        Err(e) => {
            log(&format!("nuvio: shim failed to start: {e}"));
            return;
        }
    };
    // Nuvio-only switch — in Auto, DTS/TrueHD/Opus that this TV cannot decode
    // are converted by the app to stereo 48 kHz PCM instead of refused. Upstream Plex builds do
    // not call this, so their behavior is untouched across merges.
    plx_os::devcaps::fork_enable_auto_convert();
    handle.shim.probes.set_prober(prober());
    // The trailer publish gate gets the bounded head probe (see `head_prober`): its verdicts
    // carry the run's elapsed for the slow-pair demotion, and never enter the movie cache.
    handle.shim.probes.set_head_prober(head_prober());
    // A torrent's probe is the 10 s on a 4K remux (container header + tail cues, fetched from the
    // swarm), re-paid on every relaunch because the payload is tmpfs. The verdict itself is a few
    // KB and cannot go stale (an infohash fixes the bytes), so it persists beside the swarm state —
    // the same ladder the engine uses, first writable rung.
    if let Some(dir) = plx_base::paths::p2p_state_candidates()
        .into_iter()
        .find(|d| std::fs::create_dir_all(d).is_ok())
    {
        handle.shim.probes.attach(dir.join(plx_pmsshim::shim_probe::PROBE_CACHE_FILE));
    }
    // The DASH gate's second question: can each trailer track be read at its END? googlevideo
    // serves some signed URLs only up to a prefix, and such a pair passes the probe and then fails
    // mid-playback (see `Shim::trailer_tracks_reachable`).
    handle.shim.set_trailer_reacher(trailer_reacher());
    // Prime the trailer resolver now (visitor token, background thread): the
    // viewer is still on Home, so the first trailer click finds a warm token
    // instead of paying the probe inside its own latency. Fake
    // boots stay network-free and deterministic, so they never prime; Live is
    // sealed but network-real and primes like Normal.
    if mode != nuvio_debug::Mode::Fake {
        handle.shim.prime_trailer_decipher();
    }
    // DTS/TrueHD/Opus are converted by the app in Auto when this TV has no
    // native path, so the shim's stream ranking must not mark those tracks unplayable.
    handle.shim.set_audio_codecs(
        plx_os::devcaps::caps().audio.split(',')
            .map(str::to_string)
            .chain(plx_os::devcaps::auto_convert_codecs().map(str::to_string))
            .collect::<Vec<_>>()
    );
    plx_base::local_server::set(handle.origin(), handle.token.clone(), plx_pmsshim::MACHINE_ID.to_string());
    log(&format!("nuvio: shim serving on {}", handle.origin()));
    let shim = handle.shim.clone();
    // A Nuvio sign-in (the QR screen) or a profile pick hands its addons over here.
    // no account sink under fake content — a profile pick must not replace the
    // fixed catalog with the household's addon set.
    if let Some(addons) = addons.clone() {
        let (backend, shim, path) = (addons, shim.clone(), addons_path.clone());
        shim.clone().account.set_sink(Arc::new(move |set: plx_stremio::AddonSet| {
            log(&format!("nuvio: account addons: {}", describe(&set)));
            let saved = save_addons(&set, &path);
            if !saved {
                log("nuvio: could not persist account addons");
            }
            // keep the frame-safe Settings view in step with an off-frame
            // replacement. The view lives in the fork-owned nuvio_addons child module; refresh
            // before `replace` takes ownership of the set.
            crate::app::nuvio_addons::refresh(&set);
            backend.replace(set);
            shim.addons_changed();
            shim.warm();
            // The in-memory install stands either way this session; the account worker
            // withholds its fingerprint stamp on `false`, so the next boot/Sync probe
            // re-resolves instead of trusting the stale durable file.
            saved
        }));
    }
    // the old fork's addon-enable seam, adapted to this tree's single redb store
    // and `plx_pmsshim` backend. Settings cannot name pmsshim itself, so it reaches the installed
    // addon set through this registered control; a flip replaces the live backend set, records the
    // override in the shim's account prefs, and drops the caches that depended on the old set.
    // Settings > Addons is inert under fake content; there is no addon set to
    // flip and no account preference to record.
    if let Some(addons) = addons.clone() {
        // the whole control moved into a fork-owned child module. Reads now come
        // from a small cached view and the durable writes run on a worker — the former inline
        // implementation put five redb clear+commit cycles on the frame thread on every toggle.
        crate::app::nuvio_addons::register(addons, handle.shim.clone());
    }
    // Settings > Profiles reaches the shim through this seam, the same way
    // Settings > Addons reaches it. No screen may name `pmsshim` itself. A synthetic boot has no
    // account profile to read or write, so the whole control stays unregistered.
    if !synthetic {
        struct Ctl;
        impl plx_plex::plex::nuvio_profiles::ProfileControl for Ctl {
            fn profiles(&self) -> Vec<plx_plex::plex::nuvio_profiles::ProfileView> {
                plx_plex::plex::client_opt().and_then(|c| c.nuvio_profiles()).unwrap_or_default()
            }
            fn avatars(&self) -> Vec<plx_plex::plex::nuvio_profiles::AvatarView> {
                plx_plex::plex::client_opt().and_then(|c| c.nuvio_avatars()).unwrap_or_default()
            }
            fn save(&self, profiles: &[plx_plex::plex::nuvio_profiles::ProfileEditView]) -> bool {
                plx_plex::plex::client_opt().is_some_and(|c| c.nuvio_save_profiles(profiles))
            }
            fn delete(&self, index: u32) -> bool {
                plx_plex::plex::client_opt().is_some_and(|c| c.nuvio_delete_profile(index))
            }
            fn set_pin(&self, index: u32, pin: Option<&str>, current: Option<&str>) -> bool {
                plx_plex::plex::client_opt().is_some_and(|c| c.nuvio_set_pin(index, pin, current))
            }
            fn forgot_pin(&self, index: u32) -> bool {
                plx_plex::plex::client_opt().is_some_and(|c| c.nuvio_forgot_pin(index))
            }
        }
        plx_plex::plex::nuvio_profiles::register_control(std::sync::Arc::new(Ctl));
        // Fill the settings snapshot on a worker; a screen must never do this HTTP itself.
        plx_plex::plex::nuvio_profiles::refresh();
    }
    let _ = HANDLE.set(handle);
    shim.warm();
    // the refresh/fingerprint/torrent worker is account work. A synthetic boot
    // has neither an addon set nor an account session, so it never starts.
    if let Some(addons) = addons {
        // Off the boot path: manifests an import could not carry, and a streaming server on this TV.
        let need_server = settings.enable_torrents && settings.torrent_server.is_none();
        let boot_store = store.clone();
        let _ = plx_base::task::spawn("nuvio-boot", move || {
            // A row whose manifest never arrived is kept, so the user's list survives a flaky
            // addon, as a stub carrying only its name and no catalogs — and the set is what Home
            // and Live TV build from, so nothing would ever ask for it again. That is how the
            // stable install lost its live addons: an import's manifest fetch failed once, every
            // later boot served `catalogs: []`, and Live TV read an empty lineup with no error
            // anywhere. Re-fetch whenever a boot still holds a stub, not only after an import.
            let stubbed = addons.snapshot().addons.iter().any(|a| a.manifest.id.is_empty());
            if stubbed {
                log("nuvio: addon manifest missing — re-fetching the set");
            }
            if fresh_import || stubbed {
                let mut set = (*addons.snapshot()).clone();
                if set.refresh_manifests(std::time::Duration::from_secs(20)) > 0 {
                    let _ = save_addons(&set, &addons_path);
                    // Both cached views follow the recovered set (built over the
                    // incoming set, so refresh-before-replace is correct): without
                    // this the boot-built views keep describing the stub set.
                    crate::app::nuvio_addons::refresh(&set);
                    addons.replace(set);
                    shim.addons_changed();
                    shim.warm();
                }
            }
            // an addon added or deleted in the Nuvio ACCOUNT is invisible to the
            // locally persisted set until we ask. One cheap row read (no manifest fetches): unchanged
            // keeps the warm set and the durable catalog cache; changed re-loads through the same sink
            // path a sign-in or profile pick uses, which clears the caches and re-warms Home.
            if shim.account.signed_in() {
                if let Some(fp) = shim.account.account_addons_fingerprint() {
                    match boot_store.as_deref()
                        .and_then(|s| s.get(plx_nuvio_store::Table::InstallPrefs, "account_addons_fp"))
                    {
                        None => {
                            // First run of this feature: seed the baseline from the set we booted with.
                            if let Some(s) = boot_store.as_deref() {
                                let _ = s.put(plx_nuvio_store::Table::InstallPrefs, "account_addons_fp", fp.as_bytes());
                            }
                        }
                        Some(old) if old != fp.as_bytes() => {
                            log("nuvio: account addons changed — reloading addon set");
                            // The seated profile, not the first: `load_profile(None)` here
                            // reinstalled profile 1's set on a secondary profile and
                            // re-stamped the fingerprint with it.
                            shim.account.reload_seated_profile();
                        }
                        _ => {}
                    }
                }
            }
            if need_server {
                if let Some(s) = plx_stremio::torrent::probe_local_server() {
                    log("nuvio: streaming server found on this device; torrents enabled");
                    shim.set_torrent_server(Some(s));
                }
            }
        });
    }
}

/// The shim's view of `plx_nuvio_probe::probe_url`, with this TV's decode verdicts.
/// the probe used to live in upstream's `media::ff::probe`; it is now the
/// fork-owned plx_nuvio_probe crate so a merge cannot reintroduce the conflict or a second ABI table.
/// The shim's view of a trailer track's byte-offset reach: open `url` at `at` with a PRIVATE
/// transfer (not the one the player's `ACTIVE` holds, so asking never disturbs playback) and
/// report the total size. The shim's deadline is honoured here, not just hinted: a watchdog
/// thread arms the open's private abort handle (published before the first byte by
/// `open_private_with`) and signals it when the deadline passes, so a stalled googlevideo
/// open ends at the shim's bound instead of the transport's defaults. The transport's own
/// low-speed bounds still apply beneath it while the open makes progress.
fn trailer_reacher() -> plx_pmsshim::shim_probe::Reacher {
    Arc::new(|url: &str, at: i64, deadline: std::time::Duration| {
        use std::sync::{Arc as StdArc, Condvar, Mutex};
        #[derive(Clone)]
        enum Arm {
            Pending,
            Open(StdArc<plx_media::curlio::Abort>),
            Done,
        }
        let slot = StdArc::new((Mutex::new(Arm::Pending), Condvar::new()));
        // The deadline is differenced on the base monotonic clock: the one door a
        // non-main thread may read (app/clock is main-thread only), and the wall
        // gate forbids the std spelling anywhere in app/.
        let until_us = plx_base::clock::vclock_us()
            .saturating_add(u64::try_from(deadline.as_micros()).unwrap_or(u64::MAX));
        let watchdog = {
            let slot = StdArc::clone(&slot);
            std::thread::Builder::new()
                .name("trailer-reach-deadline".into())
                .spawn(move || {
                    let (lock, cvar) = &*slot;
                    let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
                    loop {
                        if matches!(*state, Arm::Done) {
                            return;
                        }
                        let left_us = until_us.saturating_sub(plx_base::clock::vclock_us());
                        if left_us == 0 {
                            if let Arm::Open(abort) = &*state {
                                abort.signal();
                            }
                            return;
                        }
                        state = cvar
                            .wait_timeout(state, std::time::Duration::from_micros(left_us))
                            .unwrap_or_else(|e| e.into_inner())
                            .0;
                    }
                })
                .ok()
        };
        let published = StdArc::clone(&slot);
        let opened = plx_media::curlio::CurlSource::open_private_with(url, at, &|abort| {
            let (lock, cvar) = &*published;
            *lock.lock().unwrap_or_else(|e| e.into_inner()) = Arm::Open(StdArc::clone(abort));
            cvar.notify_all();
        });
        {
            let (lock, cvar) = &*slot;
            *lock.lock().unwrap_or_else(|e| e.into_inner()) = Arm::Done;
            cvar.notify_all();
        }
        if let Some(watchdog) = watchdog {
            let _ = watchdog.join();
        }
        let src = opened.map_err(|e| format!("{e:?}"))?;
        Ok(src.size())
    })
}

/// Bounded head-probe window for the trailer publish gate: the same 16 KiB / 250 ms bounds the
/// demuxer's own first probe pass uses (`play-feed/src/dash.rs`). The gate asks only container,
/// codec and raster — all complete from the header — while the full probe reads libavformat's
/// ~5 MiB default window over an open-ended transfer, which on a dripping googlevideo edge
/// measured 8.6 s and froze autoplay's Fetching phase (2026-12-10 device log).
const HEAD_PROBE_PROBESIZE_BYTES: i64 = 16 * 1024;
const HEAD_PROBE_ANALYZEDURATION_US: i64 = 250_000;

fn prober() -> plx_pmsshim::shim_probe::Prober {
    Arc::new(|url: &str, deadline: std::time::Duration| run_probe(url, deadline, false))
}

/// The trailer gate's bounded counterpart to [`prober`]: same conversion, bounded window.
fn head_prober() -> plx_pmsshim::shim_probe::Prober {
    Arc::new(|url: &str, deadline: std::time::Duration| run_probe(url, deadline, true))
}

fn run_probe(
    url: &str,
    deadline: std::time::Duration,
    bounded: bool,
) -> Result<plx_pmsshim::shim_probe::ProbeInfo, String> {
    use plx_pmsshim::shim_probe as p;
    {
        log("nuvio: probing selected stream");
        let m = if bounded {
            plx_nuvio_probe::probe_url_bounded(
                url,
                deadline,
                HEAD_PROBE_PROBESIZE_BYTES,
                HEAD_PROBE_ANALYZEDURATION_US,
            )?
        } else {
            plx_nuvio_probe::probe_url(url, deadline)?
        };
        if let Some(v) = &m.video {
            log(&format!("nuvio: probe {} {}x{} fps={:.3} dovi={} audio={} subs={}",
                v.codec, v.width, v.height, v.fps, v.dovi.is_some(), m.audio.len(), m.subtitles.len()));
        }
        let caps = plx_os::devcaps::caps();
        let video_decodable = m.video.as_ref().is_some_and(|v| match v.codec.as_str() {
            "h264" => true,
            "hevc" => caps.hevc,
            "vp9" => caps.vp9,
            "av1" => caps.av1,
            _ => false,
        });
        Ok(p::ProbeInfo {
            container: m.container().to_string(),
            duration_ms: m.duration_ms,
            size: m.size,
            video: m.video.as_ref().map(|v| p::Video {
                codec: v.codec.clone(),
                width: v.width,
                height: v.height,
                fps: v.fps,
                bit_depth: v.bit_depth,
                profile: v.profile,
                color_trc: v.color_trc,
                color_primaries: v.color_primaries,
                color_space: v.color_space,
                dovi: v.dovi.as_ref().map(|d| p::Dovi { profile: d.profile, level: d.level, bl_compat: d.bl_compat, rpu: d.rpu, el: d.el, bl: d.bl }),
            }),
            video_decodable,
            audio: m
                .audio
                .iter()
                .map(|a| p::Audio {
                    codec: a.codec.clone(),
                    profile: a.profile,
                    channels: a.channels,
                    // the old shim publishes the file's sample rate as PMS
                    // `samplingRate`; the player's AC3/PCM lanes read it.
                    sample_rate: a.sample_rate,
                    language: a.language.clone(),
                    title: a.title.clone(),
                    default: a.default,
                    // "decodable" also covers a track the app converts to
                    // stereo PCM itself in Auto when the TV has no native path for it. Without
                    // this the shim refuses DTS/TrueHD/Opus before the player ever opens them.
                    decodable: caps.audio_supports(&a.codec, i64::from(a.channels))
                        || caps.app_decodes_lossy_track(&a.codec, i64::from(a.channels), 0, false),
                    // The set's own decoder plays it (no app conversion): the shim's initial
                    // pick prefers such a track over an app-converted default. Rate-fit is
                    // part of "native" here (the route's own gate applies both): a track the
                    // set's decoder would refuse for its rate is not a native candidate.
                    native: caps.audio_supports(&a.codec, i64::from(a.channels))
                        && plx_os::devcaps::audio_track_fits(&a.codec, i64::from(a.channels), i64::from(a.sample_rate)),
                })
                .collect(),
            subtitles: m
                .subtitles
                .iter()
                .map(|s| p::Sub { codec: s.codec.clone(), language: s.language.clone(), title: s.title.clone(), default: s.default, forced: s.forced })
                .collect(),
            // carry the container's named chapters through to the shim. A real
            // BluRay REMUX names its last one "End Credits", which is the only exact credits
            // boundary a Nuvio stream can give us; addons and debrid links carry no markers.
            chapters: m
                .chapters
                .iter()
                .map(|c| p::Chapter { start_ms: c.start_ms, end_ms: c.end_ms, title: c.title.clone() })
                .collect(),
        })
    }
}

/// test-only seam for the frame-thread fallback; the bridge publication test
/// drives the switch without booting a shim or touching the process-wide store.
#[cfg(test)]
pub(crate) fn set_p2p_fallback_for_test(on: bool) { P2P_FALLBACK.store(on, Ordering::Relaxed); }

#[cfg(test)]
mod tests {
    use super::*;

    /// an install whose settings.json predates the switch must keep torrents on,
    /// while an explicit off survives the write-back. This pins the on-disk shape of the one redb
    /// LocalSettings value the storage worker rewrites as a whole.
    #[test]
    fn p2p_setting_defaults_on_and_round_trips_explicit_off() {
        assert!(Settings::default().p2p_enabled, "a fresh install keeps torrents on");
        let older: Settings = serde_json::from_str(r#"{"torrentServer":"http://127.0.0.1:2710","enableTorrents":true}"#).unwrap();
        assert!(older.p2p_enabled, "an absent key means ON, so existing installs keep torrents");
        assert_eq!(older.torrent_server.as_deref(), Some("http://127.0.0.1:2710"));
        assert!(older.enable_torrents);
        let explicit: Settings = serde_json::from_str(r#"{"p2pEnabled":false}"#).unwrap();
        assert!(!explicit.p2p_enabled);
        let value = serde_json::to_value(&explicit).unwrap();
        assert_eq!(value["p2pEnabled"], false);
        assert_eq!(value["enableTorrents"], false, "the other fields keep their shape on write");
        assert!(value["torrentServer"].is_null());
    }
}

#[cfg(test)]
mod import_parser_tests {
    use super::*;

    fn write_import(label: &str, body: &str) -> std::path::PathBuf {
        let dir = plx_base::testscratch::process_dir(label);
        let path = dir.join("import.json");
        std::fs::write(&path, body).unwrap();
        path
    }

    #[test]
    fn a_valid_local_storage_export_imports_addons_and_profile() {
        let path = write_import("nuvio-import-valid", &serde_json::json!({
            "local_storage": {
                "installedAddonUrls": "[\"https://v3-cinemeta.strem.io\"]",
            },
            "profile_id": "2"
        }).to_string());
        let set = import(&path).expect("valid export imports");
        assert_eq!(set.addons.len(), 1);
        assert_eq!(set.addons[0].manifest.id, "com.linvo.cinemeta");
    }

    #[test]
    fn the_active_profile_id_is_unquoted_when_profile_id_is_absent() {
        let path = write_import("nuvio-import-active", &serde_json::json!({
            "local_storage": {
                "installedAddonUrls": "{\"__profileScoped\":true,\"version\":1,\"profiles\":{\"1\":[\"https://v3-cinemeta.strem.io\"]}}",
                "activeProfileId": "\"2\""
            }
        }).to_string());
        let set = import(&path).expect("profile fallback imports");
        assert_eq!(set.addons.len(), 1);
    }

    #[test]
    fn malformed_and_incomplete_exports_return_none() {
        let malformed = write_import("nuvio-import-bad-json", "not json");
        assert!(import(&malformed).is_none());
        let missing = write_import("nuvio-import-missing", &serde_json::json!({"local_storage": {}}).to_string());
        assert!(import(&missing).is_none());
        let no_storage = write_import("nuvio-import-no-storage", &serde_json::json!({"profile_id": "1"}).to_string());
        assert!(import(&no_storage).is_none());
        let not_array = write_import("nuvio-import-not-array", &serde_json::json!({
            "local_storage": {"installedAddonUrls": "\"oops\""},
            "profile_id": "1"
        }).to_string());
        assert!(import(&not_array).is_none());
        assert!(import(&plx_base::testscratch::process_dir("nuvio-import-nofile").join("missing.json")).is_none());
    }
}
