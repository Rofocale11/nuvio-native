//! Engine settings over the REST API (`/api/v1/settings`, `/api/v1/restart`,
//! `/api/v1/shutdown`) and the store-backed service the web console shares, so
//! both always show the same saved values. Settings apply when the engine next
//! starts, except the rate limits and the update check, which apply as soon as
//! they are saved.

use std::sync::{Arc, Mutex};

use axum::{
    Json, Router,
    extract::{State, rejection::JsonRejection},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use seedpipe_engine::{
    CACHE_MIB_RANGE, Engine, EngineConfig, EngineSettings, Locked, MetaStore, PEERS_RANGE,
};
use serde::Serialize;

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
    /// One save at a time, from reading the saved settings to applying the new.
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

impl SaveError {
    /// What every client tells people: the console, the API and the TV app.
    /// A store failure is logged here; its text is not for people.
    pub fn message(self) -> String {
        match self {
            Self::NoStore => "Persistence is off, so engine settings cannot be saved.".to_owned(),
            Self::Invalid(detail) => detail,
            Self::Store(error) => {
                tracing::warn!(%error, "could not save engine settings");
                "Could not save the settings. Try again.".to_owned()
            }
        }
    }
}

/// The most this host allows of the settings it caps ([`SettingsService::limits`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct Limits {
    pub cache_mib: u32,
    pub peers: u16,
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
        self.capped(saved, self.locked)
    }

    fn capped(&self, saved: &EngineSettings, locked: Locked) -> EngineConfig {
        let mut next = self.defaults.clone();
        saved.apply(&mut next, locked);
        if let Some(cap) = self.peer_cap {
            next.peer_target = next.peer_target.min(cap);
        }
        if let Some(cap) = self.cache_cap {
            next.cache_bytes = next.cache_bytes.min(cap);
        }
        next.fit_egress();
        next
    }

    /// The most `cache_mib` and `peers` this host allows: what the next start
    /// would clamp the largest saved values to.
    pub fn limits(&self) -> Limits {
        // The host's own limits, whatever a launch option fixed.
        let most = self.capped(
            &EngineSettings {
                cache_mib: Some(*CACHE_MIB_RANGE.end()),
                peers: Some(*PEERS_RANGE.end()),
                ..EngineSettings::default()
            },
            Locked::default(),
        );
        Limits {
            cache_mib: u32::try_from(most.cache_bytes >> 20).unwrap_or(u32::MAX),
            peers: u16::try_from(most.peer_target).unwrap_or(u16::MAX),
        }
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
    /// Reads the store: async callers use [`saved`](Self::saved).
    pub fn saved_blocking(&self) -> EngineSettings {
        let Some(store) = self.store.as_deref() else {
            return EngineSettings::default();
        };
        EngineSettings::load(store).unwrap_or_else(|error| {
            tracing::warn!(%error, "could not read saved engine settings");
            EngineSettings::fallback(store)
        })
    }

    /// [`saved_blocking`](Self::saved_blocking), off the async threads.
    pub async fn saved(self: &Arc<Self>) -> EngineSettings {
        let service = self.clone();
        tokio::task::spawn_blocking(move || service.saved_blocking())
            .await
            .unwrap_or_default()
    }

    /// Change the saved settings and apply what needs no restart (the rate
    /// limits and the update check) to `engine`. `edit` gets the saved settings
    /// and returns the new ones, which this returns as saved. Fields launch
    /// options lock are dropped: they would never apply, and a stale one must
    /// not block later saves.
    ///
    /// Every client saves through here, one at a time, so no save undoes or
    /// half-applies another. Writes the store: async callers use
    /// [`save`](Self::save).
    pub fn update_blocking(
        &self,
        engine: &Engine,
        edit: impl FnOnce(EngineSettings) -> EngineSettings,
    ) -> Result<EngineSettings, SaveError> {
        let store = self.store.as_deref().ok_or(SaveError::NoStore)?;
        // A save that panicked left the store as it was, or changed as a whole.
        let _saving = self
            .saving
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut settings = edit(self.saved_blocking());
        settings.drop_locked(self.locked);
        settings.validate().map_err(SaveError::Invalid)?;
        settings
            .save(store)
            .map_err(|error| SaveError::Store(error.to_string()))?;
        let next = self.next_config(&settings);
        engine.set_rate_limits(next.download_limit, next.upload_limit);
        if let Some(check) = &self.update {
            check.set_enabled(next.update_check);
        }
        Ok(settings)
    }

    /// [`update_blocking`](Self::update_blocking), off the async threads.
    /// Once started it finishes, whether or not the caller still waits: a
    /// client that disconnects never leaves the engine behind what was saved.
    pub async fn update(
        self: &Arc<Self>,
        engine: &Engine,
        edit: impl FnOnce(EngineSettings) -> EngineSettings + Send + 'static,
    ) -> Result<EngineSettings, SaveError> {
        let (service, engine) = (self.clone(), engine.clone());
        tokio::task::spawn_blocking(move || service.update_blocking(&engine, edit))
            .await
            .map_err(|error| SaveError::Store(error.to_string()))?
    }

    /// Replace the saved settings as a whole ([`update`](Self::update)).
    pub async fn save(
        self: &Arc<Self>,
        engine: &Engine,
        settings: EngineSettings,
    ) -> Result<EngineSettings, SaveError> {
        self.update(engine, move |_| settings).await
    }

    /// Change only the fields `patch` names ([`update`](Self::update)); the
    /// others keep their saved value, which another client may have changed
    /// since this one read it.
    pub async fn merge(
        self: &Arc<Self>,
        engine: &Engine,
        patch: SettingsPatch,
    ) -> Result<EngineSettings, SaveError> {
        self.update(engine, move |saved| patch.onto(saved)).await
    }

    /// What the engine runs with now.
    pub fn running(&self, engine: &Engine) -> EngineSettings {
        EngineSettings {
            update_check: Some(self.update_check_running(engine)),
            ..EngineSettings::running(engine)
        }
    }

    /// The fields in which the next start, with `saved`, would differ from what
    /// the engine runs now.
    pub fn pending(&self, engine: &Engine, saved: &EngineSettings) -> Vec<&'static str> {
        let running = self.running(engine);
        let mut next = EngineSettings::of(&self.next_config(saved), None);
        // An automatic port is whatever the next start binds; it never forces a
        // restart. Neither does a port this start already failed to bind:
        // restarting would fail the same way, so only the bind error is reported.
        let failed_port = engine
            .listen_error()
            .and(engine.config().listen.map(|a| a.port()));
        if next.bt_port == Some(0) || (failed_port.is_some() && next.bt_port == failed_port) {
            next.bt_port = running.bt_port;
        }
        next.differing(&running)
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
    pub async fn view(self: &Arc<Self>, engine: &Engine) -> SettingsView {
        self.view_of(engine, self.saved().await)
    }

    fn view_of(&self, engine: &Engine, saved: EngineSettings) -> SettingsView {
        SettingsView {
            restart_required: !self.pending(engine, &saved).is_empty(),
            saved,
            defaults: EngineSettings::of(&self.defaults, None),
            running: self.running(engine),
            locked: self.locked.names(),
            limits: self.limits(),
            persisted: self.persisted(),
            persistence_error: engine.store_error().map(str::to_owned),
            restart_supported: self.can_restart(),
            bt_port_error: engine.listen_error().map(str::to_owned),
        }
    }
}

/// Some engine settings, by name: what `PATCH /api/v1/settings` and the TV app
/// send. A named field takes its value (null is the default); the others keep
/// theirs.
#[derive(Clone, Debug)]
pub struct SettingsPatch {
    values: EngineSettings,
    named: Vec<String>,
}

impl SettingsPatch {
    /// The fields of a JSON object in the shape of [`EngineSettings`]; an
    /// unknown field or a value that does not fit its field is an error.
    pub fn from_json(json: serde_json::Value) -> Result<Self, serde_json::Error> {
        let named = match &json {
            serde_json::Value::Object(map) => map.keys().cloned().collect(),
            _ => Vec::new(),
        };
        let values = serde_json::from_value(json)?;
        Ok(Self { values, named })
    }

    /// `values` for the fields `changed` picks (by API name).
    pub fn of(values: EngineSettings, changed: impl Fn(&str) -> bool) -> Self {
        let named = EngineSettings::names()
            .into_iter()
            .filter(|name| changed(name))
            .map(str::to_owned)
            .collect();
        Self { values, named }
    }

    /// `saved` with the named fields changed.
    pub fn onto(&self, saved: EngineSettings) -> EngineSettings {
        saved.with(&self.values, |field| self.named.iter().any(|n| n == field))
    }
}

#[derive(Serialize)]
pub struct SettingsView {
    pub saved: EngineSettings,
    pub defaults: EngineSettings,
    pub running: EngineSettings,
    pub locked: Vec<&'static str>,
    /// The most `cache_mib` and `peers` this host allows.
    pub limits: Limits,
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
        .route("/api/v1/settings", get(show).put(replace).patch(change))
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
        return invalid_body();
    };
    saved(&state, state.settings.save(&state.engine, settings).await)
}

/// Change only the fields the body names, as the TV app does: a client that
/// read the settings before another changed them does not undo that change.
async fn change(
    State(state): State<ApiState>,
    body: Result<Json<serde_json::Value>, JsonRejection>,
) -> Response {
    let patch = body
        .ok()
        .filter(|Json(json)| json.is_object())
        .and_then(|Json(json)| SettingsPatch::from_json(json).ok());
    let Some(patch) = patch else {
        return invalid_body();
    };
    saved(&state, state.settings.merge(&state.engine, patch).await)
}

fn invalid_body() -> Response {
    problem(
        StatusCode::BAD_REQUEST,
        "invalid-settings",
        "send a JSON object with only cache_mib, cache_burst_mib, peers, bt_port, dht, public_trackers, upnp, natpmp, stall_timeout_secs, download_limit_kib, upload_limit_kib and update_check".into(),
    )
}

/// The response to a save: the new view, or why it failed.
fn saved(state: &ApiState, result: Result<EngineSettings, SaveError>) -> Response {
    match result {
        Ok(saved) => no_store(Json(state.settings.view_of(&state.engine, saved)).into_response()),
        Err(error) => {
            let (status, code) = match error {
                SaveError::NoStore => (StatusCode::CONFLICT, "persistence-disabled"),
                SaveError::Invalid(_) => (StatusCode::UNPROCESSABLE_ENTITY, "invalid-settings"),
                SaveError::Store(_) => (StatusCode::INTERNAL_SERVER_ERROR, "store-failed"),
            };
            problem(status, code, error.message())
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
