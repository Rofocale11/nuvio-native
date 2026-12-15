//! Engine settings over the REST API (`/api/v1/settings`, `/api/v1/restart`,
//! `/api/v1/shutdown`) and the store-backed service the web console shares, so
//! both always show the same saved values. Settings apply when the engine next
//! starts, except the rate limits and the update check, which apply as soon as
//! they are saved.

use std::sync::Arc;

use axum::{
    Json, Router,
    extract::{State, rejection::JsonRejection},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use seedpipe_engine::{Engine, EngineConfig, EngineSettings, Locked, MetaStore};
use serde::Serialize;
use tokio::sync::Mutex;

use crate::Authenticator;

/// Restarts the engine (and the HTTP server with it) after the response is sent.
pub type Restart = Arc<dyn Fn() + Send + Sync>;

/// Saved engine settings: where they live, what they override and what fixes them.
pub struct SettingsService {
    store: Option<Arc<dyn MetaStore>>,
    /// The configuration before saved settings: profile defaults plus launch options.
    defaults: EngineConfig,
    locked: Locked,
    restart: Option<Restart>,
    /// Stops the whole server (`seedpipe stop`); `None` where the host owns the
    /// process lifecycle (the TV app's service).
    shutdown: Option<Restart>,
    /// Most peers per torrent the host allows (file-descriptor limit); the
    /// next start clamps saved values to it, as the running engine was.
    peer_cap: Option<usize>,
    /// Most cache the host can spare (a share of its RAM); the next start clamps
    /// saved values to it, as the running engine was.
    cache_cap: Option<u64>,
    /// The daemon's update check, switched on and off as `update_check` is saved.
    update: Option<crate::update::UpdateCheck>,
    /// One save at a time.
    saving: Mutex<()>,
}

/// Why settings could not be saved.
#[derive(Debug)]
pub enum SaveError {
    /// Persistence is off.
    NoStore,
    /// A value out of range; the text is for people.
    Invalid(String),
    Store(String),
}

impl SettingsService {
    pub fn new(
        store: Option<Arc<dyn MetaStore>>,
        defaults: EngineConfig,
        locked: Locked,
        restart: Option<Restart>,
    ) -> Self {
        Self {
            store,
            defaults,
            locked,
            restart,
            shutdown: None,
            peer_cap: None,
            cache_cap: None,
            update: None,
            saving: Mutex::new(()),
        }
    }

    /// Clamp peers per torrent to `cap` when computing the next start.
    pub fn with_peer_cap(mut self, cap: usize) -> Self {
        self.peer_cap = Some(cap);
        self
    }

    /// Let `POST /api/v1/shutdown` stop the server through `hook`, which
    /// must return at once and stop it after the response is sent.
    pub fn with_shutdown(mut self, hook: Restart) -> Self {
        self.shutdown = Some(hook);
        self
    }

    /// Clamp the cache to `bytes` when computing the next start.
    pub fn with_cache_cap(mut self, bytes: u64) -> Self {
        self.cache_cap = Some(bytes);
        self
    }

    /// Turn `check` on or off as soon as `update_check` is saved, rather than
    /// at the next start.
    pub fn with_update_check(mut self, check: crate::update::UpdateCheck) -> Self {
        self.update = Some(check);
        self
    }

    /// Whether the update check is on now: the live switch when there is one,
    /// else what the engine started with.
    pub fn update_check_running(&self, engine: &Engine) -> bool {
        self.update.as_ref().map_or(
            engine.config().update_check,
            crate::update::UpdateCheck::enabled,
        )
    }

    /// The configuration the next start would use with `saved`.
    pub fn next_config(&self, saved: &EngineSettings) -> EngineConfig {
        let mut next = self.defaults.clone();
        saved.apply(&mut next, self.locked);
        if let Some(cap) = self.peer_cap {
            next.peer_target = next.peer_target.min(cap);
        }
        if let Some(cap) = self.cache_cap {
            next.cache_bytes = next.cache_bytes.min(cap);
        }
        next
    }

    pub fn defaults(&self) -> &EngineConfig {
        &self.defaults
    }

    pub fn locked(&self) -> Locked {
        self.locked
    }

    pub fn persisted(&self) -> bool {
        self.store.is_some()
    }

    pub fn can_restart(&self) -> bool {
        self.restart.is_some()
    }

    /// The saved settings; defaults when none are saved, persistence is off or
    /// the record is unreadable (keeping a saved `update_check` opt-out).
    pub async fn saved(&self) -> EngineSettings {
        let Some(store) = self.store.clone() else {
            return EngineSettings::default();
        };
        let load = move || {
            EngineSettings::load(store.as_ref())
                .map_err(|error| (error, EngineSettings::fallback(store.as_ref())))
        };
        match tokio::task::spawn_blocking(load).await {
            Ok(Ok(settings)) => settings,
            Ok(Err((error, fallback))) => {
                tracing::warn!(%error, "could not read saved engine settings");
                fallback
            }
            Err(_) => EngineSettings::default(),
        }
    }

    /// Replace the saved settings. Fields launch options lock are dropped: they
    /// would never apply, and a stale one must not block later saves.
    pub async fn save(&self, mut settings: EngineSettings) -> Result<(), SaveError> {
        let store = self.store.clone().ok_or(SaveError::NoStore)?;
        settings.validate().map_err(SaveError::Invalid)?;
        settings.drop_locked(self.locked);
        let _saving = self.saving.lock().await;
        tokio::task::spawn_blocking(move || settings.save(store.as_ref()))
            .await
            .map_err(|error| SaveError::Store(error.to_string()))?
            .map_err(|error| SaveError::Store(error.to_string()))
    }

    /// Apply what changes without a restart (the rate limits and the update
    /// check) from `saved` to the running engine. Launch options still win.
    pub fn apply_now(&self, engine: &Engine, saved: &EngineSettings) {
        let next = self.next_config(saved);
        engine.set_rate_limits(next.download_limit, next.upload_limit);
        if let Some(check) = &self.update {
            check.set_enabled(next.update_check);
        }
    }

    /// Ask the host to restart the engine; `false` when it cannot.
    pub fn restart(&self) -> bool {
        match &self.restart {
            Some(restart) => {
                restart();
                true
            }
            None => false,
        }
    }

    /// Ask the host to stop the server; `false` when it cannot.
    pub fn shutdown(&self) -> bool {
        match &self.shutdown {
            Some(shutdown) => {
                shutdown();
                true
            }
            None => false,
        }
    }

    /// What `GET /api/v1/settings` returns.
    pub async fn view(&self, engine: &Engine) -> SettingsView {
        let saved = self.saved().await;
        let next = self.next_config(&saved);
        let mut running = EngineSettings::running(engine);
        running.update_check = Some(self.update_check_running(engine));
        let mut upcoming = EngineSettings::of(&next, None);
        // An automatic port is whatever the next start binds; it never forces a restart.
        if upcoming.bt_port == Some(0) {
            upcoming.bt_port = running.bt_port;
        }
        // Neither does a port this start already failed to bind: restarting would
        // fail the same way, so only the bind error is reported.
        let bt_port_error = engine.listen_error().map(str::to_owned);
        let failed_port = engine.config().listen.map(|a| a.port());
        if bt_port_error.is_some() && upcoming.bt_port == failed_port {
            upcoming.bt_port = running.bt_port;
        }
        let locked = EngineSettings {
            cache_mib: Some(0),
            cache_burst_mib: Some(0),
            peers: Some(0),
            bt_port: Some(0),
            dht: Some(false),
            public_trackers: Some(false),
            upnp: Some(false),
            natpmp: Some(false),
            stall_timeout_secs: Some(0),
            download_limit_kib: Some(0),
            upload_limit_kib: Some(0),
            update_check: Some(false),
        }
        .locked_fields(self.locked);
        SettingsView {
            restart_required: upcoming != running,
            saved,
            defaults: EngineSettings::of(&self.defaults, None),
            running,
            locked,
            persisted: self.persisted(),
            persistence_error: engine.store_error().map(str::to_owned),
            restart_supported: self.can_restart(),
            bt_port_error,
        }
    }
}

#[derive(Serialize)]
pub struct SettingsView {
    pub saved: EngineSettings,
    pub defaults: EngineSettings,
    pub running: EngineSettings,
    pub locked: Vec<&'static str>,
    pub persisted: bool,
    /// Why persistence is off although a state directory was configured (the
    /// store failed to open); `null` otherwise.
    pub persistence_error: Option<String>,
    pub restart_supported: bool,
    pub restart_required: bool,
    /// Why the running engine could not bind its configured peer port; `null`
    /// when it did or was not asked to. It then listens on a free port
    /// (`running.bt_port`), or on none (`running.bt_port` 0, outbound only).
    pub bt_port_error: Option<String>,
}

#[derive(Clone)]
struct ApiState {
    engine: Engine,
    settings: Arc<SettingsService>,
}

/// Mount the settings routes behind `auth` on `router`.
pub fn with_settings_api(
    router: Router,
    engine: Engine,
    auth: Arc<dyn Authenticator>,
    settings: Arc<SettingsService>,
) -> Router {
    let routes = Router::new()
        .route("/api/v1/settings", get(show).put(replace))
        .route("/api/v1/restart", post(restart))
        .route("/api/v1/shutdown", post(shutdown));
    router.merge(crate::protect(routes, auth).with_state(ApiState { engine, settings }))
}

async fn show(State(state): State<ApiState>) -> Response {
    no_store(Json(state.settings.view(&state.engine).await).into_response())
}

async fn replace(
    State(state): State<ApiState>,
    body: Result<Json<EngineSettings>, JsonRejection>,
) -> Response {
    let Ok(Json(settings)) = body else {
        return problem(
            StatusCode::BAD_REQUEST,
            "invalid-settings",
            "send a JSON object with only cache_mib, cache_burst_mib, peers, bt_port, dht, public_trackers, upnp, natpmp, stall_timeout_secs, download_limit_kib, upload_limit_kib and update_check".into(),
        );
    };
    match state.settings.save(settings).await {
        Ok(()) => {
            let saved = state.settings.saved().await;
            state.settings.apply_now(&state.engine, &saved);
            show(State(state)).await
        }
        Err(SaveError::NoStore) => problem(
            StatusCode::CONFLICT,
            "persistence-disabled",
            "persistence is off, so settings cannot be saved".into(),
        ),
        Err(SaveError::Invalid(detail)) => {
            problem(StatusCode::UNPROCESSABLE_ENTITY, "invalid-settings", detail)
        }
        Err(SaveError::Store(error)) => {
            tracing::warn!(%error, "could not save engine settings");
            problem(
                StatusCode::INTERNAL_SERVER_ERROR,
                "store-failed",
                "the settings could not be saved".into(),
            )
        }
    }
}

async fn restart(State(state): State<ApiState>) -> Response {
    if state.settings.restart() {
        StatusCode::ACCEPTED.into_response()
    } else {
        problem(
            StatusCode::NOT_IMPLEMENTED,
            "restart-unsupported",
            "this host cannot restart the engine; restart seedpipe instead".into(),
        )
    }
}

async fn shutdown(State(state): State<ApiState>) -> Response {
    if state.settings.shutdown() {
        StatusCode::ACCEPTED.into_response()
    } else {
        problem(
            StatusCode::NOT_IMPLEMENTED,
            "shutdown-unsupported",
            "this host manages the server's lifecycle; stop it there".into(),
        )
    }
}

fn no_store(mut response: Response) -> Response {
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("no-store"),
    );
    response
}

/// An RFC 9457 problem like [`crate::problem::Problem`], with a dynamic detail.
pub(crate) fn problem(status: StatusCode, code: &'static str, detail: String) -> Response {
    let body = serde_json::json!({
        "type": format!("urn:seedpipe:problem:{code}"),
        "title": status.canonical_reason().unwrap_or("Request failed"),
        "status": status.as_u16(),
        "detail": detail,
    });
    (
        status,
        [
            (header::CONTENT_TYPE, "application/problem+json"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        body.to_string(),
    )
        .into_response()
}
