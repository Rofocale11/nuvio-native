//! The shim's configuration, handle and entry points (re-exported at the crate root).

use crate::shim_backend::Backend;
use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

/// The PMS machine identifier the shim advertises; stable so the app's per-server caches survive.
pub const MACHINE_ID: &str = "nuvionative-pmsshim-0001";

#[derive(Clone)]
pub struct Config {
    /// The one `nuvio.redb` store this shim owns. The app passes the store it installed at boot;
    /// `start_on` resolves it at that boot boundary when absent (synthetic boots get the private
    /// ephemeral store; a normal boot reuses the already-installed store). `None` means no durable
    /// store was resolved, and every component degrades to in-memory only, as it did when the
    /// process-wide store had never been installed.
    pub store: Option<Arc<plx_nuvio_store::Store>>,
    /// Legacy migration directory for old `keys.tsv` / `watch.json` / cache files. Durable state
    /// lives in the one `nuvio.redb` store above; `None` uses no legacy migration directory.
    pub data_dir: Option<PathBuf>,
    /// A Stremio-compatible streaming server (`http://host:11470`) for `infoHash` streams.
    pub torrent_server: Option<String>,
    /// May peer-to-peer (torrent/magnet) streams be offered at all. Off by default: a torrent the
    /// client has no engine for is a pick that cannot start, so it is not listed. The app's
    /// Settings > Playback switch sets this at boot (`nuvio::restore_p2p`).
    pub p2p_enabled: bool,
    /// How long a stream slot waits for addons at most (a play waits this; a detail read does not).
    pub stream_deadline: Duration,
    /// Once one playable stream has arrived, how much longer to wait for the rest.
    pub stream_grace: Duration,
    /// The token the app sends; checked on nothing (loopback only), carried for the boot wiring.
    pub token: String,
    /// How long a section listing waits for a catalog window the cache does not cover before it
    /// answers with the rows it already holds. The addon's own page budget is 30 s and the app's
    /// loopback read deadline is 15 s, so this wait is what keeps a slow catalog from being
    /// reported as a dead server; the rest arrives in the background and the library re-reads.
    pub catalog_wait: Duration,
    /// The port the shim actually bound, filled in by [`start_on`] once the listener exists
    /// (0 when nothing is bound, as in tests): a live playlist is rewritten to absolute URLs
    /// on this origin, so the shim has to know its own.
    pub port: u16,
    /// a synthetic debug boot serves the fixed `FakeBackend` and must NEVER read
    /// or write the Nuvio account (watch progress included), even when a household session is
    /// stored on the same TV. Off by default; set only by the app's devtrig-gated boot path.
    pub synthetic: bool,
    /// Seed the sealed profile's private store with a fake account's Continue Watching
    /// resume points at boot. Meaningful only with `synthetic` (the seed refuses to run
    /// without it); set by the app's `nuviolive` boot path alone — never by `nuviofake`,
    /// never by a normal or shipping boot.
    pub seed_synthetic_continue_watching: bool,
}

impl std::fmt::Debug for Config {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Config")
            .field("store", &self.store.as_ref().map(|_| "<store>"))
            .field("data_dir", &self.data_dir)
            .field("torrent_server", &self.torrent_server)
            .field("p2p_enabled", &self.p2p_enabled)
            .field("stream_deadline", &self.stream_deadline)
            .field("stream_grace", &self.stream_grace)
            .field("token", &self.token)
            .field("catalog_wait", &self.catalog_wait)
            .field("synthetic", &self.synthetic)
            .field("seed_synthetic_continue_watching", &self.seed_synthetic_continue_watching)
            .finish()
    }
}

impl Default for Config {
    fn default() -> Config {
        Config {
            store: None,
            data_dir: None,
            torrent_server: None,
            p2p_enabled: false,
            stream_deadline: Duration::from_secs(60),
            stream_grace: Duration::from_millis(2500),
            token: "nuvionative-local".into(),
            catalog_wait: Duration::from_secs(3),
            port: 0,
            synthetic: false,
            seed_synthetic_continue_watching: false,
        }
    }
}

pub struct Handle {
    pub port: u16,
    pub token: String,
    pub shim: Arc<crate::shim_pms::Shim>,
    server: crate::shim_http::Server,
}

impl Handle {
    /// `http://127.0.0.1:{port}` — what the app registers as its server and as plex.tv.
    pub fn origin(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    /// Stop accepting connections, drain in-flight HTTP requests, and join the listener;
    /// then drain the shim's detached workers (pulls, fills, warms, account loads)
    /// bounded at 5 s via [`Shim::shutdown_workers`](crate::shim_pms::Shim::shutdown_workers).
    /// Sign-out is separate (`POST /nuvio/sign-out`); shutdown does not silently erase
    /// account data.
    pub fn shutdown(self) {
        self.server.shutdown();
        self.shim.shutdown_workers();
    }
}

/// Bind `127.0.0.1:{port}` (0 = any free port) and serve on a background thread.
pub fn start(backend: Arc<dyn Backend>, cfg: Config, port: u16) -> std::io::Result<Handle> {
    start_on(backend, cfg, "127.0.0.1", port)
}

/// [`start`] on an explicit interface (the host bin's `--host`, e.g. to serve a TV on the LAN).
pub fn start_on(backend: Arc<dyn Backend>, mut cfg: Config, host: &str, port: u16) -> std::io::Result<Handle> {
    // The boot boundary is the one place the process-wide store may be consulted: a caller that
    // already installed (and passed) its store wins; a synthetic boot gets the private ephemeral
    // store (installing it if the app's earlier prepare step did not); a normal boot reuses the
    // already-installed store without opening a second file here. Library code below this seam
    // only ever sees the injected `Arc`.
    if cfg.store.is_none() {
        cfg.store = if cfg.synthetic {
            plx_nuvio_store::install_ephemeral().ok()
        } else {
            plx_nuvio_store::get_arc()
        };
    }
    if let Some(d) = &cfg.data_dir {
        std::fs::create_dir_all(d)?;
    }
    let listener = TcpListener::bind((host, port))?;
    let port = listener.local_addr()?.port();
    let mut cfg = cfg;
    cfg.port = port;
    let token = cfg.token.clone();
    // the synthetic decision is captured before `cfg` moves into the Shim.
    let synthetic = cfg.synthetic;
    let seed_synthetic_cw = cfg.seed_synthetic_continue_watching;
    let shim = Arc::new(crate::shim_pms::Shim::new(backend.clone(), cfg));
    shim.bind_self();
    shim.account.set_origin(&format!("http://127.0.0.1:{port}"));
    // the durable addon set is installed here without the Settings > Addons
    // toggles, which live only in the account prefs. Apply them before the first warm and before
    // anything can cache catalogs from an addon the viewer turned off. A synthetic boot has no
    // household prefs and must not read them.
    if !synthetic && backend.apply_enabled_overrides(&shim.account.addon_enabled_overrides()) {
        shim.addons_changed();
    }
    // Continue Watching is account-backed. In synthetic mode it stays local —
    // a headless run on a signed-in TV must not merge (or later write) the household's history.
    if !synthetic {
        // Continue Watching is account-backed: merge the account's resume points at boot, and again
        // whenever the profile changes (a profile's history is its own).
        let s3 = shim.clone();
        shim.account.set_watch_sink(Arc::new(move |index| {
            // Switch the LOCAL row before pulling the account's resume points: the two belong to
            // the same profile, or a pick merges one viewer's progress into another's state.
            s3.watch_sync.watch.set_profile(index);
            s3.pull_account_watch();
            // Collections belong to the same profile slot: install its durable document and pull
            // in the background, never blocking Home's first paint on a stored row.
            s3.collections_profile_loaded(index);
        }));
        // a QR approval must hold Home until the account's addons, deck and list
        // have landed. Reuse the profile-switch hold instead of blocking the PIN response, which
        // made the client time out. Weak keeps the gate from pinning the shim it holds open.
        let weak = Arc::downgrade(&shim);
        shim.account.set_sign_in_gate(Arc::new(move |profile| {
            if let Some(shim) = weak.upgrade() {
                shim.begin_sign_in_hold(profile);
            }
        }));
        // Defer the hold's release until the profile's watch pull finishes (see
        // `Shim::arm_hold_pull`): the load worker arms it right before the addon sink
        // installs, so the first paint already carries the merged Continue Watching.
        let weak = Arc::downgrade(&shim);
        shim.account.set_hold_arm(Arc::new(move || {
            if let Some(shim) = weak.upgrade() {
                shim.arm_hold_pull();
            }
        }));
        shim.pull_account_watch();
        shim.collections_profile_loaded(shim.account.active_index());
    }
    // The sealed `nuviolive` profile boots with a fake account's Continue Watching so an
    // agent session starts with a testable resume shelf. Off the listener path like the
    // account pull: each seeded row's snapshot is one meta fetch, and the seed bumps the
    // content generation when it lands so a Home that already read the empty shelf re-reads.
    if synthetic && seed_synthetic_cw {
        let s4 = shim.clone();
        let spawned = std::thread::Builder::new()
            .name("pmsshim-synthetic-cw".into())
            .spawn(move || {
                s4.seed_synthetic_continue_watching();
            })
            .is_ok();
        if !spawned {
            shim.seed_synthetic_continue_watching();
        }
    }
    let s2 = shim.clone();
    let handler: Arc<crate::shim_http::Handler> = Arc::new(move |req: &crate::shim_http::Request| s2.handle(req));
    let server = crate::shim_http::serve_handle(listener, handler)?;
    Ok(Handle { port, token, shim, server })
}
