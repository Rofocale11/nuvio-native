//! **plex.tv, answered by the Nuvio account.** The app's plex.tv base points at the shim
//! (`plx_base::local_server`), so PlxNative's own QR sign-in screen and who's-watching picker become
//! the Nuvio login with no new UI:
//!
//! | plex.tv call the app makes | answered from |
//! |---|---|
//! | `POST /api/v2/pins` | `nuvio::start_login` (the code is Nuvio's user code) |
//! | `GET /api/v2/pins/qr/{code}` | a PNG of Nuvio's `verification_uri_complete` |
//! | `GET /api/v2/pins/{id}` | `nuvio::poll_login`; on approval the session is kept and a local token returned |
//! | `GET /api/v2/user` | the signed-in Nuvio account (or the local "Nuvio" user) |
//! | `GET /api/v2/resources` | exactly this shim, as the one owned server |
//! | `GET /api/v2/home/users` | `nuvio::profiles` |
//! | `POST /api/v2/home/users/{uuid}/switch` | that profile's addons (`nuvio::addons`) → the addon sink |
//!
//! Without a Nuvio account (or a build without its backend configured) the app never reaches any
//! of this: it boots straight into the shim with the local addon set.

use crate::shim_http::{Request, Response};
use crate::shim_profiles;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Receives a profile's addon set when the user picks it in the who's-watching picker. The app
/// persists it and swaps it into the running backend, and reports whether the durable persist
/// landed: the load worker stamps the account fingerprint only on `true`, so a failed persist
/// leaves the stored baseline stale and the next boot/Sync probe re-resolves the set instead
/// of blessing the borrowed durable file forever.
pub type AddonSink = Arc<dyn Fn(plx_stremio::addons::AddonSet) -> bool + Send + Sync>;

/// Receives a nudge when a profile has been selected (the shim then merges the account's resume
/// points into its local watch state).
pub type WatchSink = Arc<dyn Fn(u32) + Send + Sync>;

/// Receives the profile slot resolved at QR approval, so the shim can hold Home until the account
/// data for that profile has landed. Installed once at boot, like [`AddonSink`]/[`WatchSink`].
// sign-in used to publish Ready before the first profile's addons, deck and list
// arrived; the hold raises at the same boundary the profile-switch hold uses.
pub type SignInGate = Arc<dyn Fn(u32) + Send + Sync>;

/// Fired by the profile-load worker immediately before the addon sink installs (and, when
/// no set installs, before the watch pull), so the shim can defer its switch/sign-in hold
/// release until the account watch pull finishes and the first paint already carries the
/// merged Continue Watching. Installed once at boot, like the other sinks.
pub type HoldArm = Arc<dyn Fn() + Send + Sync>;

/// The account preferences document, typed. The five fields Settings reads/writes plus the
/// session-scoped addon enable overrides are named; every other key the account blob or a
/// stored doc carries survives opaquely in `extra` (the blob merge is key-based and must not
/// drop keys this build does not know). Reads stay as tolerant as the old stringly map:
/// a wrong-typed stored value reads as the default instead of failing the whole document,
/// and serialization stays sparse (defaults skipped) so an unset key remains absent —
/// sparseness is load-bearing for the boot blob merge, where an explicit default from this
/// TV must not shadow a remote value the way a present key would.
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
struct AccountPrefs {
    #[serde(rename = "autoSelectAudio", default, deserialize_with = "lenient_bool", skip_serializing_if = "is_false")]
    auto_select_audio: bool,
    #[serde(rename = "defaultAudioLanguage", default, deserialize_with = "lenient_string", skip_serializing_if = "str_is_empty")]
    default_audio_language: String,
    #[serde(rename = "defaultSubtitleLanguage", default, deserialize_with = "lenient_string", skip_serializing_if = "str_is_empty")]
    default_subtitle_language: String,
    #[serde(rename = "autoSelectSubtitle", default, deserialize_with = "lenient_i64", skip_serializing_if = "i64_is_zero")]
    auto_select_subtitle: i64,
    #[serde(rename = "defaultSubtitleForced", default, deserialize_with = "lenient_i64", skip_serializing_if = "i64_is_zero")]
    default_subtitle_forced: i64,
    #[serde(rename = "addonEnabled", default, deserialize_with = "lenient_addon_map", skip_serializing_if = "map_is_empty")]
    addon_enabled: HashMap<String, bool>,
    /// Keys this build does not name (future/other-client preferences in the account blob).
    #[serde(flatten)]
    extra: serde_json::Map<String, Value>,
}

fn is_false(v: &bool) -> bool { !*v }
fn str_is_empty(v: &String) -> bool { v.is_empty() }
fn i64_is_zero(v: &i64) -> bool { *v == 0 }
fn map_is_empty(v: &HashMap<String, bool>) -> bool { v.is_empty() }

fn lenient_bool<'de, D>(d: D) -> Result<bool, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(<Value as serde::Deserialize>::deserialize(d)
        .ok()
        .and_then(|v| v.as_bool())
        .unwrap_or(false))
}

fn lenient_i64<'de, D>(d: D) -> Result<i64, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(<Value as serde::Deserialize>::deserialize(d)
        .ok()
        .and_then(|v| v.as_i64())
        .unwrap_or(0))
}

fn lenient_string<'de, D>(d: D) -> Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(<Value as serde::Deserialize>::deserialize(d)
        .ok()
        .and_then(|v| v.as_str().map(str::to_string))
        .unwrap_or_default())
}

fn lenient_addon_map<'de, D>(d: D) -> Result<HashMap<String, bool>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let mut out = HashMap::new();
    if let Ok(Value::Object(map)) = <Value as serde::Deserialize>::deserialize(d) {
        for (k, v) in map {
            if let Some(b) = v.as_bool() {
                out.insert(k, b);
            }
        }
    }
    Ok(out)
}

impl AccountPrefs {
    fn from_map(map: &serde_json::Map<String, Value>) -> Self {
        serde_json::from_value(Value::Object(map.clone())).unwrap_or_default()
    }

    fn to_map(&self) -> serde_json::Map<String, Value> {
        match serde_json::to_value(self) {
            Ok(Value::Object(map)) => map,
            _ => serde_json::Map::new(),
        }
    }

    fn is_empty(&self) -> bool {
        !self.auto_select_audio
            && self.default_audio_language.is_empty()
            && self.default_subtitle_language.is_empty()
            && self.auto_select_subtitle == 0
            && self.default_subtitle_forced == 0
            && self.addon_enabled.is_empty()
            && self.extra.is_empty()
    }

    /// The profile's TMDB language, from the preserved profile-settings keys.
    fn tmdb_language(&self) -> String {
        plx_stremio::collections::tmdb_language_from_settings(&self.extra)
    }

    /// The addon enable overrides as the install helper consumes them.
    fn addon_overrides_map(&self) -> serde_json::Map<String, Value> {
        self.addon_enabled
            .iter()
            .map(|(k, v)| (k.clone(), Value::Bool(*v)))
            .collect()
    }
}

pub struct Account {
    /// The shim's injected store (a clone of the `Arc` the boot seam resolved); `None` is the
    /// memory-only degradation for a shim built without one. Every durable read/write below
    /// goes through this field — never a process global.
    store: Option<Arc<plx_nuvio_store::Store>>,
    /// Live count of this account's detached workers (profile loads, library
    /// revalidations), drained (bounded) by `Shim::shutdown_workers`.
    workers: Arc<crate::shim_store::WorkerCount>,
    session: Mutex<Option<plx_stremio::nuvio::Session>>,
    pins: Mutex<HashMap<i64, PendingPin>>,
    /// The selected profile and library cache share a lock: profile switches cannot race a write.
    library: Arc<Mutex<LibraryContext>>,
    prefs: Arc<Mutex<AccountPrefs>>,
    /// Serializes every write of the session document row in the one redb file (see
    /// [`Account::write_prefs`]). The `nuvio-session.json` path in `file` is only the legacy
    /// migration source read once at open.
    write_lock: Arc<Mutex<()>>,
    next_pin: AtomicI64,
    sink: Mutex<Option<AddonSink>>,
    watch_sink: Mutex<Option<WatchSink>>,
    /// The sign-in hold gate. Fired once per QR approval, after the session is stored and before
    /// the account pull starts, so a `/hubs` read cannot land the local addon set as Ready first.
    // sign-in must reuse the switch hold instead of blocking the PIN response.
    sign_in_gate: Mutex<Option<SignInGate>>,
    /// Fired in `activate_loaded_profile` before the addon sink (see [`HoldArm`]).
    hold_arm: Mutex<Option<HoldArm>>,
    /// A forgotten TV PIN: the slot whose verifier is cleared once the QR sign-in that follows is
    /// approved. The QR is the account owner's phone, not a code typed on the remote.
    pin_reset: Mutex<Option<(u32, i64)>>,
    /// The token handed to the app in place of a plex.tv account token.
    token: String,
    origin: Mutex<String>,
    /// synthetic boots have no account. They start signed out, and the routes
    /// that would write account state (sign-out, sign-in) refuse instead.
    synthetic: bool,
}

/// A durable row stays paintable this long before a reader asks the account again. Same contract as
/// the catalog cache: a launch paints from redb and revalidates in the background.
const LIBRARY_TTL: Duration = Duration::from_secs(15 * 60);

/// How long an armed forgot-PIN reset stays live. The QR flow it arms is a here-and-now
/// recovery; an arm left behind by an abandoned flow must expire instead of lying in wait
/// for the next QR approval — which might belong to a PIN set long after the arm.
const PIN_RESET_TTL_SECS: i64 = 15 * 60;

#[derive(Default)]
struct LibraryContext {
    profile: Option<String>,
    generation: u64,
    cached: Option<(std::time::Instant, Vec<plx_stremio::model::MetaPreview>)>,
    /// A background revalidation is in flight for `profile`. A stale durable seed must keep
    /// answering from memory until that worker lands, instead of each reader starting its own pull.
    refreshing: bool,
    /// A confirmed add/remove moves this on. A revalidation that started before the write must not
    /// publish its older answer over the confirmed one when it lands.
    revision: u64,
}

struct PendingPin {
    login: plx_stremio::nuvio::DeviceLogin,
    authorized: bool,
}

/// One profile's My List as durably cached in the one redb file. The in-memory `LibraryContext`
/// cache is cleared at a profile switch, so during the hold the shim paints the incoming viewer's
/// list from this row instead of asking the account (whose session still describes the old viewer).
/// `at` is the real pull time so a row served during a hold can be marked stale and revalidated.
// My List is already profile-scoped on the account; this row is the local mirror
// that lets a switch paint the incoming list a beat earlier without ever crossing profiles.
#[derive(serde::Serialize, serde::Deserialize)]
struct DurableLibrary {
    at: i64,
    rows: Vec<plx_stremio::model::MetaPreview>,
}

pub(crate) fn durable_library_key(pid: &str) -> String {
    format!("profile_library:{pid}")
}

/// Write a successful pull. Best effort like the other caches: a full or read-only data directory
/// must never turn a successful network pull into a failed request.
// the switch reads this row; without it a profile pick would always show an empty
// Watchlist until the network pull landed.
pub(crate) fn store_durable_library(store: Option<&plx_nuvio_store::Store>, pid: &str, rows: &[plx_stremio::model::MetaPreview]) {
    let Some(store) = store else { return };
    let Ok(bytes) = serde_json::to_vec(&DurableLibrary {
        at: crate::shim_store::now_secs(),
        rows: rows.to_vec(),
    }) else { return };
    let _ = store.put(plx_nuvio_store::Table::InstallPrefs, &durable_library_key(pid), &bytes);
}

/// Read one profile's durable My List envelope, including its real pull time. The boot path needs
/// the stamp to seed a stale in-memory entry; the switch hold only needs the rows.
fn load_durable_library_row(store: Option<&plx_nuvio_store::Store>, pid: &str) -> Option<DurableLibrary> {
    store
        .and_then(|s| s.get(plx_nuvio_store::Table::InstallPrefs, &durable_library_key(pid)))
        .and_then(|b| serde_json::from_slice::<DurableLibrary>(&b).ok())
}

/// Forget one profile's durable My List mirror. A deleted slot's rows must not survive to be
/// painted for whoever next occupies the slot — the mirror is keyed by slot, not by person.
pub(crate) fn remove_durable_library(store: Option<&plx_nuvio_store::Store>, pid: &str) {
    if let Some(store) = store {
        let _ = store.remove(plx_nuvio_store::Table::InstallPrefs, &durable_library_key(pid));
    }
}

/// Read one profile's durable My List. A missing or corrupt row is a cache miss, never an error:
/// when there is no row the switch answers empty and the normal read pulls fresh after the hold.
pub(crate) fn load_durable_library(store: Option<&plx_nuvio_store::Store>, pid: &str) -> Vec<plx_stremio::model::MetaPreview> {
    load_durable_library_row(store, pid).map(|d| d.rows).unwrap_or_default()
}

/// Mark a durable row stale after serving it during a switch hold. The rows stay paintable, but the
/// next normal read revalidates them from the account. `LibraryContext::cached` is deliberately
/// untouched: the post-hold read must still pull fresh.
pub(crate) fn mark_durable_library_stale(store: Option<&plx_nuvio_store::Store>, pid: &str) {
    let Some(store) = store else { return };
    let key = durable_library_key(pid);
    let Some(bytes) = store.get(plx_nuvio_store::Table::InstallPrefs, &key) else { return };
    let Ok(mut durable) = serde_json::from_slice::<DurableLibrary>(&bytes) else { return };
    durable.at = crate::shim_store::now_secs().saturating_sub(3600);
    if let Ok(bytes) = serde_json::to_vec(&durable) {
        let _ = store.put(plx_nuvio_store::Table::InstallPrefs, &key, &bytes);
    }
}

fn session_to_json(s: &plx_stremio::nuvio::Session) -> Value {
    json!({"access_token": s.access_token, "refresh_token": s.refresh_token, "user_id": s.user_id, "expires_at_unix": s.expires_at_unix})
}

fn session_from_json(v: &Value) -> Option<plx_stremio::nuvio::Session> {
    Some(plx_stremio::nuvio::Session {
        access_token: v["access_token"].as_str()?.to_string(),
        refresh_token: v["refresh_token"].as_str().unwrap_or("").to_string(),
        user_id: v["user_id"].as_str().unwrap_or("").to_string(),
        expires_at_unix: v["expires_at_unix"].as_u64().unwrap_or(0),
    })
}

/// The profile slot to hold at sign-in. The account's first profile is authoritative — a
/// single-profile account has exactly that slot — and the seated slot is the fallback when the
/// roster could not be read. Zero is never a valid target (it means "no profile" to the shim hold).
// split out so the resolution can be graded without a live account backend.
fn sign_in_profile_slot(roster: Option<&[plx_stremio::nuvio::Profile]>, active: u32) -> u32 {
    roster
        .and_then(|rows| rows.first())
        .and_then(|p| p.id.parse::<u32>().ok())
        .filter(|n| (1..=plx_stremio::nuvio::MAX_PROFILES).contains(n))
        .unwrap_or(active)
        .max(1)
}

/// the whole session document (token, profile, preferences) is one row in the
/// single redb file, never a second JSON file.
fn read_session_doc(store: Option<&plx_nuvio_store::Store>) -> Option<Value> {
    store?
        .get(plx_nuvio_store::Table::AccountSession, "session")
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
}

fn write_session_doc(store: Option<&plx_nuvio_store::Store>, value: &Value) -> Result<(), String> {
    let store = store.ok_or_else(|| "the single redb store is not open".to_string())?;
    let bytes = serde_json::to_vec(value).map_err(|e| e.to_string())?;
    store.put(plx_nuvio_store::Table::AccountSession, "session", &bytes)
}

impl Account {
    pub fn new(store: Option<Arc<plx_nuvio_store::Store>>, dir: Option<&std::path::Path>, token: &str) -> Account {
        let file = dir.map(|d| d.join("nuvio-session.json"));
        let stored = read_session_doc(store.as_deref()).or_else(|| {
            // One-time migration of the old session file into redb.
            let value = crate::legacy::session_json(file.as_ref()?)?;
            let _ = write_session_doc(store.as_deref(), &value);
            Some(value)
        });
        Self::from_stored(store, token, stored, false)
    }

    /// a synthetic boot must start signed out even when this TV has a real
    /// household session in the single store. It answers the same local routes but never reads
    /// that session, never writes the prefs/PIN tables and never starts a Nuvio login.
    pub fn new_synthetic(store: Option<Arc<plx_nuvio_store::Store>>, token: &str) -> Account {
        Self::from_stored(store, token, None, true)
    }

    fn from_stored(store: Option<Arc<plx_nuvio_store::Store>>, token: &str, stored: Option<Value>, synthetic: bool) -> Account {
        let session = stored.as_ref().and_then(session_from_json);
        let profile = stored.as_ref().and_then(|v| v["profile_id"].as_str()).filter(|s| s.parse::<u32>().is_ok_and(|n| n > 0)).map(str::to_string);
        let prefs = stored
            .as_ref()
            .and_then(|v| v.get("preferences").and_then(|p| p.as_object()))
            .map(AccountPrefs::from_map)
            .unwrap_or_default();
        Account {
            store,
            workers: crate::shim_store::WorkerCount::new(),
            session: Mutex::new(session),
            pins: Mutex::new(HashMap::new()),
            library: Arc::new(Mutex::new(LibraryContext { profile, ..Default::default() })),
            prefs: Arc::new(Mutex::new(prefs)),
            write_lock: Arc::new(Mutex::new(())),
            next_pin: AtomicI64::new(1_000_001),
            sink: Mutex::new(None),
            watch_sink: Mutex::new(None),
            sign_in_gate: Mutex::new(None),
            hold_arm: Mutex::new(None),
            pin_reset: Mutex::new(None),
            token: token.to_string(),
            origin: Mutex::new(String::new()),
            synthetic,
        }
    }

    /// **The only path that writes the session document** (the `session` row of the one redb
    /// file's AccountSession table — the old `nuvio-session.json` file is a one-time migration
    /// source, never written). One lock, one fresh snapshot, one row put: serializing here is
    /// what stops a boot-time `load_profile` from overwriting a preference saved a moment
    /// later, and stops two writers interleaving. A failed write is returned, never swallowed.
    fn write_prefs(&self) -> Result<(), String> {
        let _writing = self.write_lock.lock().unwrap_or_else(|e| e.into_inner());
        let session = self.session.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let profile = self.library.lock().unwrap_or_else(|e| e.into_inner()).profile.clone();
        let prefs = self.prefs.lock().unwrap_or_else(|e| e.into_inner()).clone();
        save_session_file(self.store.as_deref(), session.as_ref(), profile.as_deref(), &prefs)
    }

    /// Publish the active profile's prefs as its native settings blob.
    fn sync_settings_out(&self, index: u32) {
        if let Some(session) = self.fresh_session() {
            sync_settings_out(&session, index, &self.prefs);
        }
    }

    pub fn set_sink(&self, sink: AddonSink) {
        *self.sink.lock().unwrap_or_else(|e| e.into_inner()) = Some(sink);
    }

    /// Set once at boot, like `set_sink`.
    pub fn set_watch_sink(&self, sink: WatchSink) {
        *self.watch_sink.lock().unwrap_or_else(|e| e.into_inner()) = Some(sink);
    }

    /// install the sign-in hold gate at boot. A synthetic boot has no account and
    /// never calls it; production raises the profile-switch-style hold before pulling addons.
    pub fn set_sign_in_gate(&self, gate: SignInGate) {
        *self.sign_in_gate.lock().unwrap_or_else(|e| e.into_inner()) = Some(gate);
    }

    /// Install the hold-arm hook at boot (see [`HoldArm`]). Never installed on a synthetic
    /// boot, which raises no hold and pulls no account watch state.
    pub fn set_hold_arm(&self, arm: HoldArm) {
        *self.hold_arm.lock().unwrap_or_else(|e| e.into_inner()) = Some(arm);
    }

    pub fn set_origin(&self, origin: &str) {
        *self.origin.lock().unwrap_or_else(|e| e.into_inner()) = origin.to_string();
    }

    pub fn signed_in(&self) -> bool {
        self.session.lock().unwrap_or_else(|e| e.into_inner()).is_some()
    }

    /// A fresh account session for the fork-owned management routes. They run on shim workers,
    /// never in a screen's `step`.
    pub fn session(&self) -> Option<plx_stremio::nuvio::Session> {
        self.fresh_session()
    }

    /// compare the signed-in account's addon rows with the set we booted from.
    /// One cheap REST read, NO manifest fetches; `None` when signed out or when the backend could
    /// not be reached — a fault is not a change and must not clear a warm cache. The caller
    /// compares this with the fingerprint written when the set was last applied.
    pub fn account_addons_fingerprint(&self) -> Option<String> {
        let session = self.fresh_session()?;
        let pid = self.profile_id(&session).ok()?;
        plx_stremio::nuvio::addons_fingerprint(&session, &pid).ok()
    }

    /// Reload the profile the shim currently has seated, instead of the account's first
    /// profile. The boot/Sync fingerprint probes and the *Share main addons* save check call
    /// this: `load_profile(None)` resolves the first profile, so on a secondary profile
    /// those probes reinstalled the main set and re-stamped the fingerprint with it, hiding
    /// the account-side change from every later probe. With nothing seated yet (before the
    /// first pick/sign-in resolves one) this is the first profile, exactly as
    /// `load_profile(None)` does today.
    pub fn reload_seated_profile(&self) {
        // Snapshot the pid AND the generation in one hold, and gate the load's generation
        // bump on it: a profile switch landing between this snapshot and the bump (the
        // load path may spend seconds refreshing the session token first) must win, not
        // be superseded by a stale seated reload installing the wrong profile's addons.
        let (seated, generation) = {
            let context = self.library.lock().unwrap_or_else(|e| e.into_inner());
            (context.profile.clone(), context.generation)
        };
        match seated {
            Some(pid) => self.load_profile_gated(Some(&pid), Some(generation)),
            None => self.load_profile_gated(None, Some(generation)),
        }
    }

    /// The account's subtitle language (`defaultSubtitleLanguage`: the picker's 2-letter code, as
    /// the app writes it to `/api/v2/user/profile`), or `None` when the viewer never set one.
    /// It is what the subtitle tracks are ranked against when a part is built — see
    /// `shim_media::apply_subtitle_preference`.
    /// The live-worker count this account's detached threads hold (see the field).
    pub(crate) fn workers(&self) -> Arc<crate::shim_store::WorkerCount> {
        Arc::clone(&self.workers)
    }

    pub fn subtitle_language(&self) -> Option<String> {
        let prefs = self.prefs.lock().unwrap_or_else(|e| e.into_inner());
        let lang = prefs.default_subtitle_language.trim();
        (!lang.is_empty()).then(|| lang.to_string())
    }

    /// The active profile's TMDB language setting, read from preserved profile-settings keys
    /// (`features.tmdb_settings.tmdb_language`, or the bare key older docs used). Blank/unset
    /// falls back to `"en"`, matching the official clients' default.
    pub fn tmdb_language(&self) -> String {
        let prefs = self.prefs.lock().unwrap_or_else(|e| e.into_inner());
        prefs.tmdb_language()
    }

    /// The viewer's Audio > Language choice, in the shape the probe needs. "Original" arrives as
    /// An empty `defaultAudioLanguage` is the default, whether the viewer explicitly chose
    /// Original (`autoSelectAudio=true`) or never touched the setting at all: both keep the
    /// container's original track. Only a non-empty code overrides it.
    pub fn audio_language(&self) -> crate::shim_probe::AudioLanguage {
        let prefs = self.prefs.lock().unwrap_or_else(|e| e.into_inner());
        let lang = prefs.default_audio_language.trim();
        if lang.is_empty() {
            crate::shim_probe::AudioLanguage::Original
        } else {
            crate::shim_probe::AudioLanguage::Named(lang.to_string())
        }
    }

    /// The Subtitles mode at Settings (`autoSelectSubtitle`: 0=Manual, 1=When Needed, 2=Always;
    /// missing → `0`). Manual clears any auto pick; 1 and 2 both rank language candidates,
    /// release-matched first. There is no per-stream audio-lane test in the shim, so 1 and 2
    /// share the rank path.
    pub fn subtitle_auto_mode(&self) -> i64 {
        let prefs = self.prefs.lock().unwrap_or_else(|e| e.into_inner());
        let v = prefs.auto_select_subtitle;
        if (0..=2).contains(&v) { v } else { 0 }
    }

    /// Test-only: seed the auto-subtitle mode + language the ranked-wait gate reads
    /// (`mode != 0 && lang.is_some()`), so a pin can enable the subtitle grace
    /// without a stored account document. Production never calls this.
    #[cfg(test)]
    pub fn set_subtitle_prefs_for_test(&self, mode: i64, lang: &str) {
        let mut prefs = self.prefs.lock().unwrap_or_else(|e| e.into_inner());
        prefs.auto_select_subtitle = mode;
        prefs.default_subtitle_language = lang.to_string();
    }

    /// Local (session-scoped) enable/disable override for an addon, keyed by transport URL.
    pub fn addon_enabled_override(&self, key: &str) -> Option<bool> {
        let prefs = self.prefs.lock().unwrap_or_else(|e| e.into_inner());
        prefs.addon_enabled.get(key).copied()
    }

    /// the whole map for the boot install. The durable addon set carries no
    /// record of a Settings toggle, so the shim applies these prefs to the set it starts with.
    pub fn addon_enabled_overrides(&self) -> serde_json::Map<String, Value> {
        self.prefs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .addon_overrides_map()
    }

    /// Persist a local enable/disable override for an addon into the session document.
    pub fn set_addon_enabled(&self, key: &str, enabled: bool) {
        {
            let mut prefs = self.prefs.lock().unwrap_or_else(|e| e.into_inner());
            prefs.addon_enabled.insert(key.to_string(), enabled);
        }
        if let Err(e) = self.write_prefs() {
            log_prefs_error(&e);
        }
    }

    /// Persist the session/prefs document, returning the durable write's result. Callers that
    /// seat in-memory state only once the write landed (the PIN approval) use this; the
    /// log-only [`save`](Self::save) wrapper keeps the older behaviour for the rest.
    fn try_save(&self, s: Option<&plx_stremio::nuvio::Session>) -> Result<(), String> {
        let _writing = self.write_lock.lock().unwrap_or_else(|e| e.into_inner());
        let profile = if s.is_some() { self.library.lock().unwrap_or_else(|e| e.into_inner()).profile.clone() } else { None };
        let prefs = self.prefs.lock().unwrap_or_else(|e| e.into_inner()).clone();
        save_session_file(self.store.as_deref(), s, profile.as_deref(), &prefs)
    }

    fn save(&self, s: Option<&plx_stremio::nuvio::Session>) {
        if let Err(e) = self.try_save(s) {
            log_prefs_error(&e);
        }
    }

    /// The stored session, refreshed when it is near expiry.
    fn fresh_session(&self) -> Option<plx_stremio::nuvio::Session> {
        let cur = self.session.lock().unwrap_or_else(|e| e.into_inner()).clone()?;
        match plx_stremio::nuvio::fresh(&cur) {
            Ok(s) => {
                if s.access_token != cur.access_token {
                    self.save(Some(&s));
                    *self.session.lock().unwrap_or_else(|e| e.into_inner()) = Some(s.clone());
                }
                Some(s)
            }
            Err(_) => Some(cur),
        }
    }

    /// Expose sign-out as a checked shim operation. Clears the in-memory account,
    /// removes TV PIN verifiers, wipes preferences, and removes canonical session state in
    /// `nuvio.redb`. `Ok` is returned only after the durable session removal succeeds.
    pub fn sign_out(&self) -> Result<(), String> {
        // a synthetic boot has no account to sign out. Without this guard a
        // screen's Sign out row would clear the REAL install's preferences and TV PINs.
        if self.synthetic {
            return Ok(());
        }
        {
            let mut context = self.library.lock().unwrap_or_else(|e| e.into_inner());
            *self.session.lock().unwrap_or_else(|e| e.into_inner()) = None;
            *self.prefs.lock().unwrap_or_else(|e| e.into_inner()) = Default::default();
            context.generation = context.generation.wrapping_add(1);
            context.profile = None;
            context.cached = None;
            context.refreshing = false;
            *self.pin_reset.lock().unwrap_or_else(|e| e.into_inner()) = None;
        }
        // Recovery for a forgotten TV PIN: signing out clears every local verifier. Re-signing
        // in still needs the account's QR approval on a phone, so a person holding only the TV
        // remote cannot remove a lock this way; the account owner can always get back in.
        if let Some(store) = self.store.as_deref() {
            for index in 1..=plx_stremio::nuvio::MAX_PROFILES {
                plx_nuvio_store::pins::remove(store, index)?;
            }
            plx_stremio::nuvio::log_account_event("nuvio: TV PINs cleared on sign-out");
        }
        // Signing out WIPES the install's preferences with the session: the next sign-in pulls the
        // account's own settings, and local leftovers would only disagree with them. With no
        // session and no preferences `save_session_file` removes the canonical session row.
        match self.write_prefs() {
            Ok(()) => Ok(()),
            Err(e) => {
                log_prefs_error(&e);
                Err(e)
            }
        }
    }

    /// Read the active account's saved library; failures remain failures, never an empty success.
    ///
    /// The `library` lock is held only to snapshot (pid, generation, revision, cached state)
    /// and to publish. Every RPC and the durable mirror write run with no lock held, so a
    /// profile switch or a confirmed save is no longer blocked behind this pull's network
    /// time; publishing re-checks the snapshot, mirroring [`Self::spawn_library_refresh`]'s
    /// supersession rule (see [`publish_saved_library`]). A switch that lands mid-pull drops
    /// the publish but never the caller's answer, which was fetched for the pid snapshotted
    /// at entry.
    pub fn saved_library(&self, refresh: bool) -> plx_stremio::model::Result<Vec<plx_stremio::model::MetaPreview>> {
        let session = self.fresh_session().ok_or(plx_stremio::model::Error::Status(401))?;
        let (pid_opt, generation, revision) = {
            let context = self.library.lock().unwrap_or_else(|e| e.into_inner());
            if !self.session.lock().unwrap_or_else(|e| e.into_inner()).as_ref().is_some_and(|s| s.user_id == session.user_id) {
                return Err(plx_stremio::model::Error::Status(401));
            }
            if !refresh {
                if let Some((at, rows)) = &context.cached {
                    // A durable seed is deliberately stamped old, but it must keep answering until
                    // its background revalidation lands: every reader starting its own pull is the
                    // slow launch this replaces.
                    if at.elapsed() < Duration::from_secs(60) || context.refreshing {
                        return Ok(rows.clone());
                    }
                }
            }
            (context.profile.clone(), context.generation, context.revision)
        };
        let pid = match pid_opt {
            Some(pid) => pid,
            None => {
                let pid = plx_stremio::nuvio::profiles(&session)?.first().map(|p| p.id.clone()).unwrap_or_else(|| "1".into());
                let mut context = self.library.lock().unwrap_or_else(|e| e.into_inner());
                if context.generation == generation && context.profile.is_none() {
                    context.profile = Some(pid.clone());
                }
                pid
            }
        };
        // A fresh process has no in-memory cache. Paint the profile's durable mirror first and
        // revalidate off-thread, the same stale-while-revalidate contract the catalog cache uses.
        // A missing row still pulls inline — that is a first sign-in, not a relaunch.
        if !refresh {
            if let Some(durable) = load_durable_library_row(self.store.as_deref(), &pid) {
                let stale = Instant::now()
                    .checked_sub(LIBRARY_TTL + Duration::from_secs(1))
                    .unwrap_or_else(Instant::now);
                let seeded = {
                    let mut context = self.library.lock().unwrap_or_else(|e| e.into_inner());
                    if context.generation == generation && context.refreshing {
                        if let Some((_, rows)) = &context.cached {
                            return Ok(rows.clone());
                        }
                    }
                    if context.generation == generation && !context.refreshing {
                        // Another reader may have refreshed while the durable row loaded;
                        // serve its fresh cache rather than reseeding over it. A stale cache
                        // still reseeds below, exactly as the single-lock version did.
                        if let Some((at, rows)) = &context.cached {
                            if at.elapsed() < Duration::from_secs(60) && context.profile.as_deref() == Some(pid.as_str()) {
                                return Ok(rows.clone());
                            }
                        }
                        context.profile = Some(pid.clone());
                        context.cached = Some((stale, durable.rows.clone()));
                        context.refreshing = true;
                        true
                    } else {
                        false
                    }
                };
                if seeded {
                    self.spawn_library_refresh(session.clone(), pid.clone(), generation, revision, "nuvio: My List revalidated");
                    return Ok(durable.rows);
                }
            }
        }
        let rows = plx_stremio::nuvio::saved_library(&session, &pid)?;
        // mirror the successful pull under the profile's key so a later switch can
        // paint this list during the hold, without seeding the in-memory cache with another viewer.
        // Written with no lock held and keyed by pid, so it is correct for this profile even
        // if the switch moved on meanwhile.
        store_durable_library(self.store.as_deref(), &pid, &rows);
        publish_saved_library(&self.library, &pid, generation, Some(revision), rows.clone(), false);
        Ok(rows)
    }

    /// Force one background My List revalidation for the current profile, preserving the painted
    /// rows until it lands. Used when the app returns to the foreground so another device's list
    /// changes show up without waiting out the cache window. A changed list bumps `notify` so
    /// Home and an open Watchlist re-read the rows the pull landed.
    pub fn revalidate_saved_library(&self, notify: Arc<AtomicU64>) {
        let Some(session) = self.fresh_session() else { return };
        let (pid, generation, revision, previous) = {
            let mut context = self.library.lock().unwrap_or_else(|e| e.into_inner());
            let Some(pid) = context.profile.clone() else { return };
            if context.refreshing {
                return;
            }
            let previous = context
                .cached
                .as_ref()
                .map(|(_, rows)| rows.clone())
                .unwrap_or_else(|| load_durable_library(self.store.as_deref(), &pid));
            context.refreshing = true;
            (pid, context.generation, context.revision, previous)
        };
        let library = Arc::clone(&self.library);
        let store = self.store.clone();
        let worker_guard = crate::shim_store::WorkerGuard::new(&self.workers);
        let worker_pid = pid.clone();
        let spawned = plx_base::task::spawn("nuvio-library-foreground", move || {
            let _guard = worker_guard;
            refresh_library_from_account_changed(
                store,
                session,
                worker_pid,
                library,
                generation,
                revision,
                "nuvio: My List revalidated on foreground",
                Some((previous, notify)),
            );
        });
        if spawned.is_none() {
            let mut context = self.library.lock().unwrap_or_else(|e| e.into_inner());
            if context.generation == generation && context.profile.as_deref() == Some(pid.as_str()) {
                context.refreshing = false;
            }
        }
    }

    /// Revalidate a durable My List seed off the caller's thread. A profile load can supersede this
    /// pull while it is in flight; the generation/profile check keeps that viewer's rows from being
    /// published on another person's Home.
    // A relaunch used to block Home on the account's saved-library RPC even with a fresh redb row.
    fn spawn_library_refresh(
        &self,
        session: plx_stremio::nuvio::Session,
        pid: String,
        generation: u64,
        revision: u64,
        label: &'static str,
    ) {
        let library = Arc::clone(&self.library);
        let watching = Arc::clone(&self.library);
        let watching_pid = pid.clone();
        let store = self.store.clone();
        let worker_guard = crate::shim_store::WorkerGuard::new(&self.workers);
        let spawned = plx_base::task::spawn("nuvio-library-revalidate", move || {
            let _guard = worker_guard;
            refresh_library_from_account(store, session, pid, library, generation, revision, label);
        });
        if spawned.is_none() {
            // The OS refused the thread (`task::spawn` has already logged the refusal): the
            // caller armed `refreshing` for this worker, so disarm it here — for this exact
            // generation/profile only — or every later read would keep joining a revalidation
            // that does not exist and never pull fresh.
            {
                let mut context = watching.lock().unwrap_or_else(|e| e.into_inner());
                if context.generation == generation && context.profile.as_deref() == Some(watching_pid.as_str()) {
                    context.refreshing = false;
                }
            }
            plx_stremio::nuvio::log_account_event(
                "nuvio account: My List revalidation spawn refused — refreshing cleared so the next read retries",
            );
        }
    }

    /// Explicit save/remove; confirm with a fresh pull before publishing the new state to the UI.
    ///
    /// As in [`Self::saved_library`], the lock is held only for the entry snapshot (which
    /// still clears the cache up front, so a failed save leaves no stale list behind) and
    /// the final publish; both RPCs and the durable mirror write run unlocked. A profile
    /// switch landing mid-save drops the publish (the save itself already reached the
    /// account for the snapshotted pid, and its mirror is keyed by that pid).
    pub fn set_saved(&self, meta: &plx_stremio::model::Meta, saved: bool) -> plx_stremio::model::Result<()> {
        let session = self.fresh_session().ok_or(plx_stremio::model::Error::Status(401))?;
        let (pid_opt, generation) = {
            let mut context = self.library.lock().unwrap_or_else(|e| e.into_inner());
            if !self.session.lock().unwrap_or_else(|e| e.into_inner()).as_ref().is_some_and(|s| s.user_id == session.user_id) {
                return Err(plx_stremio::model::Error::Status(401));
            }
            context.cached = None;
            (context.profile.clone(), context.generation)
        };
        let pid = match pid_opt {
            Some(pid) => pid,
            None => {
                let pid = plx_stremio::nuvio::profiles(&session)?.first().map(|p| p.id.clone()).unwrap_or_else(|| "1".into());
                let mut context = self.library.lock().unwrap_or_else(|e| e.into_inner());
                if context.generation == generation && context.profile.is_none() {
                    context.profile = Some(pid.clone());
                }
                pid
            }
        };
        plx_stremio::nuvio::save_library_item(&session, &pid, meta, saved)?;
        let rows = plx_stremio::nuvio::saved_library(&session, &pid)?;
        if rows.iter().any(|r| r.id == meta.id && r.type_ == meta.type_) != saved {
            return Err(plx_stremio::model::Error::Parse("saved library confirmation failed".into()));
        }
        // a confirmed add/remove is the freshest list this profile has; persist it
        // for the next switch hold too.
        store_durable_library(self.store.as_deref(), &pid, &rows);
        publish_saved_library(&self.library, &pid, generation, None, rows, true);
        plx_stremio::nuvio::log_account_event(if saved { "nuvio: My List add confirmed" } else { "nuvio: My List remove confirmed" });
        Ok(())
    }

    /// Report resume points to the account, for the active profile.
    pub fn push_watch_progress(&self, entries: &[plx_stremio::nuvio::WatchProgress]) -> plx_stremio::model::Result<()> {
        let session = self.fresh_session().ok_or(plx_stremio::model::Error::Status(401))?;
        if !self.session.lock().unwrap_or_else(|e| e.into_inner()).as_ref().is_some_and(|s| s.user_id == session.user_id) {
            return Err(plx_stremio::model::Error::Status(401));
        }
        // No `library` guard is held here: a push runs while the player is reporting, and
        // `load_profile` wants that lock.
        let pid = self.profile_id(&session)?;
        plx_stremio::nuvio::push_watch_progress(&session, &pid, entries)
    }

    /// Report watched history to the account, for the active profile. Batches
    /// are capped at 50 rows by the RPC body builder, so a whole-season mark
    /// is chunked here rather than refused.
    pub fn push_watched_items(&self, items: &[plx_stremio::nuvio::WatchedItem]) -> plx_stremio::model::Result<()> {
        let session = self.fresh_session().ok_or(plx_stremio::model::Error::Status(401))?;
        if !self.session.lock().unwrap_or_else(|e| e.into_inner()).as_ref().is_some_and(|s| s.user_id == session.user_id) {
            return Err(plx_stremio::model::Error::Status(401));
        }
        let pid = self.profile_id(&session)?;
        for chunk in items.chunks(50) {
            plx_stremio::nuvio::push_watched_items(&session, &pid, chunk)?;
        }
        Ok(())
    }

    /// Remove watched-history rows from the account, for the active profile.
    pub fn delete_watched_items(&self, keys: &[plx_stremio::nuvio::WatchedKey]) -> plx_stremio::model::Result<()> {
        let session = self.fresh_session().ok_or(plx_stremio::model::Error::Status(401))?;
        if !self.session.lock().unwrap_or_else(|e| e.into_inner()).as_ref().is_some_and(|s| s.user_id == session.user_id) {
            return Err(plx_stremio::model::Error::Status(401));
        }
        let pid = self.profile_id(&session)?;
        for chunk in keys.chunks(50) {
            plx_stremio::nuvio::delete_watched_items(&session, &pid, chunk)?;
        }
        Ok(())
    }

    /// Delete resume points from the account by progress key (a cleared
    /// Continue Watching card must not come back on the next pull).
    pub fn delete_watch_progress(&self, progress_keys: &[String]) -> plx_stremio::model::Result<()> {
        let session = self.fresh_session().ok_or(plx_stremio::model::Error::Status(401))?;
        if !self.session.lock().unwrap_or_else(|e| e.into_inner()).as_ref().is_some_and(|s| s.user_id == session.user_id) {
            return Err(plx_stremio::model::Error::Status(401));
        }
        let pid = self.profile_id(&session)?;
        for chunk in progress_keys.chunks(50) {
            plx_stremio::nuvio::delete_watch_progress(&session, &pid, chunk)?;
        }
        Ok(())
    }

    /// The account's watched history for the active profile.
    pub fn pull_watched_items(&self) -> plx_stremio::model::Result<Vec<plx_stremio::nuvio::WatchedItem>> {
        let session = self.fresh_session().ok_or(plx_stremio::model::Error::Status(401))?;
        if !self.session.lock().unwrap_or_else(|e| e.into_inner()).as_ref().is_some_and(|s| s.user_id == session.user_id) {
            return Err(plx_stremio::model::Error::Status(401));
        }
        let pid = self.profile_id(&session)?;
        plx_stremio::nuvio::pull_watched_items(&session, &pid)
    }

    /// The account's resume points for the active profile.
    pub fn pull_watch_progress(&self) -> plx_stremio::model::Result<Vec<plx_stremio::nuvio::WatchProgress>> {
        let session = self.fresh_session().ok_or(plx_stremio::model::Error::Status(401))?;
        if !self.session.lock().unwrap_or_else(|e| e.into_inner()).as_ref().is_some_and(|s| s.user_id == session.user_id) {
            return Err(plx_stremio::model::Error::Status(401));
        }
        let pid = self.profile_id(&session)?;
        plx_stremio::nuvio::pull_watch_progress(&session, &pid)
    }

    /// The active profile id, resolving the first profile when none was picked — the same fallback
    /// `saved_library` uses. The `library` lock is not held across the HTTP call that resolves it.
    fn profile_id(&self, session: &plx_stremio::nuvio::Session) -> plx_stremio::model::Result<String> {
        if let Some(pid) = self.library.lock().unwrap_or_else(|e| e.into_inner()).profile.clone() {
            return Ok(pid);
        }
        let pid = plx_stremio::nuvio::profiles(session)?.first().map(|p| p.id.clone()).unwrap_or_else(|| "1".into());
        self.library.lock().unwrap_or_else(|e| e.into_inner()).profile = Some(pid.clone());
        Ok(pid)
    }

    /// The plex.tv surface. `segs` are the path segments after `api/v2`.
    pub fn handle(&self, req: &Request, segs: &[&str]) -> Response {
        match (req.method.as_str(), segs) {
            ("POST", ["pins"]) => self.create_pin(),
            (_, ["pins", "qr", code]) => self.qr(code),
            (_, ["pins", id]) => self.poll_pin(id.parse().unwrap_or(-1)),
            (_, ["user"]) => self.user(),
            (_, ["user", "profile"]) => self.user_profile(req),
            // The shim really publishes intro/credits markers (chapter names, IntroDB and SkipDB), but
            // upstream gates both automatic offers and the Settings rows on this plex.tv feature
            // list. Answer only the two grants we honour; never claim a Plex Pass the shim has.
            (_, ["features"]) => Response::json(&json!([
                {"id": "intro-markers"}, {"id": "credits-markers"}
            ])),
            (_, ["resources"]) => self.resources(),
            (_, ["home", "users"]) => self.home_users(),
            ("POST", ["home", "users", uuid, "switch"]) =>
                self.switch(uuid, req.query.get("pin").map(String::as_str)),
            (_, ["ping"]) => Response::json(&json!({})),
            _ => Response::json_status(404, &json!({"error": "not available"})),
        }
    }

    fn create_pin(&self) -> Response {
        // no Supabase login from a synthetic boot. The QR screen is not part of
        // this mode and a headless run must not start a sign-in on the owner's behalf.
        if self.synthetic {
            return Response::json_status(501, &json!({"error": "sign-in unavailable in synthetic mode"}));
        }
        match plx_stremio::nuvio::start_login() {
            Ok(login) => {
                let id = self.next_pin.fetch_add(1, Ordering::Relaxed);
                let code = login.user_code.clone();
                let mut pins = self.pins.lock().unwrap_or_else(|e| e.into_inner());
                if pins.len() > 8 {
                    pins.clear();
                }
                pins.insert(id, PendingPin { login, authorized: false });
                Response::json_status(201, &json!({"id": id, "code": code, "expiresIn": 600, "authToken": null, "qr": ""}))
            }
            // The login screen reads a failure as "can't reach the service" and offers Retry.
            Err(error) => {
                log_failure("start", &error);
                Response::json_status(503, &json!({"error": "Nuvio sign-in is unavailable"}))
            },
        }
    }

    fn qr(&self, code: &str) -> Response {
        let url = self.pins.lock().unwrap_or_else(|e| e.into_inner()).values().find(|p| p.login.user_code == code).map(|p| p.login.qr_url.clone());
        match url.and_then(|u| qr_png(&u)) {
            Some(png) => Response::bytes(200, "image/png", png),
            None => Response::not_found(),
        }
    }

    fn poll_pin(&self, id: i64) -> Response {
        // Captured before the approval overwrites it: a QR for a different Nuvio account must
        // never clear this install's TV PIN, even when a reset is pending.
        let seated_user = self.session.lock().unwrap_or_else(|e| e.into_inner()).as_ref().map(|s| s.user_id.clone());
        let login = {
            let pins = self.pins.lock().unwrap_or_else(|e| e.into_inner());
            match pins.get(&id) {
                Some(p) if p.authorized => return Response::json(&json!({"id": id, "authToken": self.token})),
                Some(p) => p.login.clone(),
                None => return Response::json_status(404, &json!({"error": "unknown pin"})),
            }
        };
        match plx_stremio::nuvio::poll_login(&login) {
            Ok(Some(session)) => {
                // Seat the session only once it is durable: seating it first (the old
                // log-only save) left a signed-in TV whose session row never landed, so the
                // approval effects below fired for a sign-in a relaunch would not remember.
                match self.try_save(Some(&session)) {
                    Ok(()) => {
                        *self.session.lock().unwrap_or_else(|e| e.into_inner()) = Some(session.clone());
                        self.on_pin_approved(id, &session, seated_user.as_deref());
                        Response::json(&json!({"id": id, "code": login.user_code, "authToken": self.token}))
                    }
                    Err(e) => {
                        log_prefs_error(&e);
                        Response::json_status(500, &json!({"error": "Nuvio sign-in could not be saved"}))
                    }
                }
            }
            Ok(None) => Response::json(&json!({"id": id, "code": login.user_code, "authToken": null})),
            Err(error) => {
                log_failure("poll", &error);
                let status = match &error { plx_stremio::model::Error::Parse(s) if matches!(s.as_str(), "login expired" | "login cancelled" | "login used") => 404, _ => 503 };
                Response::json_status(status, &json!({"error": "Nuvio sign-in could not finish"}))
            },
        }
    }

    /// Everything that happens exactly once, after an approval has been observed and the session
    /// stored. Kept separate from `poll_login` so the approval-side effects can be graded without
    /// a live account backend; the HTTP answer itself is never held.
    fn on_pin_approved(&self, id: i64, session: &plx_stremio::nuvio::Session, seated_user: Option<&str>) {
        // A QR approval proves the account owner is present. Only then does a pending
        // forgot-PIN reset clear the verifier — scanning an unrelated QR cannot do it.
        let approved_same_account = seated_user.is_none_or(|old| old == session.user_id);
        if let Some((index, armed_at)) = self.pin_reset.lock().unwrap_or_else(|e| e.into_inner()).take() {
            if crate::shim_store::now_secs() - armed_at > PIN_RESET_TTL_SECS {
                // An arm left over from an abandoned QR flow must not silently eat a PIN set
                // afterwards; the viewer re-arms from Settings when they actually need it.
                plx_stremio::nuvio::log_account_event(
                    "nuvio: TV PIN reset refused — the QR reset arm had expired");
            } else if approved_same_account {
                if let Some(store) = self.store.as_deref() {
                    let _ = plx_nuvio_store::pins::remove(store, index);
                }
                plx_stremio::nuvio::log_account_event(&format!(
                    "nuvio: TV PIN reset by account QR for profile {index}"));
            } else {
                plx_stremio::nuvio::log_account_event(
                    "nuvio: TV PIN reset refused — QR approved a different account");
            }
        }
        if let Some(p) = self.pins.lock().unwrap_or_else(|e| e.into_inner()).get_mut(&id) {
            p.authorized = true;
        }
        // raise the hold BEFORE the pull starts. The addon sink lands on a worker
        // and calls `addons_changed()`; if that got there first, the hold it was meant to end would
        // be raised over an already-landed set and Home would stay in Loading until the watchdog.
        self.fire_sign_in_gate(session);
        // a fresh install has no persisted addon set, settings or My List.
        // The boot probe ran while signed OUT and could not pull any of it, so the QR
        // approval is the one guaranteed point where the account is known: pull EVERYTHING
        // for the signed-in profile here instead of waiting for a later profile pick.
        plx_stremio::nuvio::log_account_event("nuvio: sign-in — pulling account data");
        self.load_profile(None);
        self.prime_saved_library();
    }

    /// Notify the shim of the incoming profile slot. No gate installed (a host test, or a boot
    /// without the app wiring) simply does nothing — the approval itself still succeeds.
    // the app installs the gate; the shim stays owner of the hold it raises.
    fn fire_sign_in_gate(&self, session: &plx_stremio::nuvio::Session) {
        let Some(gate) = self.sign_in_gate.lock().unwrap_or_else(|e| e.into_inner()).clone() else {
            return;
        };
        let roster = plx_stremio::nuvio::profiles(session).ok();
        gate(sign_in_profile_slot(roster.as_deref(), self.active_index()));
    }

    fn user(&self) -> Response {
        // Upstream's preference client proves the token's owner by matching this identity against
        // the seated profile. A constant "nuvio" stopped matching once profiles got real uuids,
        // so Settings > Audio & subtitles answered "not authorized". Answer the CURRENT slot.
        let index = self.active_index();
        let prefs = self.prefs.lock().unwrap_or_else(|e| e.into_inner());
        Response::json(&json!({
            "id": index, "uuid": shim_profiles::uuid(index), "title": "Nuvio Native", "name": "Nuvio Native", "email": "",
            "thumb": "", "authToken": self.token, "plex_tv_token": self.token,
            "subscription": {"active": true, "features": []},
            // Upstream's playback plan reads the audio/subtitle defaults from `/api/v2/user`,
            // while Settings reads `/api/v2/user/profile`. Answering only the latter left the
            // plan with no language at all, so Subtitles > Search defaulted to English even when
            // the seated profile had saved Spanish. Mirror the same five fields here.
            "profile": {
                "autoSelectAudio":         prefs.auto_select_audio,
                "defaultAudioLanguage":    prefs.default_audio_language,
                "defaultSubtitleLanguage": prefs.default_subtitle_language,
                "autoSelectSubtitle":      prefs.auto_select_subtitle,
                "defaultSubtitleForced":   prefs.default_subtitle_forced,
            }
        }))
    }

    fn user_profile(&self, req: &Request) -> Response {
        match req.method.as_str() {
            "GET" => {
                // Snapshot the index BEFORE taking `prefs`: `active_index` locks `library`,
                // and the seat now holds library across its prefs assignment (write ->
                // library -> prefs) — this was the last prefs->library nested edge.
                let index = self.active_index();
                let prefs = self.prefs.lock().unwrap_or_else(|e| e.into_inner());
                Response::json(&json!({
                    "id": index, "uuid": shim_profiles::uuid(index), "title": "Nuvio Native", "email": "",
                    "thumb": "", "authToken": self.token,
                    "autoSelectAudio":         prefs.auto_select_audio,
                    "defaultAudioLanguage":    prefs.default_audio_language,
                    "defaultSubtitleLanguage": prefs.default_subtitle_language,
                    "autoSelectSubtitle":      prefs.auto_select_subtitle,
                    "defaultSubtitleForced":   prefs.default_subtitle_forced,
                }))
            }
            "PUT" => {
                {
                    let mut prefs = self.prefs.lock().unwrap_or_else(|e| e.into_inner());
                    for (k, v) in req.query.iter() {
                        match k.as_str() {
                            "autoSelectAudio" => { prefs.auto_select_audio = v.as_str() == "true"; }
                            "autoSelectSubtitle" => {
                                if let Ok(n) = v.parse::<i64>() { prefs.auto_select_subtitle = n; }
                            }
                            "defaultSubtitleForced" => {
                                if let Ok(n) = v.parse::<i64>() { prefs.default_subtitle_forced = n; }
                            }
                            "defaultAudioLanguage" => {
                                prefs.default_audio_language = v.trim().to_string();
                            }
                            "defaultSubtitleLanguage" => {
                                prefs.default_subtitle_language = v.trim().to_string();
                            }
                            _ => {}
                        }
                    }
                }
                match self.write_prefs() {
                    Ok(()) => {
                        // The account blob is a mirror, never the only copy: a fault here leaves
                        // the local preference in force and the next switch retries.
                        self.sync_settings_out(self.active_index());
                        Response::json(&json!({}))
                    },
                    Err(e) => {
                        log_prefs_error(&e);
                        Response::json_status(500, &json!({"error": "preferences not saved"}))
                    }
                }
            }
            _ => Response::json_status(405, &json!({"error": "method not allowed"})),
        }
    }

    fn resources(&self) -> Response {
        let origin = self.origin.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let port = origin.rsplit(':').next().and_then(|p| p.parse::<u16>().ok()).unwrap_or(0);
        Response::json(&json!([{
            "name": "Nuvio", "clientIdentifier": crate::shim_core::MACHINE_ID, "provides": "server",
            "owned": true, "home": false, "ownerId": 1, "presence": true, "accessToken": self.token,
            "httpsRequired": false, "publicAddressMatches": true,
            "connections": [{"protocol": "http", "address": "127.0.0.1", "port": port, "uri": origin,
                             "local": true, "relay": false, "IPv6": false}],
        }]))
    }

    /// `{"users": [...]}`, not a bare array: the client parses this answer into
    /// `plex::account::HomeUsers`, whose one field is `users`. A bare array arrived as "HTTP 200 but
    /// the body did not parse" (simulator, 2026-11-01), the roster came back empty, and the app
    /// silently signed in as the single default profile instead of offering the who's-watching
    /// screen.
    fn local_home_users(&self) -> Response {
        Response::json(&json!({"users": [
            {"id": 1, "uuid": "nuvio", "title": "Nuvio Native", "name": "Nuvio Native", "thumb": "", "admin": true, "guest": false, "restricted": false, "authToken": self.token, "plex_tv_token": self.token}
        ]}))
    }

    /// The real account roster. A transport fault returns 503 so `auth::grade_roster` treats it as
    /// "no verdict" and keeps the cached roster; an empty array would be read as the account
    /// having no profiles at all.
    fn home_users(&self) -> Response {
        let Some(session) = self.fresh_session() else { return self.local_home_users() };
        let profiles = match plx_stremio::nuvio::profiles(&session) {
            Ok(p) => p,
            Err(e) => {
                log_failure("roster", &e);
                return Response::json_status(503, &json!({"error": "Nuvio roster unavailable"}));
            },
        };
        let catalog = plx_stremio::nuvio::avatar_catalog().unwrap_or_default();
        let base = plx_stremio::nuvio::config().backend_url;
        let store = self.store.as_deref();
        let body = shim_profiles::home_users(&profiles, &catalog, &base, &self.token, &|index| {
            store.and_then(|s| plx_nuvio_store::pins::get(s, index)).is_some()
        });
        Response::json(&body)
    }

    /// The active profile slot, used by the fork-owned management routes and settings sync.
    pub fn active_index(&self) -> u32 {
        self.library.lock().unwrap_or_else(|e| e.into_inner())
            .profile.as_deref()
            .and_then(|s| s.parse::<u32>().ok())
            .filter(|n| (1..=plx_stremio::nuvio::MAX_PROFILES).contains(n))
            .unwrap_or(1)
    }

    /// PIN management for the fork-owned Settings screen. Setting or clearing a PIN is a local
    /// act: the public API never sees it and cannot verify it.
    pub fn set_pin(&self, index: u32, pin: Option<&str>) -> Result<(), String> {
        if !(1..=plx_stremio::nuvio::MAX_PROFILES).contains(&index) {
            return Err("invalid profile index".into());
        }
        let Some(store) = self.store.as_deref() else { return Err("the single store is not open".into()) };
        let result = match pin {
            Some(p) => {
                let verifier = plx_nuvio_store::pins::PinVerifier::new(p)
                    .ok_or_else(|| "PIN must be four digits".to_string())?;
                plx_nuvio_store::pins::put(store, index, &verifier)
            },
            None => plx_nuvio_store::pins::remove(store, index),
        };
        // A PIN deliberately set or cleared in Settings supersedes any armed forgot-PIN
        // reset for the same slot: the next QR approval must not quietly undo this change.
        if result.is_ok() {
            let mut reset = self.pin_reset.lock().unwrap_or_else(|e| e.into_inner());
            if reset.is_some_and(|(armed, _)| armed == index) {
                *reset = None;
            }
        }
        result
    }

    /// Arm a forgotten-PIN reset for one slot. The verifier is removed only when the QR sign-in
    /// that follows is approved by the account — never on this call alone.
    pub fn arm_pin_reset(&self, index: u32) -> Result<(), String> {
        if !(1..=plx_stremio::nuvio::MAX_PROFILES).contains(&index) {
            return Err("invalid profile index".into());
        }
        *self.pin_reset.lock().unwrap_or_else(|e| e.into_inner()) =
            Some((index, crate::shim_store::now_secs()));
        Ok(())
    }

    pub fn pin_locked(&self, index: u32) -> bool {
        self.store.as_deref().and_then(|s| plx_nuvio_store::pins::get(s, index)).is_some()
    }

    /// Does this PIN open the slot? A slot with no verifier accepts any digits — there is nothing
    /// to check, and the account's advisory flag must never lock the only profile out.
    pub fn pin_allows(&self, index: u32, pin: Option<&str>) -> bool {
        match self.store.as_deref().and_then(|s| plx_nuvio_store::pins::get(s, index)) {
            None => true,
            Some(verifier) => pin.is_some_and(|p| verifier.verify(p)),
        }
    }

    fn switch(&self, uuid: &str, pin: Option<&str>) -> Response {
        let index = match shim_profiles::index_of(uuid) {
            Some(n) => n,
            // The signed-out/local tile keeps its old uuid and simply reloads the local set.
            None if uuid == "nuvio" => {
                self.load_profile(None);
                return Response::json(&json!({"id": 1, "uuid": uuid, "title": "Nuvio", "authToken": self.token}));
            },
            None => return Response::json_status(404, &json!({"error": "unknown profile"})),
        };
        // The switch answer's `title` is what the app writes as the seated profile's display
        // name — the chip reads it back. Return the account's actual profile name, not the
        // product name, or every pick labels itself "Nuvio".
        let mut title = "Nuvio".to_string();
        if let Some(session) = self.fresh_session() {
            match plx_stremio::nuvio::profiles(&session) {
                Ok(rows) => match shim_profiles::profile_title(&rows, index) {
                    Some(name) => title = name,
                    None => return Response::json_status(404, &json!({"error": "unknown profile"})),
                },
                Err(e) => { log_failure("roster", &e); return Response::json_status(503, &json!({"error": "Nuvio roster unavailable"})); },
            }
        }
        if !self.pin_allows(index, pin) {
            return Response::json_status(401, &json!({"error": "wrong PIN"}));
        }
        self.load_profile(Some(index.to_string().as_str()));
        Response::json(&json!({"id": index, "uuid": uuid, "title": title, "authToken": self.token}))
    }

    /// Fetch a profile's addons (the first profile when `None`) and hand them to the sink, off the
    /// request: manifests are fetched per addon.
    pub fn load_profile(&self, profile: Option<&str>) {
        self.load_profile_gated(profile, None);
    }

    /// [`load_profile`](Self::load_profile) with an optional generation gate on the bump:
    /// when `expected_generation` is `Some`, the load abandons itself if the library
    /// generation moved since the caller snapshotted it (a newer load owns the context).
    fn load_profile_gated(&self, profile: Option<&str>, expected_generation: Option<u64>) {
        let Some(session) = self.fresh_session() else {
            plx_stremio::nuvio::log_account_event("nuvio: profile load skipped — no account session");
            return;
        };
        let Some(sink) = self.sink.lock().unwrap_or_else(|e| e.into_inner()).clone() else {
            plx_stremio::nuvio::log_account_event("nuvio: profile load skipped — no addon sink");
            return;
        };
        plx_stremio::nuvio::log_account_event(&format!("nuvio: profile load started — {profile:?}"));
        let watch_sink = self.watch_sink.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let hold_arm = self.hold_arm.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let profile = profile.map(str::to_string);
        let previous = self.active_index();
        let library = self.library.clone();
        let prefs = self.prefs.clone();
        let write_lock = Arc::clone(&self.write_lock);
        // Mark unresolved immediately, so no request can retain the previous profile's library.
        let generation = {
            let mut context = library.lock().unwrap_or_else(|e| e.into_inner());
            if expected_generation.is_some_and(|expected| context.generation != expected) {
                plx_stremio::nuvio::log_account_event(
                    "nuvio: seated reload skipped — the profile changed while it was queued");
                return;
            }
            context.generation = context.generation.wrapping_add(1);
            context.profile = profile.clone();
            context.cached = None;
            context.refreshing = false;
            context.generation
        };
        let explicit = profile.is_some();
        // Spawn a clone set so a refused spawn can run the same worker inline (the
        // `shim_core` start_on fallback pattern): the generation above has already been
        // armed, so silently dropping the worker would leave this load unresolved until
        // some later route happened to re-trigger it.
        let (spawn_session, spawn_profile, spawn_library, spawn_prefs, spawn_write_lock, spawn_store, spawn_sink, spawn_watch_sink, spawn_hold_arm) = (
            session.clone(),
            profile.clone(),
            Arc::clone(&library),
            Arc::clone(&prefs),
            Arc::clone(&write_lock),
            self.store.clone(),
            Arc::clone(&sink),
            watch_sink.clone(),
            hold_arm.clone(),
        );
        let worker_guard = crate::shim_store::WorkerGuard::new(&self.workers);
        let spawned = std::thread::Builder::new().name("pmsshim-profile".into()).spawn(move || {
            let _guard = worker_guard;
            run_profile_load(
                spawn_session, spawn_profile, previous, generation, explicit,
                spawn_library, spawn_prefs, spawn_write_lock, spawn_store, spawn_sink, spawn_watch_sink, spawn_hold_arm,
            );
        });
        if let Err(e) = spawned {
            plx_stremio::nuvio::log_account_event(&format!(
                "nuvio: profile load thread spawn refused ({e}) — running the load inline"
            ));
            run_profile_load(
                session, profile, previous, generation, explicit,
                library, prefs, write_lock, self.store.clone(), sink, watch_sink, hold_arm,
            );
        }
    }

    /// Prime My List at sign-in. A fresh install has no persisted library cache, and the boot
    /// probe ran while signed out, so the first Home/Watchlist reads would otherwise pull it
    /// themselves — after the picker, in the user's path.
    fn prime_saved_library(&self) {
        let Some(session) = self.fresh_session() else { return };
        // Snapshot under the lock, then DROP it before any RPC: the profiles resolve is a
        // network call and must never run with `library` held (the S4 pattern). The
        // generation/revision snapshot still guards the spawned refresh's publish.
        let (snap_pid, generation, revision) = {
            let c = self.library.lock().unwrap_or_else(|e| e.into_inner());
            (c.profile.clone(), c.generation, c.revision)
        };
        let pid = prime_pid(snap_pid, || {
            plx_stremio::nuvio::profiles(&session)
                .ok()
                .and_then(|p| p.first().map(|p| p.id.clone()))
        });
        let library = Arc::clone(&self.library);
        let store = self.store.clone();
        let worker_guard = crate::shim_store::WorkerGuard::new(&self.workers);
        let _ = plx_base::task::spawn("nuvio-signin-library", move || {
            let _guard = worker_guard;
            refresh_library_from_account(store, session, pid, library, generation, revision, "nuvio: sign-in — My List pulled");
        });
    }
}

/// The worker half of [`Account::load_profile`], factored out so a refused thread spawn can
/// run the identical load inline instead of dropping it (see the spawn site). Every argument
/// is the snapshot `load_profile` took under its locks; the generation checks inside are what
/// supersede this load if a newer one lands while it resolves.
/// (Written verbatim from the former spawn closure; bundling the arguments into a struct
/// would hide which snapshot each lock protected.)
#[allow(clippy::too_many_arguments)]
fn run_profile_load(
    session: plx_stremio::nuvio::Session,
    profile: Option<String>,
    previous: u32,
    generation: u64,
    explicit: bool,
    library: Arc<Mutex<LibraryContext>>,
    prefs: Arc<Mutex<AccountPrefs>>,
    write_lock: Arc<Mutex<()>>,
    store: Option<Arc<plx_nuvio_store::Store>>,
    sink: AddonSink,
    watch_sink: Option<WatchSink>,
    hold_arm: Option<HoldArm>,
) {
    if library.lock().unwrap_or_else(|e| e.into_inner()).generation != generation { return; }
    let pid = profile.clone().or_else(|| plx_stremio::nuvio::profiles(&session).ok().and_then(|p| p.first().map(|p| p.id.clone()))).unwrap_or_else(|| "1".into());
    let index = pid.parse::<u32>().unwrap_or(1);
    let switching = explicit && previous != index;
    // Publish the OLD profile's prefs before replacing them, then pull the new profile's
    // blob. Both calls are network-bound and run before any store lock is taken.
    if switching { sync_settings_out(&session, previous, &prefs); }
    let incoming = sync_settings_in(&session, index, switching, &prefs);
    if !seat_loaded_prefs(&session, &pid, generation, incoming, &library, &prefs, &write_lock, store.as_deref()) {
        return;
    }
    activate_loaded_profile(
        store.as_deref(), &library, generation, index, explicit, &prefs, &sink, watch_sink, hold_arm,
        || plx_stremio::nuvio::addons(&session, &pid),
    );
}

/// Seat a resolved profile: publish its id as the active one, replace the in-memory prefs
/// with the pulled blob (or keep the current ones when the pull faulted), and persist the
/// session document. Returns `false` when this load was superseded (a newer load owns the
/// library context) and must install nothing.
///
/// The write lock is the same one `write_prefs` takes: a preference saved while the profile
/// resolves must not be overwritten by a snapshot taken before it.
///
/// **Lock order is write-then-library, matching `write_prefs`/`try_save`, and neither guard
/// outlives this fn.** The write lock is taken FIRST — taking `library` and then waiting
/// for the write lock deadlocked against a prefs save (reproduced on the host by
/// `a_profile_seat_and_a_prefs_save_cannot_deadlock_on_lock_order`, and seen live on the TV
/// as load workers parked with no fetch in flight). The library guard is then held across
/// the generation recheck, the profile publication, the prefs assignment and the durable
/// save, so a switch or sign-out landing mid-seat cannot be overwritten by this load's
/// snapshot; both guards drop on return, before the caller fetches manifests (holding the
/// write lock across the fetch parked every later reload and prefs save behind the
/// slowest manifest).
#[allow(clippy::too_many_arguments)]
fn seat_loaded_prefs(
    session: &plx_stremio::nuvio::Session,
    pid: &str,
    generation: u64,
    incoming: Option<serde_json::Map<String, Value>>,
    library: &Arc<Mutex<LibraryContext>>,
    prefs: &Arc<Mutex<AccountPrefs>>,
    write_lock: &Arc<Mutex<()>>,
    store: Option<&plx_nuvio_store::Store>,
) -> bool {
    let writing = write_lock.lock().unwrap_or_else(|e| e.into_inner());
    let mut context = library.lock().unwrap_or_else(|e| e.into_inner());
    // A newer load may have superseded this one while it waited for the write lock: its
    // seat already landed (or will), and this snapshot must touch nothing.
    if context.generation != generation { return false; }
    context.profile = Some(pid.to_string());
    let p = incoming
        .map(|m| AccountPrefs::from_map(&m))
        .unwrap_or_else(|| prefs.lock().unwrap_or_else(|e| e.into_inner()).clone());
    *prefs.lock().unwrap_or_else(|e| e.into_inner()) = p.clone();
    if let Err(e) = save_session_file(store, Some(session), Some(pid), &p) {
        log_prefs_error(&e);
    }
    drop(context);
    drop(writing);
    true
}

/// The profile id a sign-in prime pulls for: the cached one if the snapshot named one,
/// else the first profile the account resolves (called with no lock held), else `"1"`.
/// Boot-seed semantics identical to the former locked version.
fn prime_pid<F: FnOnce() -> Option<String>>(snapshot: Option<String>, resolve: F) -> String {
    snapshot.or_else(resolve).unwrap_or_else(|| "1".into())
}

/// Publish one pulled My List into the in-memory cache, only while the profile load that
/// asked for it is still current: generation unchanged, profile still `pid`, and (when
/// `revision` is given) no confirmed save has landed since the pull started. This is the
/// same supersession rule [`refresh_library_from_account`] applies, factored out so the
/// inline pulls in `saved_library`/`set_saved` can drop the `library` lock across their
/// RPCs and still never publish one viewer's rows over another's. Returns whether the
/// rows were published.
fn publish_saved_library(
    library: &Mutex<LibraryContext>,
    pid: &str,
    generation: u64,
    revision: Option<u64>,
    rows: Vec<plx_stremio::model::MetaPreview>,
    bump_revision: bool,
) -> bool {
    let mut context = library.lock().unwrap_or_else(|e| e.into_inner());
    if context.generation != generation {
        return false;
    }
    if revision.is_some_and(|r| r != context.revision) {
        return false;
    }
    if context.profile.as_deref().is_some_and(|p| p != pid) {
        return false;
    }
    context.profile = Some(pid.to_string());
    context.cached = Some((Instant::now(), rows));
    context.refreshing = false;
    if bump_revision {
        context.revision = context.revision.wrapping_add(1);
    }
    true
}

/// The shared body of a My List account pull. Writes the durable mirror on success and publishes
/// the rows to the in-memory cache only while the profile load that asked for them is still the
/// current one. `label` is logged on success; faults go through the account's failure logger.
fn refresh_library_from_account(
    store: Option<Arc<plx_nuvio_store::Store>>,
    session: plx_stremio::nuvio::Session,
    pid: String,
    library: Arc<Mutex<LibraryContext>>,
    generation: u64,
    revision: u64,
    label: &'static str,
) {
    refresh_library_from_account_changed(
        store,
        session,
        pid,
        library,
        generation,
        revision,
        label,
        None,
    );
}

/// Compare two My List pulls by their serialized rows: order, ids and metadata all count, and a
/// serialization fault conservatively reports a change so the reader re-reads.
fn saved_library_rows_differ(before: &[plx_stremio::model::MetaPreview], after: &[plx_stremio::model::MetaPreview]) -> bool {
    match (serde_json::to_vec(before), serde_json::to_vec(after)) {
        (Ok(before), Ok(after)) => before != after,
        _ => true,
    }
}

#[allow(clippy::too_many_arguments)]
fn refresh_library_from_account_changed(
    store: Option<Arc<plx_nuvio_store::Store>>,
    session: plx_stremio::nuvio::Session,
    pid: String,
    library: Arc<Mutex<LibraryContext>>,
    generation: u64,
    revision: u64,
    label: &'static str,
    baselines: Option<(Vec<plx_stremio::model::MetaPreview>, Arc<AtomicU64>)>,
) {
    match plx_stremio::nuvio::saved_library(&session, &pid) {
        Ok(rows) => {
            // Persist first: this is the mirror a later boot or switch paints from.
            store_durable_library(store.as_deref(), &pid, &rows);
            let mut changed = false;
            let mut c = library.lock().unwrap_or_else(|e| e.into_inner());
            if c.generation != generation || c.revision != revision
                || c.profile.as_deref() != Some(pid.as_str())
            {
                return;
            }
            if let Some((before, _)) = &baselines {
                changed = saved_library_rows_differ(before, &rows);
            }
            c.cached = Some((Instant::now(), rows));
            c.refreshing = false;
            plx_stremio::nuvio::log_account_event(label);
            drop(c);
            if let Some((_, notify)) = baselines {
                if changed {
                    notify.fetch_add(1, Ordering::Relaxed);
                    plx_stremio::nuvio::log_account_event(
                        "nuvio account: My List changed — Home and Watchlist re-read queued",
                    );
                }
            }
        }
        Err(e) => {
            let mut c = library.lock().unwrap_or_else(|e| e.into_inner());
            if c.generation == generation && c.revision == revision {
                c.refreshing = false;
            }
            log_failure("My List revalidation", &e);
        }
    }
}

/// Publish one profile's prefs as its native settings blob. Best effort: a transport fault leaves
/// the local copy authoritative for this run, and the next switch or preference edit retries.
fn sync_settings_out(session: &plx_stremio::nuvio::Session, index: u32,
    prefs: &Arc<Mutex<AccountPrefs>>) {
    let snapshot = prefs.lock().unwrap_or_else(|e| e.into_inner()).clone();
    if let Err(e) = plx_stremio::nuvio::put_profile_settings(session, index, &snapshot.to_map()) {
        log_failure("settings push", &e);
    }
}

/// Pull one profile's native settings blob. `fresh` starts from an empty map for a real switch so
/// one profile's prefs never leak into another; a boot/sign-in keeps local-only keys.
fn sync_settings_in(session: &plx_stremio::nuvio::Session, index: u32, fresh: bool,
    prefs: &Arc<Mutex<AccountPrefs>>) -> Option<serde_json::Map<String, Value>> {
    match plx_stremio::nuvio::profile_settings(session, index) {
        Ok(remote) => {
            let base = if fresh { serde_json::Map::new() }
                else { prefs.lock().unwrap_or_else(|e| e.into_inner()).to_map() };
            Some(shim_profiles::merge_settings(&remote, &base))
        },
        Err(e) => { log_failure("settings pull", &e); None },
    }
}

/// **The half of [`Account::load_profile`] that installs what the profile resolved.** `fetch` is
/// the addon lookup, injected so the ordering and the supersession rule can be graded on the host
/// without a backend.
///
/// **The profile's addons are installed BEFORE the watch pull**, and that order is load-bearing:
/// `pull_account_watch` builds each resume point's row through the addon backend (`Shim::row`),
/// and `WatchState::in_progress` drops an entry whose row snapshot is missing. Pulling first
/// stored the position with no row, so Continue Watching stayed empty until a restart ran the
/// pull against the real addons.
///
/// `arm` (when installed) fires immediately before the sink installs — or, on the paths
/// where nothing installs (empty answer, failed fetch), before the watch pull below — so
/// the shim's hold defers its release until that pull finishes: the first paint then
/// carries the merged Continue Watching instead of painting durable rows and repainting
/// when the merge lands. Arming is a no-op when no hold is up.
///
/// `explicit` marks a load the viewer (or a seated reload) asked for by slot, as opposed to
/// the implicit first-profile load: only an explicit load installs an empty resolved set
/// (see the branch below).
// Eight injected seams, each graded by the tests below; bundling them into a struct
// would hide the ordering this fn exists to pin.
#[allow(clippy::too_many_arguments)]
fn activate_loaded_profile<F>(
    store: Option<&plx_nuvio_store::Store>,
    library: &Mutex<LibraryContext>,
    generation: u64,
    index: u32,
    explicit: bool,
    prefs: &Mutex<AccountPrefs>,
    sink: &AddonSink,
    watch_sink: Option<WatchSink>,
    arm: Option<HoldArm>,
    fetch: F,
) where
    F: FnOnce() -> plx_stremio::model::Result<Vec<plx_stremio::model::Addon>>,
{
    let mut armed = false;
    if library.lock().unwrap_or_else(|e| e.into_inner()).generation != generation {
        return;
    }
    // The fetch can take the manifest deadline (15 s), so a newer profile load may land while it
    // is out. Nothing this worker resolved belongs to the current profile any more, so install
    // neither set and pull neither history.
    let addons = fetch();
    // a fresh install showed "addons not pulled" with no failure line. Make the
    // fetch verdict explicit so the next device log can tell a network failure from an empty set.
    match &addons {
        Ok(a) => plx_stremio::nuvio::log_account_event(&format!(
            "nuvio: profile addons resolved — {} addon(s)", a.len())),
        Err(e) => log_failure("profile addons", e),
    }
    if library.lock().unwrap_or_else(|e| e.into_inner()).generation != generation {
        return;
    }
    if let Ok(addons) = addons {
        // remember the ACCOUNT's addon fingerprint BEFORE local enable/disable
        // overrides are applied. The boot probe reads the account's rows and must compare like
        // with like, or a viewer's local toggle would force a full account re-fetch every launch.
        // Computed now, stamped only after the sink reports its durable persist landed:
        // stamping first blessed a set whose file write failed, and the boot probe then
        // compared equal against the stale durable set forever.
        let account_fp = plx_stremio::nuvio::addon_set_fingerprint(&addons);
        let mut set = plx_stremio::addons::AddonSet { addons };
        if !set.addons.is_empty() {
            // Apply session-scoped enable/disable overrides from the session document. The same
            // helper serves the boot install, so the two paths cannot drift apart.
            let overrides = prefs
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .addon_overrides_map();
            crate::shim_backend::apply_addon_overrides(&mut set, &overrides);
            plx_stremio::nuvio::log_account_event("nuvio: profile addons installed");
            // Re-check immediately before arming/installing: a newer load that completed
            // its whole fetch in the gap above owns the backend now.
            if library.lock().unwrap_or_else(|e| e.into_inner()).generation != generation {
                return;
            }
            if !armed {
                if let Some(arm) = &arm {
                    arm();
                }
                armed = true;
            }
            if sink(set) {
                if let Some(store) = store {
                    let _ = store.put(plx_nuvio_store::Table::InstallPrefs, "account_addons_fp", account_fp.as_bytes());
                }
            }
        } else if explicit {
            // An explicit load (a profile pick, or a seated reload after a *Share main
            // addons* flip) resolved the account's real set and it is empty: installing the
            // empty set is what clears the borrowed set and its catalogues. Installing
            // nothing left the previous profile's addons live indefinitely. An implicit
            // first load keeps the boot set standing (below) — a transient empty answer
            // there must not wipe a warm install, and its fingerprint probe re-resolves
            // once the backend answers again.
            plx_stremio::nuvio::log_account_event(
                "nuvio: profile addons empty — installing the empty set");
            if library.lock().unwrap_or_else(|e| e.into_inner()).generation != generation {
                return;
            }
            if !armed {
                if let Some(arm) = &arm {
                    arm();
                }
                armed = true;
            }
            if sink(set) {
                if let Some(store) = store {
                    let _ = store.put(plx_nuvio_store::Table::InstallPrefs, "account_addons_fp", account_fp.as_bytes());
                }
            }
        } else {
            plx_stremio::nuvio::log_account_event(
                "nuvio: profile addons empty — no addon set installed");
        }
    }
    if library.lock().unwrap_or_else(|e| e.into_inner()).generation != generation {
        return;
    }
    // No set installed (empty answer or failed fetch): arm here so the pull's finish
    // still releases the hold instead of leaving it to the watchdog.
    if !armed {
        if let Some(arm) = &arm {
            arm();
        }
    }
    if let Some(watch) = watch_sink {
        watch(index);
    }
}

/// A QR code PNG the way plex.tv serves one (RGBA, opaque modules on transparent, 8 px modules,
/// 4-module quiet zone).
pub fn qr_png(text: &str) -> Option<Vec<u8>> {
    let qr = qrcodegen::QrCode::encode_text(text, qrcodegen::QrCodeEcc::Medium).ok()?;
    let (scale, border) = (8i32, 4i32);
    let side = (qr.size() + border * 2) * scale;
    // plex.tv's shape: WHITE modules on a TRANSPARENT ground, which the login screen tints dark over
    // its own white card (an opaque image drew as a solid black square).
    let mut pixels = Vec::with_capacity((side * side * 4) as usize);
    for y in 0..side {
        for x in 0..side {
            let dark = qr.get_module(x / scale - border, y / scale - border);
            pixels.extend_from_slice(if dark { &[255, 255, 255, 255] } else { &[255, 255, 255, 0] });
        }
    }
    let mut out = Vec::new();
    {
        let mut enc = png::Encoder::new(&mut out, side as u32, side as u32);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        let mut w = enc.write_header().ok()?;
        w.write_image_data(&pixels).ok()?;
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());
    fn serial() -> std::sync::MutexGuard<'static, ()> {
        SERIAL.lock().unwrap_or_else(|e| e.into_inner())
    }
    use std::sync::atomic::AtomicU64;

    /// Each test passes its own temp store into the account it builds: no process-wide
    /// install, so one test's session/PIN rows can never leak into another's account.
    fn test_store() -> Arc<plx_nuvio_store::Store> {
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("nuvio-account-test-store-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        plx_nuvio_store::Store::open_at(&dir.join("t.redb")).unwrap()
    }

    /// A directory of this test's own: the process id alone is shared by every test in the
    /// binary, so two preference tests would share one legacy-migration directory.
    fn temp_dir() -> std::path::PathBuf {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let dir = std::env::temp_dir().join(format!(
            "nuvio-prefs-test-{}-{nanos}-{n}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("test dir");
        dir
    }

    /// a synthetic boot on a TV with a signed-in household account must not
    /// inherit that identity, start a login, or push progress to it.
    #[test]
    fn synthetic_account_is_signed_out_and_cannot_write_account_state() {
        let store = test_store();
        let account = super::Account::new_synthetic(Some(store.clone()), "tok");
        assert!(!account.signed_in(), "synthetic boots never inherit a stored session");
        assert!(account.push_watch_progress(&[]).is_err(), "no session means no account push");

        let req = crate::shim_http::Request {
            method: "POST".into(),
            path: "/api/v2/pins".into(),
            query: std::collections::HashMap::new(),
            headers: std::collections::HashMap::new(),
            body: Vec::new(),
        };
        let response = account.handle(&req, &["pins"]);
        assert_eq!(response.status, 501, "a headless run must not start a real sign-in");
    }

    /// The answer shape the CLIENT parses (`plex::account::HomeUsers` has one field, `users`). A
    /// bare array made the roster empty on the simulator, so the who's-watching screen never
    /// appeared and the app used the single default profile.
    #[test]
    fn home_users_answers_the_wrapper_object_the_client_parses() {
        let store = test_store();
        let dir = temp_dir();
        let account = super::Account::new(Some(store.clone()), Some(&dir), "tok");
        let req = crate::shim_http::Request {
            method: "GET".into(),
            path: "/api/v2/home/users".into(),
            query: std::collections::HashMap::new(),
            headers: std::collections::HashMap::new(),
            body: Vec::new(),
        };
        let response = account.handle(&req, &["home", "users"]);
        let body: serde_json::Value = serde_json::from_slice(&response.body).expect("JSON");
        assert!(body.is_object(), "a bare array is not parseable by the client: {body}");
        let users = body["users"].as_array().expect("users");
        assert_eq!(users.len(), 1);
        assert_eq!(users[0]["uuid"], "nuvio");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The account's `pin_enabled` is advisory; only a verifier WE hold locks a slot. A slot with
    /// no verifier takes any digits, so a locked single-profile account can still open its one
    /// profile.
    #[test]
    fn only_a_tv_verifier_locks_a_profile() {
        let _serial = serial();
        let store = test_store();
        let dir = temp_dir();
        let account = super::Account::new(Some(store.clone()), Some(&dir), "tok");
        assert!(account.pin_allows(1, None));
        assert!(account.pin_allows(1, Some("whatever")));
        assert!(!account.pin_locked(1));
        account.set_pin(2, Some("4821")).unwrap();
        assert!(account.pin_locked(2));
        assert!(!account.pin_allows(2, None));
        assert!(!account.pin_allows(2, Some("4822")));
        assert!(account.pin_allows(2, Some("4821")));
        account.set_pin(2, None).unwrap();
        assert!(account.pin_allows(2, Some("anything")));
        assert!(account.set_pin(7, Some("1234")).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A PIN deliberately set (or cleared) after arming supersedes the arm: the next QR
    /// approval must not quietly undo the change the viewer just made in Settings.
    #[test]
    fn setting_a_pin_disarms_an_armed_reset_for_the_same_slot() {
        let _serial = serial();
        let store = test_store();
        let dir = temp_dir();
        let account = super::Account::new(Some(store.clone()), Some(&dir), "tok");
        account.set_pin(2, Some("4821")).unwrap();
        account.arm_pin_reset(2).unwrap();
        account.set_pin(2, Some("9357")).unwrap();
        assert!(
            account.pin_reset.lock().unwrap_or_else(|e| e.into_inner()).is_none(),
            "the deliberate change disarmed the pending reset"
        );
        assert!(account.pin_allows(2, Some("9357")));
        // Arming a DIFFERENT slot is untouched by a set on this one.
        account.arm_pin_reset(3).unwrap();
        account.set_pin(2, Some("4821")).unwrap();
        assert!(
            account.pin_reset.lock().unwrap_or_else(|e| e.into_inner()).is_some_and(|(i, _)| i == 3),
            "a set on slot 2 does not disarm slot 3's recovery"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Arming recovery must not itself unlock anything; only the QR approval does.
    #[test]
    fn arming_a_pin_reset_keeps_the_lock_until_qr_approval() {
        let _serial = serial();
        let store = test_store();
        let dir = temp_dir();
        let account = super::Account::new(Some(store.clone()), Some(&dir), "tok");
        account.set_pin(2, Some("4821")).unwrap();
        assert!(account.arm_pin_reset(2).is_ok());
        assert!(account.pin_locked(2), "a link to a QR is not proof of account ownership");
        assert!(account.arm_pin_reset(7).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_switch_uuid_outside_slots_one_to_six_is_refused() {
        let store = test_store();
        let dir = temp_dir();
        let account = super::Account::new(Some(store.clone()), Some(&dir), "tok");
        let req = crate::shim_http::Request {
            method: "POST".into(),
            path: "/api/v2/home/users/nuvio-profile-7/switch".into(),
            query: std::collections::HashMap::new(),
            headers: std::collections::HashMap::new(),
            body: Vec::new(),
        };
        let response = account.handle(&req, &["home", "users", "nuvio-profile-7", "switch"]);
        assert_eq!(response.status, 404);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn qr_is_a_png() {
        assert!(super::qr_png("https://example.invalid/tv?code=ABCD").unwrap().starts_with(&[0x89, b'P', b'N', b'G']));
    }

    /// The roster is authoritative for the slot to hold; the seated slot only covers a roster the
    /// account could not answer. Zero is never a valid target for the shim hold.
    // pin the slot resolution the sign-in hold depends on.
    #[test]
    fn sign_in_slot_prefers_the_account_roster_and_falls_back_to_the_seated_slot() {
        let roster = vec![plx_stremio::nuvio::Profile {
            id: "4".into(), index: 4, ..Default::default()
        }];
        assert_eq!(super::sign_in_profile_slot(Some(&roster), 1), 4);
        assert_eq!(super::sign_in_profile_slot(Some(&[]), 3), 3);
        assert_eq!(super::sign_in_profile_slot(None, 2), 2);
        assert_eq!(super::sign_in_profile_slot(None, 0), 1);
        let out_of_range = vec![plx_stremio::nuvio::Profile {
            id: "99".into(), index: 99, ..Default::default()
        }];
        assert_eq!(super::sign_in_profile_slot(Some(&out_of_range), 2), 2);
    }

    /// One approval fires the gate exactly once with the resolved slot. A second poll of the same
    /// PIN is the client re-checking an already-approved login: it takes the early return and must
    /// not raise another hold over the one the account pull is still working through.
    // guard against a second hold replacing the one the account pull is using.
    #[test]
    fn qr_approval_fires_the_sign_in_gate_once_with_the_resolved_profile_slot() {
        let _serial = serial();
        let store = test_store();
        let _ = store.remove(plx_nuvio_store::Table::AccountSession, "session");
        let dir = temp_dir();
        let account = super::Account::new(Some(store.clone()), Some(&dir), "tok");
        account.library.lock().unwrap_or_else(|e| e.into_inner()).profile = Some("3".into());
        let calls = Arc::new(Mutex::new(Vec::new()));
        let recorded = Arc::clone(&calls);
        account.set_sign_in_gate(Arc::new(move |slot| {
            recorded.lock().unwrap_or_else(|e| e.into_inner()).push(slot);
        }));
        let id = 1_000_001;
        account.pins.lock().unwrap_or_else(|e| e.into_inner()).insert(id, PendingPin {
            login: plx_stremio::nuvio::DeviceLogin {
                qr_url: "https://example.invalid".into(), user_code: "ABCD".into(),
                poll_interval_secs: 3, handle: String::new(),
            },
            authorized: false,
        });
        let session = plx_stremio::nuvio::Session {
            access_token: "tok".into(), refresh_token: "refresh".into(), user_id: "u".into(),
            expires_at_unix: (crate::shim_store::now_secs() + 3600) as u64,
        };
        account.on_pin_approved(id, &session, None);
        assert_eq!(*calls.lock().unwrap_or_else(|e| e.into_inner()), vec![3]);
        assert!(account.pins.lock().unwrap_or_else(|e| e.into_inner())[&id].authorized);

        let response = account.poll_pin(id);
        assert_eq!(response.status, 200, "an approved PIN keeps answering the token");
        assert_eq!(
            *calls.lock().unwrap_or_else(|e| e.into_inner()), vec![3],
            "a repeated poll of an approved PIN must not fire the gate again"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `try_save` is the fallible save the PIN approval seats its session on: with the store
    /// open it persists the session row and reports Ok. (The Err arm needs a store that
    /// refuses — the process-wide test store cannot be one — so only the Ok contract is
    /// pinned here; `poll_pin`'s no-seat-on-Err branch rides on this signature.)
    #[test]
    fn try_save_persists_the_session_row() {
        let _serial = serial();
        let store = test_store();
        let _ = store.remove(plx_nuvio_store::Table::AccountSession, "session");
        let dir = temp_dir();
        let account = super::Account::new(Some(store.clone()), Some(&dir), "tok");
        let session = plx_stremio::nuvio::Session {
            access_token: "tok-try".into(), refresh_token: "refresh".into(), user_id: "u".into(),
            expires_at_unix: (crate::shim_store::now_secs() + 3600) as u64,
        };
        account.try_save(Some(&session)).expect("the session row must persist");
        let bytes = store.get(plx_nuvio_store::Table::AccountSession, "session").expect("session row should be written");
        let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(v["access_token"], "tok-try");
        // Leave the shared store as found: later tests open accounts over this same row.
        let _ = store.remove(plx_nuvio_store::Table::AccountSession, "session");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Typed prefs stay as tolerant as the old stringly map: a wrong-typed stored
    /// value reads as the default (never fails the document), a non-bool addon
    /// override is dropped, unknown keys survive in `extra`, and serialization
    /// stays sparse so boot blob merges keep their absent-vs-set meaning.
    #[test]
    fn typed_prefs_are_tolerant_sparse_and_keep_unknown_keys() {
        let map: serde_json::Map<String, Value> = serde_json::from_value(json!({
            "autoSelectAudio": "yes",
            "defaultAudioLanguage": 3,
            "autoSelectSubtitle": "2",
            "defaultSubtitleForced": 2,
            "addonEnabled": {"https://a.example/manifest.json": true, "https://b.example/manifest.json": "off"},
            "futurePreference": {"nested": [1, 2]},
        }))
        .unwrap();
        let prefs = AccountPrefs::from_map(&map);
        assert!(!prefs.auto_select_audio, "a non-bool reads as the default");
        assert_eq!(prefs.default_audio_language, "", "a non-string reads as the default");
        assert_eq!(prefs.auto_select_subtitle, 0, "a stringly number reads as the default");
        assert_eq!(prefs.default_subtitle_forced, 2);
        assert_eq!(prefs.addon_enabled.len(), 1, "a non-bool override is dropped, not fatal");
        assert_eq!(prefs.extra.get("futurePreference"), Some(&json!({"nested": [1, 2]})));
        let round = prefs.to_map();
        assert!(!round.contains_key("autoSelectAudio"), "defaults serialize absent (sparse)");
        assert!(!round.contains_key("autoSelectSubtitle"));
        assert_eq!(round.get("defaultSubtitleForced"), Some(&json!(2)));
        assert!(round.contains_key("futurePreference"), "unknown keys round-trip");
        assert!(AccountPrefs::default().is_empty());
        assert!(!prefs.is_empty());

        assert_eq!(AccountPrefs::default().tmdb_language(), "en");
        let with_tmdb = AccountPrefs::from_map(
            &serde_json::from_value(json!({
                "features": {"tmdb_settings": {"tmdb_language": "it_it"}}
            }))
            .unwrap(),
        );
        assert_eq!(with_tmdb.tmdb_language(), "it-IT");
        assert_eq!(
            with_tmdb.to_map()["features"]["tmdb_settings"]["tmdb_language"],
            json!("it_it"),
            "unowned profile settings survive a round trip untouched"
        );
    }

    #[test]
    fn user_profile_put_persists_prefs_without_session() {
        let _serial = serial();
        let store = test_store();
        let _ = store.remove(plx_nuvio_store::Table::AccountSession, "session");
        let dir = temp_dir();
        let account = super::Account::new(Some(store.clone()), Some(&dir), "tok");
        let req = crate::shim_http::Request {
            method: "PUT".into(),
            path: "/api/v2/user/profile".into(),
            query: [("defaultAudioLanguage".to_string(), "fr".to_string())].into_iter().collect(),
            headers: std::collections::HashMap::new(),
            body: Vec::new(),
        };
        // segs passed via handle path; call user_profile directly through handle dispatch.
        let _ = account.handle(&req, &["user", "profile"]);
        let bytes = store.get(plx_nuvio_store::Table::AccountSession, "session").expect("session row should be written");
        let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(v["preferences"]["defaultAudioLanguage"], "fr");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Upstream's preference client proves the token's owner by matching `/api/v2/user` against
    /// the seated profile. A constant "nuvio" refused every profile after uuids became real.
    #[test]
    fn the_account_user_answers_the_seated_profiles_identity() {
        let _serial = serial();
        let store = test_store();
        let dir = temp_dir();
        let account = super::Account::new(Some(store.clone()), Some(&dir), "tok");
        account.library.lock().unwrap_or_else(|e| e.into_inner()).profile = Some("3".into());
        let req = Request {
            method: "GET".into(), path: "/api/v2/user".into(),
            query: std::collections::HashMap::new(), headers: std::collections::HashMap::new(),
            body: Vec::new(),
        };
        let response = account.handle(&req, &["user"]);
        let dto: serde_json::Value = serde_json::from_slice(&response.body).unwrap();
        assert_eq!(dto["id"], 3);
        assert_eq!(dto["uuid"], "nuvio-profile-3");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Playback reads the viewer's subtitle language from `/api/v2/user.profile`; Settings reads
    /// the same value from `/api/v2/user/profile`. Without the mirror the player's Subtitles >
    /// Search page fell back to English no matter what the viewer saved.
    #[test]
    fn the_account_user_mirrors_the_subtitle_language_into_the_playback_profile() {
        let _serial = serial();
        let store = test_store();
        let dir = temp_dir();
        let account = super::Account::new(Some(store.clone()), Some(&dir), "tok");
        account
            .prefs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .default_subtitle_language = "es".to_string();
        let req = Request {
            method: "GET".into(),
            path: "/api/v2/user".into(),
            query: std::collections::HashMap::new(),
            headers: std::collections::HashMap::new(),
            body: Vec::new(),
        };
        let dto: serde_json::Value =
            serde_json::from_slice(&account.handle(&req, &["user"]).body).unwrap();
        assert_eq!(dto["profile"]["defaultSubtitleLanguage"], "es");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Original is the default for everybody: no stored language and an explicit empty language
    /// both keep the container's track. Only a non-empty code is an override.
    #[test]
    fn no_named_audio_language_means_original() {
        let _serial = serial();
        let store = test_store();
        let dir = temp_dir();
        let account = super::Account::new(Some(store.clone()), Some(&dir), "tok");
        assert_eq!(account.audio_language(), crate::shim_probe::AudioLanguage::Original);
        {
            let mut prefs = account.prefs.lock().unwrap_or_else(|e| e.into_inner());
            prefs.auto_select_audio = true;
            prefs.default_audio_language = String::new();
        }
        assert_eq!(account.audio_language(), crate::shim_probe::AudioLanguage::Original);
        {
            let mut prefs = account.prefs.lock().unwrap_or_else(|e| e.into_inner());
            prefs.default_audio_language = "es".to_string();
        }
        assert_eq!(
            account.audio_language(),
            crate::shim_probe::AudioLanguage::Named("es".into())
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The marker grants are the ONLY feature list the shim can truthfully answer: it publishes
    /// those markers from chapters/IntroDB/SkipDB, but it has no Plex Pass and must not claim one.
    #[test]
    fn the_features_route_grants_only_the_two_markers_we_publish() {
        let _serial = serial();
        let store = test_store();
        let dir = temp_dir();
        let account = super::Account::new(Some(store.clone()), Some(&dir), "tok");
        let req = Request {
            method: "GET".into(),
            path: "/api/v2/features".into(),
            query: std::collections::HashMap::new(),
            headers: std::collections::HashMap::new(),
            body: Vec::new(),
        };
        let response = account.handle(&req, &["features"]);
        assert_eq!(response.status, 200);
        let dto: serde_json::Value = serde_json::from_slice(&response.body).unwrap();
        let ids: Vec<&str> = dto
            .as_array()
            .unwrap()
            .iter()
            .map(|f| f["id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, vec!["intro-markers", "credits-markers"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Signing out WIPES the install's preferences with the session: the next sign-in pulls the
    /// account's settings, and a leftover local language would only disagree with them.
    #[test]
    fn signing_out_removes_the_session_file_and_its_preferences() {
        let _serial = serial();
        let store = test_store();
        let _ = store.remove(plx_nuvio_store::Table::AccountSession, "session");
        let dir = temp_dir();
        let account = super::Account::new(Some(store.clone()), Some(&dir), "tok");
        account.set_addon_enabled("https://addon.example/manifest.json", false);
        account.set_pin(2, Some("4821")).unwrap();
        assert!(account.pin_locked(2), "the lock must exist before sign-out");
        assert!(store.get(plx_nuvio_store::Table::AccountSession, "session").is_some(), "the write must land first");
        account.sign_out().unwrap();
        assert!(
            store.get(plx_nuvio_store::Table::AccountSession, "session").is_none(),
            "a signed-out install keeps no preferences"
        );
        assert!(!account.pin_locked(2), "sign-out is the forgotten-PIN recovery path");
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn test_addon() -> plx_stremio::model::Addon {
        plx_stremio::model::Addon {
            transport_url: "https://addon.example".into(),
            manifest: Default::default(),
            disabled: false,
            display_name: None,
        }
    }

    /// **Addons first, watch pull second.** The pull builds each resume point's row through the
    /// addon backend; pulling first stored positions whose row snapshot was missing, and
    /// Continue Watching dropped them until a restart.
    #[test]
    fn a_profile_load_installs_its_addons_before_it_pulls_watch() {
        let order = Arc::new(Mutex::new(Vec::new()));
        let library = Mutex::new(LibraryContext { profile: Some("1".into()), generation: 7, cached: None, ..Default::default() });
        let prefs = Mutex::new(AccountPrefs::default());
        let sink_order = Arc::clone(&order);
        let sink: AddonSink = Arc::new(move |_set| { sink_order.lock().unwrap().push("addons"); true });
        let watch_order = Arc::clone(&order);
        let watch: WatchSink = Arc::new(move |_| watch_order.lock().unwrap().push("watch"));
        let arm_order = Arc::clone(&order);
        let arm: HoldArm = Arc::new(move || arm_order.lock().unwrap().push("arm"));

        activate_loaded_profile(None, &library, 7, 1, false, &prefs, &sink, Some(watch), Some(arm), || Ok(vec![test_addon()]));

        // Arm first: the sink's hold release is deferred until the pull that follows
        // this install finishes, so the first paint carries the merged CW.
        assert_eq!(*order.lock().unwrap(), ["arm", "addons", "watch"]);
    }

    /// An account with no addons still has a watch history to merge, so an empty answer installs
    /// nothing but must not suppress the pull.
    #[test]
    fn an_empty_addon_answer_still_pulls_watch() {
        let order = Arc::new(Mutex::new(Vec::new()));
        let library = Mutex::new(LibraryContext { profile: None, generation: 7, cached: None, ..Default::default() });
        let prefs = Mutex::new(AccountPrefs::default());
        let sink_order = Arc::clone(&order);
        let sink: AddonSink = Arc::new(move |_set| { sink_order.lock().unwrap().push("addons"); true });
        let watch_order = Arc::clone(&order);
        let watch: WatchSink = Arc::new(move |_| watch_order.lock().unwrap().push("watch"));
        let arm_order = Arc::clone(&order);
        let arm: HoldArm = Arc::new(move || arm_order.lock().unwrap().push("arm"));

        activate_loaded_profile(None, &library, 7, 1, false, &prefs, &sink, Some(watch), Some(arm), || Ok(Vec::new()));

        // Nothing installed, but the arm still fires before the pull so its finish
        // releases the hold instead of the watchdog.
        assert_eq!(*order.lock().unwrap(), ["arm", "watch"]);
    }

    /// The explicit twin of the test above: a pick (or a seated reload after *Share main
    /// addons* turned off) that resolves an empty set installs that empty set through the
    /// sink, arm first, so the borrowed set and its catalogues actually clear.
    #[test]
    fn an_explicit_empty_answer_installs_the_empty_set() {
        let order = Arc::new(Mutex::new(Vec::new()));
        let installed = Arc::new(Mutex::new(Vec::new()));
        let library = Mutex::new(LibraryContext { profile: Some("2".into()), generation: 7, cached: None, ..Default::default() });
        let prefs = Mutex::new(AccountPrefs::default());
        let sink_order = Arc::clone(&order);
        let sink_installed = Arc::clone(&installed);
        let sink: AddonSink = Arc::new(move |set: plx_stremio::addons::AddonSet| {
            sink_installed.lock().unwrap().push(set.addons.len());
            sink_order.lock().unwrap().push("addons");
            true
        });
        let watch_order = Arc::clone(&order);
        let watch: WatchSink = Arc::new(move |_| watch_order.lock().unwrap().push("watch"));
        let arm_order = Arc::clone(&order);
        let arm: HoldArm = Arc::new(move || arm_order.lock().unwrap().push("arm"));

        activate_loaded_profile(None, &library, 7, 2, true, &prefs, &sink, Some(watch), Some(arm), || Ok(Vec::new()));

        assert_eq!(*installed.lock().unwrap(), vec![0], "the empty set reaches the sink");
        assert_eq!(*order.lock().unwrap(), ["arm", "addons", "watch"]);
    }

    /// **The seat must not invert the prefs save's lock order.** `write_prefs` takes the
    /// write lock and then reads `library`; a profile load that holds `library` while it
    /// waits for the write lock deadlocks against it — observed live on the TV as profile
    /// load workers parked forever, no fetch in flight, the re-resolved addon set never
    /// installed. Choreography: hold the write lock (the save has won it), start a seat,
    /// then take the save's next step (read `library`) on a thread with a timeout. The seat
    /// must complete once the write lock is released.
    #[test]
    fn a_profile_seat_and_a_prefs_save_cannot_deadlock_on_lock_order() {
        let store = test_store();
        let dir = temp_dir();
        let account = super::Account::new(Some(store.clone()), Some(&dir), "tok");
        {
            let mut context = account.library.lock().unwrap_or_else(|e| e.into_inner());
            context.profile = Some("2".into());
            context.generation = 7;
        }
        let session = plx_stremio::nuvio::Session {
            access_token: "tok".into(), refresh_token: String::new(),
            user_id: "user".into(), expires_at_unix: 0,
        };
        // The prefs save wins the write lock first (its established order).
        let writing = account.write_lock.lock().unwrap_or_else(|e| e.into_inner());
        let (started_tx, started_rx) = std::sync::mpsc::channel::<()>();
        let (done_tx, done_rx) = std::sync::mpsc::channel::<bool>();
        let loader_library = Arc::clone(&account.library);
        let loader_prefs = Arc::clone(&account.prefs);
        let loader_write_lock = Arc::clone(&account.write_lock);
        let loader_store = Arc::clone(&store);
        let loader_session = session.clone();
        std::thread::spawn(move || {
            let _ = started_tx.send(());
            let seated = seat_loaded_prefs(
                &loader_session, "2", 7, None,
                &loader_library, &loader_prefs, &loader_write_lock, Some(loader_store.as_ref()),
            );
            let _ = done_tx.send(seated);
        });
        started_rx.recv().expect("the seat thread starts");
        // Wait until the seat reaches its lock wait instead of a fixed sleep: on the old
        // order it then holds `library` parked on the write lock (a stable state until we
        // release the write lock below), so poll for exactly that. On the fixed order the
        // seat waits holding nothing and the poll simply expires.
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            match account.library.try_lock() {
                Ok(guard) => {
                    drop(guard);
                    std::thread::sleep(Duration::from_millis(1));
                }
                Err(_) => break,
            }
        }
        // The save's next step under the write lock: read the active profile id.
        let (acquired_tx, acquired_rx) = std::sync::mpsc::channel::<()>();
        let writer_library = Arc::clone(&account.library);
        std::thread::spawn(move || {
            let context = writer_library.lock().unwrap_or_else(|e| e.into_inner());
            let _ = acquired_tx.send(());
            drop(context);
        });
        if acquired_rx.recv_timeout(Duration::from_secs(5)).is_err() {
            panic!("deadlock: the profile seat holds `library` while waiting for the write lock, \
                inverting the prefs save's write-then-library order");
        }
        drop(writing);
        let seated = done_rx.recv_timeout(Duration::from_secs(10))
            .expect("the seat finishes once the write lock is released");
        assert!(seated, "generation 7 is still current, so the seat lands");
        assert_eq!(
            account.library.lock().unwrap_or_else(|e| e.into_inner()).profile.as_deref(),
            Some("2"),
            "the seat published the loaded profile"
        );
        let doc = read_session_doc(Some(store.as_ref())).expect("the seat persisted the session document");
        assert_eq!(doc["profile_id"].as_str(), Some("2"), "the durable document names the seated profile");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A newer profile load wins even when it lands before this worker fetches anything.
    #[test]
    fn a_superseded_profile_load_fetches_nothing() {
        let order = Arc::new(Mutex::new(Vec::new()));
        let library = Mutex::new(LibraryContext { profile: None, generation: 8, cached: None, ..Default::default() });
        let prefs = Mutex::new(AccountPrefs::default());
        let sink_order = Arc::clone(&order);
        let sink: AddonSink = Arc::new(move |_set| { sink_order.lock().unwrap().push("addons"); true });
        let watch_order = Arc::clone(&order);
        let watch: WatchSink = Arc::new(move |_| watch_order.lock().unwrap().push("watch"));

        activate_loaded_profile(None, &library, 7, 1, false, &prefs, &sink, Some(watch), None,
            || -> plx_stremio::model::Result<Vec<plx_stremio::model::Addon>> {
                panic!("a superseded load must not fetch")
            });

        assert!(order.lock().unwrap().is_empty());
    }

    /// The fetch can take the 15 s manifest deadline. A profile picked while it is out owns the
    /// backend and the history; the older worker must not install its set or pull its watch state.
    #[test]
    fn a_profile_superseded_while_fetching_installs_and_pulls_nothing() {
        let order = Arc::new(Mutex::new(Vec::new()));
        let library = Arc::new(Mutex::new(LibraryContext { profile: Some("1".into()), generation: 7, cached: None, ..Default::default() }));
        let prefs = Mutex::new(AccountPrefs::default());
        let sink_order = Arc::clone(&order);
        let sink: AddonSink = Arc::new(move |_set| { sink_order.lock().unwrap().push("addons"); true });
        let watch_order = Arc::clone(&order);
        let watch: WatchSink = Arc::new(move |_| watch_order.lock().unwrap().push("watch"));
        let newer = Arc::clone(&library);

        activate_loaded_profile(None, &library, 7, 1, false, &prefs, &sink, Some(watch), None, move || {
            newer.lock().unwrap().generation = 8;
            Ok(vec![test_addon()])
        });

        assert!(order.lock().unwrap().is_empty(), "a superseded fetch must not install or pull");
    }

    /// Settings > Addons writes the toggle to the account prefs, but the durable addon set the
    /// app boots from still says "enabled". A restart must apply the saved override to that set
    /// before the shim warms its catalogs, or the addon comes back on by itself.
    #[test]
    fn a_saved_addon_disable_survives_a_restart() {
        let _serial = serial();
        let store = test_store();
        let dir = temp_dir();
        let account = super::Account::new(Some(store.clone()), Some(&dir), "tok");
        account.set_addon_enabled(plx_stremio::addons::OPENSUBTITLES_URL, false);

        let backend = Arc::new(crate::shim_backend::AddonBackend::new(plx_stremio::addons::AddonSet::defaults()));
        assert!(!backend.snapshot().addons[1].disabled, "the durable set starts enabled");
        let _handle = crate::shim_core::start(backend.clone(), crate::shim_core::Config { store: Some(store.clone()), ..crate::shim_core::Config::default() }, 0)
            .expect("bind loopback");

        assert!(
            backend.snapshot().addons[1].disabled,
            "the override saved at the last Settings visit must be applied when the shim boots"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A relaunch paints My List from the durable redb row. With no Nuvio backend configured in
    /// this test, an account read would fail: before the durable-first path this assertion could
    /// not pass. The background revalidation is fire-and-forget and faults silently.
    #[test]
    fn a_relaunch_paints_my_list_from_the_durable_row_without_an_account_read() {
        let _serial = serial();
        let store = test_store();
        let key = durable_library_key("1");
        let _ = store.remove(plx_nuvio_store::Table::InstallPrefs, &key);
        let dir = temp_dir();
        let account = super::Account::new(Some(store.clone()), Some(&dir), "tok");
        let session = plx_stremio::nuvio::Session {
            access_token: "tok".into(), refresh_token: "refresh".into(), user_id: "u".into(),
            expires_at_unix: (crate::shim_store::now_secs() + 3600) as u64,
        };
        account.save(Some(&session));
        *account.session.lock().unwrap_or_else(|e| e.into_inner()) = Some(session);
        account.library.lock().unwrap_or_else(|e| e.into_inner()).profile = Some("1".into());
        store_durable_library(Some(store.as_ref()), "1", &[plx_stremio::model::MetaPreview {
            id: "tt-durable".into(), type_: "movie".into(), name: "Durable".into(),
            ..Default::default()
        }]);

        let rows = account.saved_library(false).expect("the durable row must answer without the account");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, "tt-durable");
        // The seed is stamped old on purpose, but the in-flight revalidation keeps answering from
        // it instead of making the Watchlist page pull again.
        assert!(account.library.lock().unwrap_or_else(|e| e.into_inner()).refreshing);
        let again = account.saved_library(false).expect("a second read joins the same revalidation");
        assert_eq!(again[0].id, "tt-durable");

        let _ = store.remove(plx_nuvio_store::Table::InstallPrefs, &key);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_foreground_pull_compares_the_rows_it_replaces() {
        let one = plx_stremio::model::MetaPreview {
            id: "tt1".into(), type_: "movie".into(), name: "One".into(), ..Default::default()
        };
        let two = plx_stremio::model::MetaPreview {
            id: "tt2".into(), type_: "movie".into(), name: "Two".into(), ..Default::default()
        };
        assert!(!saved_library_rows_differ(std::slice::from_ref(&one), std::slice::from_ref(&one)));
        assert!(saved_library_rows_differ(std::slice::from_ref(&one), std::slice::from_ref(&two)));
        assert!(saved_library_rows_differ(&[one.clone(), two.clone()], &[two, one]),
            "a reordered My List is a change");
    }

    #[test]
    fn prime_pid_uses_snapshot_then_resolve_then_default() {
        assert_eq!(prime_pid(Some("7".into()), || panic!("snapshot present: no RPC")), "7");
        assert_eq!(prime_pid(None, || Some("3".into())), "3");
        assert_eq!(prime_pid(None, || None), "1");
    }

    /// The lock-free pull publishes through [`publish_saved_library`]: a pull superseded by
    /// a profile switch (generation moved, or the profile changed) or by a confirmed save
    /// (revision moved) must leave the current viewer's cache untouched, while a current
    /// pull publishes exactly as the locked version did.
    #[test]
    fn a_superseded_library_publish_is_dropped() {
        let library = Mutex::new(LibraryContext {
            profile: Some("2".into()),
            generation: 7,
            cached: Some((Instant::now(), Vec::new())),
            refreshing: true,
            revision: 3,
        });
        let rows = vec![plx_stremio::model::MetaPreview {
            id: "tt1".into(), type_: "movie".into(), name: "One".into(), ..Default::default()
        }];
        // Stale generation (a profile load landed during the pull).
        assert!(!publish_saved_library(&library, "1", 6, Some(3), rows.clone(), false));
        // Stale revision (a confirmed save landed during the pull).
        assert!(!publish_saved_library(&library, "2", 7, Some(2), rows.clone(), false));
        // Another profile's pid under the current generation.
        assert!(!publish_saved_library(&library, "1", 7, Some(3), rows.clone(), false));
        {
            let ctx = library.lock().unwrap();
            assert_eq!(ctx.profile.as_deref(), Some("2"));
            assert!(ctx.cached.as_ref().unwrap().1.is_empty(), "nothing superseded was published");
            assert!(ctx.refreshing, "a dropped publish must not clear the live refresh flag");
            assert_eq!(ctx.revision, 3);
        }
        // A current pull publishes and (for a confirmed save) bumps the revision.
        assert!(publish_saved_library(&library, "2", 7, Some(3), rows.clone(), true));
        let ctx = library.lock().unwrap();
        assert_eq!(ctx.cached.as_ref().unwrap().1.len(), 1);
        assert!(!ctx.refreshing);
        assert_eq!(ctx.revision, 4);
    }
}

pub(crate) fn log_failure(stage: &str, error: &plx_stremio::model::Error) {
    let category = match error { plx_stremio::model::Error::Network => "network", plx_stremio::model::Error::Status(_) => "http", plx_stremio::model::Error::Parse(_) => "response", plx_stremio::model::Error::NoAddon => "addon" };
    let status = match error { plx_stremio::model::Error::Status(s) => *s, _ => 0 };
    plx_stremio::nuvio::log_account_event(&format!("nuvio account: {stage} failed category={category} status={status}"));
}


/// the session document is one row in the single redb file. The JSON shape is
/// unchanged, so a session migrated from the old file means exactly what it did before.
fn save_session_file(
    store: Option<&plx_nuvio_store::Store>,
    session: Option<&plx_stremio::nuvio::Session>,
    profile: Option<&str>,
    prefs: &AccountPrefs,
) -> Result<(), String> {
    match session {
        Some(session) => {
            let mut value = session_to_json(session);
            // A preferences PUT can land before `load_profile` resolved the active profile.
            // Never write `null` over the id already in redb: the next boot would reset the
            // account to profile 1 after nothing but a language change.
            let stored_profile = profile.map(str::to_string).or_else(|| {
                read_session_doc(store)?.get("profile_id").and_then(Value::as_str).map(str::to_string)
            });
            value["profile_id"] = json!(stored_profile);
            value["preferences"] = Value::Object(prefs.to_map());
            write_session_doc(store, &value)
        }
        None if prefs.is_empty() => {
            if let Some(store) = store {
                store.remove(plx_nuvio_store::Table::AccountSession, "session")
            } else {
                Ok(())
            }
        }
        None => {
            let mut value = serde_json::Map::new();
            value.insert("preferences".to_string(), Value::Object(prefs.to_map()));
            write_session_doc(store, &Value::Object(value))
        }
    }
}

fn log_prefs_error(e: &str) {
    plx_stremio::nuvio::log_account_event(&format!("nuvio account: preferences not persisted: {e}"));
}
