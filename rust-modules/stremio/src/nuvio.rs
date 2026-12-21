//! Import the user's existing Nuvio configuration (addons, and whatever else is cheap) from their
//! Nuvio account, the same Supabase backend the Nuvio webOS app syncs to. CONTRACT: the shape
//! below; the backend agent fills it in from NuvioTVSmart's js/core/profile + js/data sources.
//!
//! The protocol, as NuvioTVSmart 1.2.3 speaks it (`js/core/auth/{qrLoginService,authManager}.js`,
//! `js/core/profile/{librarySyncService,profileSyncService}.js`):
//!
//! 1. An **anonymous Supabase session** (`POST /auth/v1/signup`, falling back to
//!    `/auth/v1/token?grant_type=anonymous`) authorises the device-login RPCs.
//! 2. `POST /rest/v1/rpc/start_device_login_session {p_device_nonce, p_redirect_base_url,
//!    p_device_type:"tv", p_device_name}` → `[{device_code, user_code, verification_uri,
//!    verification_uri_complete, expires_at, poll_interval_seconds}]` (legacy servers:
//!    `start_tv_login_session`). The QR encodes `verification_uri_complete`.
//! 3. `POST /rest/v1/rpc/poll_tv_login_session {p_code, p_device_nonce}` → `[{status}]` with
//!    status `pending` | `approved` | `expired` | `used` | `cancelled`.
//! 4. On `approved`, `POST /functions/v1/tv-logins-exchange {code, device_nonce}` → the user's
//!    `access_token`/`refresh_token`.
//! 5. Profiles: `rpc/sync_pull_profiles {}` → rows `{profile_index, name, uses_primary_addons}`.
//! 6. Addons: the owner id is `rpc/get_sync_owner`; rows are
//!    `GET /rest/v1/addons?user_id=eq.<owner>&profile_id=eq.<n>&select=*&order=sort_order.asc`
//!    (`url`, `sort_order`, `enabled`, `name`), falling back to the legacy `tv_addons` table and
//!    then `rpc/sync_pull_addons {p_profile_id}`. A profile with `uses_primary_addons` reads
//!    profile 1's list. Rows carry URLs only; manifests are fetched here.
//!
//! Every request carries `apikey: <publishable key>`. The backend URL and publishable key are the
//! public values Nuvio's own bundle ships; this crate reads them at BUILD time from
//! `NUVIO_SUPABASE_URL` / `NUVIO_SUPABASE_ANON_KEY` (+ `NUVIO_SUPABASE_FALLBACK_URL`,
//! `DEVICE_LOGIN_WEB_BASE_URL`, `TV_LOGIN_WEB_BASE_URL`), which the Makefile exports from the
//! gitignored `rust-modules/stremio/nuvio.local.env`; [`configure`] overrides them at run time.
//! Account writes are the device-login handshake and explicit My List item mutations.

use std::sync::Mutex;
use std::time::Duration;

use serde_json::{json, Value};

use crate::addons::{self, AddonSet};
use crate::addon_http as http;
use crate::collections::{self, Collection};
use crate::model::{Addon, Error, Manifest, Result};

/// A pending TV sign-in: show `qr_url` as a QR code and `user_code` as text.
#[derive(Clone, Debug)]
pub struct DeviceLogin {
    pub qr_url: String,
    pub user_code: String,
    pub poll_interval_secs: u32,
    /// Opaque; pass back to [`poll_login`].
    pub handle: String,
}

#[derive(Clone, Debug)]
pub struct Session {
    pub access_token: String,
    pub refresh_token: String,
    pub user_id: String,
    pub expires_at_unix: u64,
}

/// Public Nuvio clients manage profile slots 1..=6. A profile push fully replaces that range,
/// so every management call sends the COMPLETE roster, never a partial one.
pub const MAX_PROFILES: u32 = 6;

/// The Nuvio web app owns the `tv` settings namespace. Native preferences live in their own
/// namespace so this client's atomic blob upsert can never overwrite the web app's settings.
pub const SETTINGS_PLATFORM: &str = "webos-native";

#[derive(Clone, Debug, Default)]
pub struct Profile {
    /// The string form of `profile_index` — every Nuvio data RPC takes the integer index, and
    /// the shim's Plex-dialect switch carries it as a uuid suffix.
    pub id: String,
    pub name: String,
    /// The profile shows the primary profile's addons (Nuvio's `uses_primary_addons`).
    pub uses_primary_addons: bool,
    /// Slot 1..=6, parsed from `profile_index`.
    pub index: u32,
    pub avatar_id: Option<String>,
    pub avatar_url: Option<String>,
    pub avatar_color_hex: Option<String>,
    /// Read-only account lock state. The public API has no PIN verification call, so this is
    /// advisory on the TV: a tile is locked only by a TV-side verifier we can actually check.
    pub pin_enabled: bool,
    pub pin_locked_until: Option<String>,
}

/// One profile row in a full-roster push. PIN fields are deliberately absent: the API documents
/// that `sync_push_profiles` never overwrites them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProfileEdit {
    pub index: u32,
    pub name: String,
    pub uses_primary_addons: bool,
    pub avatar_id: Option<String>,
    pub avatar_url: Option<String>,
    pub avatar_color_hex: Option<String>,
}

/// One row of the public avatar catalog (`get_avatar_catalog`, no authentication required).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Avatar {
    pub id: String,
    pub display_name: String,
    pub storage_path: String,
    pub bg_color: Option<String>,
    pub is_active: bool,
}

/// Where the Nuvio account backend lives.
#[derive(Clone, Debug, Default)]
pub struct Config {
    pub backend_url: String,
    pub fallback_url: String,
    pub publishable_key: String,
    pub device_login_base_url: String,
    pub tv_login_base_url: String,
}

static OVERRIDE: Mutex<Option<Config>> = Mutex::new(None);

/// Replace the build-time configuration (e.g. from a settings file).
pub fn configure(config: Config) {
    *OVERRIDE.lock().unwrap_or_else(|e| e.into_inner()) = Some(config);
}

pub fn config() -> Config {
    if let Some(c) = OVERRIDE.lock().unwrap_or_else(|e| e.into_inner()).clone() {
        return c;
    }
    Config {
        backend_url: option_env!("NUVIO_SUPABASE_URL").unwrap_or("").trim_end_matches('/').to_string(),
        fallback_url: option_env!("NUVIO_SUPABASE_FALLBACK_URL").unwrap_or("").trim_end_matches('/').to_string(),
        publishable_key: option_env!("NUVIO_SUPABASE_ANON_KEY").unwrap_or("").to_string(),
        device_login_base_url: option_env!("DEVICE_LOGIN_WEB_BASE_URL").unwrap_or("").to_string(),
        tv_login_base_url: option_env!("TV_LOGIN_WEB_BASE_URL").unwrap_or("").to_string(),
    }
}

/// Whether this build can talk to the Nuvio account backend at all.
pub fn available() -> bool {
    let c = config();
    !c.backend_url.is_empty() && !c.publishable_key.is_empty()
}

fn require_config() -> Result<Config> {
    let c = config();
    if c.backend_url.is_empty() || c.publishable_key.is_empty() {
        return Err(Error::Parse("Nuvio account backend is not configured in this build".into()));
    }
    Ok(c)
}

// --- transport ----------------------------------------------------------------------------------

/// Gateway/timeout statuses where the fallback host may answer instead.
fn retryable_status(status: u16) -> bool {
    matches!(status, 408 | 500 | 502 | 503 | 504 | 520..=526 | 530)
}

/// Full-replace pushes: replaying the identical request replaces the same
/// complete state, so it cannot double-apply. The profile roster and the
/// profile-settings blob are the only such pushes this client sends.
fn is_full_replace_push(path: &str) -> bool {
    let endpoint = path.split('?').next().unwrap_or(path);
    matches!(
        endpoint,
        "/rest/v1/rpc/sync_push_profiles"
            | "/rest/v1/rpc/sync_push_profile_settings_blob"
            | "/rest/v1/rpc/sync_push_collections"
    )
}

/// Which requests may be replayed on the fallback host at all: GETs and
/// full-replace pushes only. One-time exchanges (`tv-logins-exchange`),
/// deletes (`sync_delete_*`), single-item library writes, token minting /
/// refresh, and incremental push/pull RPCs are never replayed by `call`.
fn retry_safe_classification(verb: &str, path: &str) -> bool {
    verb.eq_ignore_ascii_case("GET") || is_full_replace_push(path)
}

fn effective_retry_safe(requested: bool, verb: &str, path: &str) -> bool {
    requested && retry_safe_classification(verb, path)
}

/// Body of one HTTP answer. An empty (whitespace-only) body is `Null` (204s
/// and friends). A non-empty non-JSON body on a 2xx is a `Parse` error — a
/// proxy error page wearing a 200 must not masquerade as an empty success.
/// On a non-2xx the status carries the failure, so the body stays `Null`.
fn body_value(status: u16, raw: &[u8]) -> Result<Value> {
    if raw.iter().all(|b| b.is_ascii_whitespace()) {
        return Ok(Value::Null);
    }
    match serde_json::from_slice(raw) {
        Ok(v) => Ok(v),
        Err(_) if (200..300).contains(&status) => {
            Err(Error::Parse("invalid JSON response body".into()))
        }
        Err(_) => Ok(Value::Null),
    }
}

/// One call against the backend, retried once on the fallback host when the
/// primary is unreachable or answers a gateway error (Nuvio's
/// `fetchSupabaseAuth`) — but only when `retry_safe` says replaying this
/// exact request is harmless, and `retry_safe_classification` agrees (GETs
/// and full-replace pushes). The first HTTP outcome wins over a later
/// transport error on the fallback host: a recorded status (or a 2xx parse
/// failure) is never overwritten by `Err(Network)` from the second try.
fn call(
    c: &Config,
    verb: &str,
    path: &str,
    bearer: Option<&str>,
    body: Option<&Value>,
    retry_safe: bool,
) -> Result<(u16, Value)> {
    let mut headers = vec![format!("apikey: {}", c.publishable_key)];
    headers.push(format!("Authorization: Bearer {}", bearer.unwrap_or(&c.publishable_key)));
    let bytes = body.map(|b| serde_json::to_vec(b).unwrap_or_default());
    let mut hosts = vec![c.backend_url.as_str()];
    if effective_retry_safe(retry_safe, verb, path)
        && !c.fallback_url.is_empty()
        && !c.fallback_url.eq_ignore_ascii_case(&c.backend_url)
    {
        hosts.push(c.fallback_url.as_str());
    }
    let mut last = Err(Error::Network);
    let mut have_http_outcome = false;
    for host in hosts {
        let url = format!("{host}{path}");
        match http::request_status(&url, verb, &headers, bytes.as_deref(), http::CONTROL) {
            Ok((status, raw)) => {
                if !(200..300).contains(&status) {
                    let endpoint = path.split('?').next().unwrap_or("/unknown");
                    plx_base::eventlog::log(&format!("nuvio account: {verb} {endpoint} status={status}"));
                }
                let retryable = retryable_status(status);
                have_http_outcome = true;
                match body_value(status, &raw) {
                    Ok(v) => {
                        last = Ok((status, v));
                        if !retryable {
                            break;
                        }
                    }
                    Err(e) => {
                        // 2xx with a non-JSON body: a Parse error, but a
                        // retry-safe request may still get a clean answer
                        // from the fallback host (the loop only continues
                        // there when one was included above).
                        last = Err(e);
                    }
                }
            }
            Err(e) => {
                if !have_http_outcome {
                    last = Err(e);
                }
            }
        }
    }
    last
}

fn ok(r: (u16, Value)) -> Result<Value> {
    if (200..300).contains(&r.0) {
        Ok(r.1)
    } else {
        Err(Error::Status(r.0))
    }
}

fn first_row(v: Value) -> Value {
    match v {
        Value::Array(mut a) if !a.is_empty() => a.swap_remove(0),
        other => other,
    }
}

fn str_field(v: &Value, keys: &[&str]) -> String {
    keys.iter().find_map(|k| v.get(*k).and_then(|x| match x {
        Value::String(s) if !s.is_empty() => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    })).unwrap_or_default()
}

fn bool_field(v: &Value, keys: &[&str], default: bool) -> bool {
    for k in keys {
        match v.get(*k) {
            Some(Value::Bool(b)) => return *b,
            Some(Value::Number(n)) => return n.as_f64().unwrap_or(0.0) != 0.0,
            Some(Value::String(s)) => {
                let s = s.trim().to_ascii_lowercase();
                if s == "true" || s == "1" {
                    return true;
                }
                if s == "false" || s == "0" {
                    return false;
                }
            }
            _ => {}
        }
    }
    default
}

fn now_unix() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// The JWT payload's `sub` and `exp`.
fn jwt_claims(token: &str) -> (Option<String>, Option<u64>) {
    let Some(payload) = token.split('.').nth(1) else { return (None, None) };
    let mut b64: String = payload.chars().map(|c| match c { '-' => '+', '_' => '/', c => c }).collect();
    while !b64.len().is_multiple_of(4) {
        b64.push('=');
    }
    let Some(bytes) = plx_base::b64::decode(&b64) else { return (None, None) };
    let Ok(v) = serde_json::from_slice::<Value>(&bytes) else { return (None, None) };
    (v.get("sub").and_then(Value::as_str).map(str::to_string), v.get("exp").and_then(Value::as_u64))
}

fn session_from(v: &Value) -> Option<Session> {
    let src = if v.get("access_token").is_some() { v } else { v.get("session").unwrap_or(v) };
    let access = str_field(src, &["access_token", "accessToken"]);
    let refresh = str_field(src, &["refresh_token", "refreshToken"]);
    if access.is_empty() || refresh.is_empty() {
        return None;
    }
    let (sub, exp) = jwt_claims(&access);
    let user_id = src
        .get("user")
        .and_then(|u| u.get("id"))
        .and_then(Value::as_str)
        .map(str::to_string)
        .or(sub)
        .unwrap_or_default();
    let expires = src
        .get("expires_at")
        .and_then(Value::as_u64)
        .or(exp)
        .or_else(|| src.get("expires_in").and_then(Value::as_u64).map(|s| now_unix() + s))
        .unwrap_or_else(|| now_unix() + 3600);
    Some(Session { access_token: access, refresh_token: refresh, user_id, expires_at_unix: expires })
}

fn nonce() -> String {
    use std::io::Read;
    let mut bytes = [0u8; 24];
    let filled = std::fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut bytes)).is_ok();
    if !filled {
        let seed = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
        let digest = plx_base::sha256::sha256(format!("{seed}-{}", std::process::id()).as_bytes());
        bytes.copy_from_slice(&digest[..24]);
    }
    plx_base::b64::encode(&bytes).replace('+', "-").replace('/', "_").trim_end_matches('=').to_string()
}

// --- device login -------------------------------------------------------------------------------

fn anonymous_session(c: &Config) -> Result<Session> {
    let signup = call(c, "POST", "/auth/v1/signup", None, Some(&json!({"data": {"tv_client": "webos-native"}})), false);
    if let Ok((s, v)) = &signup {
        if (200..300).contains(s) {
            if let Some(sess) = session_from(v) {
                return Ok(sess);
            }
        }
    }
    let v = ok(call(c, "POST", "/auth/v1/token?grant_type=anonymous", None, Some(&json!({})), false)?)?;
    session_from(&v).ok_or_else(|| Error::Parse("anonymous auth returned no session".into()))
}

#[derive(serde::Serialize, serde::Deserialize)]
struct Handle {
    code: String,
    nonce: String,
    anon_access: String,
    anon_refresh: String,
}

pub fn start_login() -> Result<DeviceLogin> {
    let c = require_config()?;
    let anon = anonymous_session(&c)?;
    let device_nonce = nonce();
    let redirect = if c.device_login_base_url.is_empty() { c.tv_login_base_url.clone() } else { c.device_login_base_url.clone() };
    let body = json!({
        "p_device_nonce": device_nonce,
        "p_redirect_base_url": redirect,
        "p_device_type": "tv",
        "p_device_name": "LG webOS TV (Nuvio Native)",
    });
    let (status, v) = call(&c, "POST", "/rest/v1/rpc/start_device_login_session", Some(&anon.access_token), Some(&body), false)?;
    let (code, user_code, qr_url, interval) = if (200..300).contains(&status) {
        let row = first_row(v);
        (
            str_field(&row, &["device_code"]),
            str_field(&row, &["user_code"]),
            str_field(&row, &["verification_uri_complete"]),
            row.get("poll_interval_seconds").and_then(Value::as_u64).unwrap_or(3),
        )
    } else {
        // Older backends only have the TV-specific RPC.
        let legacy_redirect = if c.tv_login_base_url.is_empty() { redirect.clone() } else { c.tv_login_base_url.clone() };
        let body = json!({"p_device_nonce": device_nonce, "p_redirect_base_url": legacy_redirect, "p_device_name": "LG webOS TV (Nuvio Native)"});
        let row = first_row(ok(call(&c, "POST", "/rest/v1/rpc/start_tv_login_session", Some(&anon.access_token), Some(&body), false)?)?);
        (
            str_field(&row, &["device_code", "deviceCode", "code"]),
            str_field(&row, &["user_code", "userCode", "code"]),
            str_field(&row, &["verification_uri_complete", "qr_content", "web_url"]),
            row.get("poll_interval_seconds").and_then(Value::as_u64).unwrap_or(3),
        )
    };
    if code.is_empty() || user_code.is_empty() || qr_url.is_empty() {
        return Err(Error::Parse("incomplete device login response".into()));
    }
    let handle = serde_json::to_string(&Handle {
        code,
        nonce: device_nonce,
        anon_access: anon.access_token,
        anon_refresh: anon.refresh_token,
    })
    .map_err(|e| Error::Parse(e.to_string()))?;
    plx_base::eventlog::log("nuvio account: QR session created");
    Ok(DeviceLogin { qr_url, user_code, poll_interval_secs: interval.clamp(1, 30) as u32, handle })
}

/// `Ok(None)` while still pending.
pub fn poll_login(login: &DeviceLogin) -> Result<Option<Session>> {
    let c = require_config()?;
    let h: Handle = serde_json::from_str(&login.handle).map_err(|e| Error::Parse(e.to_string()))?;
    let mut bearer = h.anon_access.clone();
    let body = json!({"p_code": h.code, "p_device_nonce": h.nonce});
    let mut res = call(&c, "POST", "/rest/v1/rpc/poll_tv_login_session", Some(&bearer), Some(&body), false)?;
    if res.0 == 401 {
        // The anonymous token lapsed; refresh it and retry once.
        let anon = Session { access_token: h.anon_access.clone(), refresh_token: h.anon_refresh.clone(), user_id: String::new(), expires_at_unix: 0 };
        bearer = refresh(&anon)?.access_token;
        res = call(&c, "POST", "/rest/v1/rpc/poll_tv_login_session", Some(&bearer), Some(&body), false)?;
    }
    let row = first_row(ok(res)?);
    match str_field(&row, &["status"]).as_str() {
        "approved" => { plx_base::eventlog::log("nuvio account: QR approved; exchanging session"); }
        "pending" | "" => return Ok(None),
        other => {
            let state = match other { "expired" => "expired", "used" => "used", "cancelled" => "cancelled", _ => "unknown" };
            plx_base::eventlog::log(&format!("nuvio account: QR state={state}"));
            return Err(Error::Parse(format!("login {state}")));
        },
    }
    let v = ok(call(&c, "POST", "/functions/v1/tv-logins-exchange", Some(&bearer), Some(&json!({"code": h.code, "device_nonce": h.nonce})), false)?)?;
    session_from(&v).map(Some).ok_or_else(|| Error::Parse("login exchange returned no session".into()))
}

pub fn refresh(session: &Session) -> Result<Session> {
    let c = require_config()?;
    let v = ok(call(&c, "POST", "/auth/v1/token?grant_type=refresh_token", None, Some(&json!({"refresh_token": session.refresh_token})), false)?)?;
    let mut s = session_from(&v).ok_or_else(|| Error::Parse("refresh returned no session".into()))?;
    if s.user_id.is_empty() {
        s.user_id = session.user_id.clone();
    }
    Ok(s)
}

/// `session` itself if it has more than a minute left, else a refreshed one.
pub fn fresh(session: &Session) -> Result<Session> {
    if session.expires_at_unix > now_unix() + 60 {
        Ok(session.clone())
    } else {
        refresh(session)
    }
}

// --- profiles and addons ------------------------------------------------------------------------

fn owner_id(c: &Config, s: &Session) -> Result<String> {
    let v = ok(call(c, "POST", "/rest/v1/rpc/get_sync_owner", Some(&s.access_token), Some(&json!({})), false)?)?;
    match v {
        Value::String(id) if !id.is_empty() => Ok(id),
        other => {
            let id = str_field(&first_row(other), &["get_sync_owner", "id", "owner_id", "user_id"]);
            if id.is_empty() {
                Ok(s.user_id.clone())
            } else {
                Ok(id)
            }
        }
    }
}

fn map_profile(row: &Value) -> Option<Profile> {
    let idx = str_field(row, &["profile_index", "profileIndex", "id"]);
    // Out-of-range (or unparseable) rows are dropped, never collapsed onto
    // slot 1: a bogus row must not become a real, writable profile.
    let idx = idx.parse::<u32>().ok().filter(|n| (1..=MAX_PROFILES).contains(n))?;
    let name = str_field(row, &["name"]);
    let optional = |keys: &[&str]| -> Option<String> {
        keys.iter().find_map(|k| row.get(*k).and_then(Value::as_str)).filter(|s| !s.is_empty()).map(str::to_string)
    };
    Some(Profile {
        id: idx.to_string(),
        name: if name.is_empty() { format!("Profile {idx}") } else { name },
        uses_primary_addons: bool_field(row, &["uses_primary_addons", "usesPrimaryAddons"], false),
        index: idx,
        avatar_id: optional(&["avatar_id", "avatarId"]),
        avatar_url: optional(&["avatar_url", "avatarUrl"]),
        avatar_color_hex: optional(&["avatar_color_hex", "avatarColorHex"]),
        pin_enabled: bool_field(row, &["pin_enabled", "pinEnabled"], false),
        pin_locked_until: optional(&["pin_locked_until", "pinLockedUntil"]),
    })
}

pub fn profiles(session: &Session) -> Result<Vec<Profile>> {
    let c = require_config()?;
    let rows = match call(&c, "POST", "/rest/v1/rpc/sync_pull_profiles", Some(&session.access_token), Some(&json!({})), false)? {
        (s, v) if (200..300).contains(&s) => v,
        (404, _) => {
            let owner = owner_id(&c, session)?;
            let q = format!("/rest/v1/profiles?user_id=eq.{}&select=*&order=profile_index.asc", http::encode_component(&owner));
            ok(call(&c, "GET", &q, Some(&session.access_token), None, true)?)?
        }
        (s, _) => return Err(Error::Status(s)),
    };
    let mut out: Vec<Profile> = rows.as_array().map(|a| a.iter().filter_map(map_profile).collect()).unwrap_or_default();
    out.sort_by_key(|p| p.id.parse::<u32>().unwrap_or(u32::MAX));
    out.dedup_by(|a, b| a.id == b.id);
    if out.is_empty() {
        out.push(Profile { id: "1".into(), name: "Profile 1".into(), uses_primary_addons: false, index: 1, ..Default::default() });
    }
    Ok(out)
}

/// Validate and encode a FULL profile roster for `sync_push_profiles`. The server deletes every
/// slot in 1..=6 omitted from the payload, so callers must pass every profile they know about.
/// PIN fields are never sent — the API keeps them unchanged.
fn profiles_body(profiles: &[ProfileEdit]) -> Result<Value> {
    if profiles.is_empty() || profiles.len() > MAX_PROFILES as usize {
        return Err(Error::Parse("profile roster must have 1 to 6 entries".into()));
    }
    let mut seen = std::collections::BTreeSet::new();
    let mut rows = Vec::with_capacity(profiles.len());
    for p in profiles {
        if !(1..=MAX_PROFILES).contains(&p.index) || !seen.insert(p.index) {
            return Err(Error::Parse("profile indices must be unique slots 1 to 6".into()));
        }
        if p.name.trim().is_empty() || p.name.chars().count() > 64 || p.name.chars().any(char::is_control) {
            return Err(Error::Parse("invalid profile name".into()));
        }
        let mut row = json!({
            "profile_index": p.index,
            "name": p.name,
            "uses_primary_addons": p.uses_primary_addons,
        });
        // `avatar_id` keeps an existing catalog picture when `avatar_url` is absent. Sending an
        // explicit null for both would clear the avatar on rename, which is never what a rename
        // means, so only include fields that were actually supplied.
        if let Some(id) = &p.avatar_id { row["avatar_id"] = json!(id); }
        if let Some(url) = &p.avatar_url { row["avatar_url"] = json!(url); }
        if let Some(color) = &p.avatar_color_hex { row["avatar_color_hex"] = json!(color); }
        rows.push(row);
    }
    Ok(json!({"p_client_max_profiles": MAX_PROFILES, "p_profiles": rows}))
}

/// Fully replace the account's profile roster. Callers MUST pass every profile they want to
/// keep; omitted slots are deleted server-side. A successful call returns 204 No Content.
pub fn push_profiles(session: &Session, profiles: &[ProfileEdit]) -> Result<()> {
    let c = require_config()?;
    let body = profiles_body(profiles)?;
    ok(call(&c, "POST", "/rest/v1/rpc/sync_push_profiles", Some(&session.access_token), Some(&body), true)?)?;
    Ok(())
}

/// Delete one profile and ALL of its account data (addons, library, progress, history). This is
/// irreversible; callers confirm with the viewer first and never delete slot 1.
pub fn delete_profile(session: &Session, index: u32) -> Result<()> {
    if !(2..=MAX_PROFILES).contains(&index) {
        return Err(Error::Parse("only profiles 2 to 6 may be deleted".into()));
    }
    let c = require_config()?;
    ok(call(&c, "POST", "/rest/v1/rpc/sync_delete_profile_data", Some(&session.access_token),
        Some(&json!({"p_profile_id": index})), false)?)?;
    Ok(())
}

/// The public avatar catalog. No account token is needed — only the publishable key.
pub fn avatar_catalog() -> Result<Vec<Avatar>> {
    let c = require_config()?;
    let v = ok(call(&c, "POST", "/rest/v1/rpc/get_avatar_catalog", None, Some(&json!({})), false)?)?;
    let rows = v.as_array().ok_or_else(|| Error::Parse("invalid avatar catalog".into()))?;
    Ok(rows.iter().filter_map(|r| {
        let id = str_field(r, &["id"]);
        let storage_path = str_field(r, &["storage_path", "storagePath"]);
        if id.is_empty() || storage_path.is_empty() { return None; }
        Some(Avatar {
            id,
            display_name: str_field(r, &["display_name", "displayName"]),
            storage_path,
            bg_color: r.get("bg_color").and_then(Value::as_str).map(str::to_string),
            is_active: bool_field(r, &["is_active", "isActive"], true),
        })
    }).collect())
}

/// The public image URL for a catalog avatar. Verified against the live service: the storage
/// bucket is `avatars` and `storage_path` entries carry subdirectories (e.g. `animals/bram-v1.png`).
/// Each path segment is encoded separately so the separators survive.
pub fn avatar_image_url(base: &str, storage_path: &str) -> String {
    let path = storage_path.split('/').map(http::encode_component).collect::<Vec<_>>().join("/");
    format!("{}/storage/v1/object/public/avatars/{path}", base.trim_end_matches('/'))
}

/// The native profile-settings blob, in this client's own platform namespace. A missing row is
/// an empty object, not a failure: a fresh profile has no native settings yet.
pub fn profile_settings(session: &Session, index: u32) -> Result<serde_json::Map<String, Value>> {
    if !(1..=MAX_PROFILES).contains(&index) { return Err(Error::Parse("invalid profile index".into())); }
    let c = require_config()?;
    let v = ok(call(&c, "POST", "/rest/v1/rpc/sync_pull_profile_settings_blob", Some(&session.access_token),
        Some(&json!({"p_profile_id": index, "p_platform": SETTINGS_PLATFORM})), false)?)?;
    let row = first_row(v);
    match row.get("settings_json") {
        Some(Value::Object(m)) => Ok(m.clone()),
        None | Some(Value::Null) => Ok(serde_json::Map::new()),
        _ => Err(Error::Parse("invalid profile settings blob".into())),
    }
}

/// Atomically replace the native profile-settings blob. The full blob is written, so callers
/// must merge into the map they pulled rather than sending a single key.
fn settings_body(index: u32, settings: &serde_json::Map<String, Value>) -> Result<Value> {
    if !(1..=MAX_PROFILES).contains(&index) { return Err(Error::Parse("invalid profile index".into())); }
    Ok(json!({
        "p_profile_id": index,
        "p_platform": SETTINGS_PLATFORM,
        "p_settings_json": settings,
    }))
}

pub fn put_profile_settings(session: &Session, index: u32, settings: &serde_json::Map<String, Value>) -> Result<()> {
    let c = require_config()?;
    let body = settings_body(index, settings)?;
    ok(call(&c, "POST", "/rest/v1/rpc/sync_push_profile_settings_blob", Some(&session.access_token), Some(&body), true)?)?;
    Ok(())
}

// --- Nuvio collections --------------------------------------------------------------------------

fn collection_profile(profile: &str) -> Result<u32> {
    let pid = library_profile(profile)?;
    if !(1..=MAX_PROFILES).contains(&pid) {
        return Err(Error::Parse("invalid collections profile".into()));
    }
    Ok(pid)
}

fn collections_pull_body(index: u32) -> Result<Value> {
    if !(1..=MAX_PROFILES).contains(&index) {
        return Err(Error::Parse("invalid collections profile".into()));
    }
    Ok(json!({"p_profile_id": index}))
}

fn collections_push_body(index: u32, collections: &[Collection]) -> Result<Value> {
    if !(1..=MAX_PROFILES).contains(&index) {
        return Err(Error::Parse("invalid collections profile".into()));
    }
    Ok(json!({
        "p_profile_id": index,
        "p_collections_json": collections::export_value(collections),
    }))
}

fn parse_remote_collections_payload(blob: &Value) -> Result<Option<Vec<Collection>>> {
    let raw = match blob {
        Value::Null => return Ok(None),
        Value::Object(object) => match object.get("collections_json").or_else(|| object.get("collectionsJson")) {
            Some(Value::Null) | None => return Ok(None),
            Some(raw) => raw,
        },
        other => other,
    };
    match raw {
        Value::String(text) => {
            if text.trim().is_empty() {
                return Ok(Some(Vec::new()));
            }
            let parsed: Value = serde_json::from_str(text)
                .map_err(|_| Error::Parse("invalid remote collections JSON".into()))?;
            Ok(Some(
                collections::try_parse_value(&parsed)
                    .map_err(|_| Error::Parse("invalid remote collections JSON".into()))?,
            ))
        }
        Value::Array(_) | Value::Object(_) => Ok(Some(
            collections::try_parse_value(raw)
                .map_err(|_| Error::Parse("invalid remote collections JSON".into()))?,
        )),
        _ => Err(Error::Parse("invalid remote collections payload".into())),
    }
}

/// Parse one `sync_pull_collections` response. `None` means there was no remote row to apply
/// (keep local state); `Some(empty)` is an explicit empty document. Accepts either an RPC row
/// array, a row object, the `collections_json` array/string, or a direct array of collections.
fn parse_pull_collections_response(value: &Value) -> Result<Option<Vec<Collection>>> {
    match value {
        Value::Null => Ok(None),
        Value::Array(rows) => {
            let Some(first) = rows.first() else { return Ok(None) };
            // A direct array of collections is distinguishable from Supabase's row array only by
            // shape: a row carries `collections_json`/`collectionsJson`.
            let is_row = first
                .as_object()
                .is_some_and(|o| o.contains_key("collections_json") || o.contains_key("collectionsJson"));
            if is_row {
                parse_remote_collections_payload(first)
            } else if first.as_object().is_some_and(|o| o.contains_key("id") || o.contains_key("title")) {
                Ok(Some(
                    collections::try_parse_value(value)
                        .map_err(|_| Error::Parse("invalid remote collections JSON".into()))?,
                ))
            } else {
                Ok(None)
            }
        }
        Value::Object(_) => parse_remote_collections_payload(value),
        Value::String(text) => parse_remote_collections_payload(&Value::String(text.clone())),
        _ => Err(Error::Parse("invalid remote collections payload".into())),
    }
}

/// Pull one profile's collections document. `Ok(None)` means the account had no row; an error is a
/// transport/format failure and must leave the durable local set untouched.
pub fn pull_collections(session: &Session, profile: &str) -> Result<Option<Vec<Collection>>> {
    let pid = collection_profile(profile)?;
    let c = require_config()?;
    let body = collections_pull_body(pid)?;
    let value = ok(call(
        &c,
        "POST",
        "/rest/v1/rpc/sync_pull_collections",
        Some(&session.access_token),
        Some(&body),
        false,
    )?)?;
    parse_pull_collections_response(&value)
}

/// Fully replace one profile's account collections document. The payload keeps `sources` and adds
/// the legacy `catalogSources` projection. Only call after a confirmed local save.
pub fn push_collections(session: &Session, profile: &str, collections: &[Collection]) -> Result<()> {
    let pid = collection_profile(profile)?;
    let c = require_config()?;
    let body = collections_push_body(pid, collections)?;
    ok(call(
        &c,
        "POST",
        "/rest/v1/rpc/sync_push_collections",
        Some(&session.access_token),
        Some(&body),
        true,
    )?)?;
    Ok(())
}

/// One addon row as Nuvio stores it.
#[derive(Clone, Debug, PartialEq)]
pub struct AddonRow {
    pub url: String,
    pub display_name: Option<String>,
    pub enabled: bool,
    pub sort_order: i64,
}

/// Nuvio's `extractAddonEntries`: sort by `sort_order` (then source order), drop rows without a
/// URL, dedupe by canonical URL.
pub fn addon_rows(rows: &Value) -> Vec<AddonRow> {
    let mut out: Vec<(i64, usize, AddonRow)> = rows
        .as_array()
        .map(|a| {
            a.iter()
                .enumerate()
                .filter_map(|(i, r)| {
                    let url = str_field(r, &["url", "base_url"]);
                    if url.is_empty() {
                        return None;
                    }
                    let order = ["sort_order", "sortOrder", "position"]
                        .iter()
                        .find_map(|k| r.get(*k).and_then(|v| v.as_i64().or_else(|| v.as_str().and_then(|s| s.parse().ok()))))
                        .unwrap_or(i as i64);
                    let name = str_field(r, &["display_name", "displayName", "custom_name", "customName", "alias", "name"]);
                    Some((order, i, AddonRow { url, display_name: (!name.is_empty()).then_some(name), enabled: bool_field(r, &["enabled"], true), sort_order: order }))
                })
                .collect()
        })
        .unwrap_or_default();
    out.sort_by_key(|(o, i, _)| (*o, *i));
    let mut seen = std::collections::HashSet::new();
    out.into_iter().map(|(_, _, r)| r).filter(|r| seen.insert(addons::url_key(&r.url))).collect()
}

/// The same addon configuration in two shapes must produce the SAME fingerprint: the account's
/// rows (cheap boot probe) and the installed `AddonSet` (written when the set is applied). A
/// mismatch would either re-fetch on every boot or miss a real account change.
///
/// the position is part of the fingerprint. The old helper sorted the tuples,
/// which made a cloud REORDER (`sort_order` in the documented API) invisible to both the boot
/// probe and the Settings > Addons Sync action. Both inputs arrive in `sort_order` sequence, so
/// indexing them yields the same value on either side.
fn fingerprint_parts(parts: Vec<(usize, String, bool, String)>) -> String {
    format!("{parts:?}")
}

pub fn addon_rows_fingerprint(rows: &[AddonRow]) -> String {
    fingerprint_parts(rows.iter().enumerate().map(|(i, r)| {
        (i, addons::canonicalize_url(&r.url), r.enabled, r.display_name.clone().unwrap_or_default())
    }).collect())
}

pub fn addon_set_fingerprint(addons: &[crate::model::Addon]) -> String {
    fingerprint_parts(addons.iter().enumerate().map(|(i, a)| {
        (i, a.transport_url.clone(), !a.disabled, a.display_name.clone().unwrap_or_default())
    }).collect())
}

/// a cheap boot-time probe for account-side addon changes — ONE REST read of the
/// profile's addon rows, no manifest fetches. A change is then handled by the existing
/// [`addons`] path, which does fetch manifests. A fault is not a change: the caller must treat
/// `Err` as "keep the persisted set", never as "the account is now empty".
pub fn addons_fingerprint(session: &Session, profile_id: &str) -> Result<String> {
    let c = require_config()?;
    let s = fresh(session)?;
    let mut index = library_profile(profile_id)?;
    if index != 1 {
        if let Ok(ps) = profiles(&s) {
            if ps.iter().any(|p| p.id == index.to_string() && p.uses_primary_addons) {
                index = 1;
            }
        }
    }
    Ok(addon_rows_fingerprint(&addon_rows(&fetch_rows(&c, &s, index)?)))
}

fn fetch_rows(c: &Config, s: &Session, profile_index: u32) -> Result<Value> {
    // the documented Nuvio Server API reads addons with a plain table GET —
    // `GET /rest/v1/addons?select=*&profile_id=eq.<n>&order=sort_order` (Bearer + apikey, both
    // added by `call`). RLS scopes rows to the signed-in user, so no `user_id` filter (and no
    // extra `get_sync_owner` RPC) is needed. Pushes are the RPC side (`sync_push_addons`), which
    // this client never calls: it is a full replace that deletes omitted addons.
    let q = format!("/rest/v1/addons?select=*&profile_id=eq.{profile_index}&order=sort_order");
    match call(c, "GET", &q, Some(&s.access_token), None, true)? {
        (st, v) if (200..300).contains(&st) => return Ok(v),
        (404, _) => {}
        (st, _) => return Err(Error::Status(st)),
    }
    // Compatibility fallbacks for older/self-hosted backends that predate the documented table.
    // Neither is in the public spec; keep them only for installs that need them.
    let owner = owner_id(c, s)?;
    let owner_q = http::encode_component(&owner);
    let q = format!("/rest/v1/tv_addons?owner_id=eq.{owner_q}&select=*&order=position.asc");
    match call(c, "GET", &q, Some(&s.access_token), None, true)? {
        (st, v) if (200..300).contains(&st) => return Ok(v),
        (404, _) => {}
        (st, _) => return Err(Error::Status(st)),
    }
    ok(call(c, "POST", "/rest/v1/rpc/sync_pull_addons", Some(&s.access_token), Some(&json!({"p_profile_id": profile_index})), false)?)
}

/// Turn rows into addons, fetching manifests in parallel. A row whose manifest cannot be fetched
/// is kept (so the user's list survives a flaky addon) with an empty manifest named after it,
/// except the two Nuvio defaults, which fall back to their built-in manifests.
pub fn addons_from_rows(rows: &[AddonRow], deadline: Duration) -> Vec<Addon> {
    let mut set = AddonSet {
        addons: rows
            .iter()
            .map(|r| Addon {
                transport_url: addons::canonicalize_url(&r.url),
                manifest: Manifest::default(),
                disabled: !r.enabled,
                display_name: r.display_name.clone(),
            })
            .collect(),
    };
    set.refresh_manifests(deadline);
    for a in set.addons.iter_mut() {
        if !a.manifest.id.is_empty() {
            continue;
        }
        let key = addons::url_key(&a.transport_url);
        if key == addons::url_key(addons::CINEMETA_URL) {
            a.manifest = addons::builtin_cinemeta().manifest;
        } else if key == addons::url_key(addons::OPENSUBTITLES_URL) {
            a.manifest = addons::builtin_opensubtitles().manifest;
        } else {
            a.manifest.name = a.display_name.clone().unwrap_or_else(|| host_of(&a.transport_url));
        }
    }
    set.addons
}

fn host_of(url: &str) -> String {
    url.split("://").nth(1).unwrap_or(url).split('/').next().unwrap_or(url).to_string()
}

/// The profile's installed addons in the user's order, manifests included where Nuvio stores
/// them (else fetched).
pub fn addons(session: &Session, profile_id: &str) -> Result<Vec<Addon>> {
    let c = require_config()?;
    let s = fresh(session)?;
    let mut index = library_profile(profile_id)?;
    if index != 1 {
        if let Ok(ps) = profiles(&s) {
            if ps.iter().any(|p| p.id == index.to_string() && p.uses_primary_addons) {
                index = 1;
            }
        }
    }
    let rows = addon_rows(&fetch_rows(&c, &s, index)?);
    Ok(addons_from_rows(&rows, Duration::from_secs(15)))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The cheap boot probe reads account rows; the value written when a set is applied comes from
    /// `Addon`s. They must agree byte for byte, or every launch would look like a change.
    #[test]
    fn account_rows_and_installed_addons_produce_the_same_fingerprint() {
        let rows = vec![AddonRow {
            url: "https://a.example/manifest.json".into(),
            display_name: Some("A".into()), enabled: true, sort_order: 0,
        }];
        let addons = vec![crate::model::Addon {
            transport_url: addons::canonicalize_url("https://a.example/manifest.json"),
            manifest: Default::default(), disabled: false, display_name: Some("A".into()),
        }];
        assert_eq!(addon_rows_fingerprint(&rows), addon_set_fingerprint(&addons));
        let removed = vec![];
        assert_ne!(addon_rows_fingerprint(&rows), addon_set_fingerprint(&removed),
            "an addon deleted in the account must change the fingerprint");
    }

    /// a reorder in the Nuvio cloud is a real config change. The old helper
    /// sorted the fingerprint tuples, so a viewer reordering addons on nuvio.tv saw nothing happen
    /// on the TV until some other field changed.
    #[test]
    fn a_cloud_reorder_changes_the_fingerprint() {
        let a = AddonRow { url: "https://a.example/manifest.json".into(), display_name: None, enabled: true, sort_order: 0 };
        let b = AddonRow { url: "https://b.example/manifest.json".into(), display_name: None, enabled: true, sort_order: 1 };
        let before = addon_rows_fingerprint(&[a.clone(), b.clone()]);
        let after = addon_rows_fingerprint(&[b, a]);
        assert_ne!(before, after, "a sort_order reorder must read as an account change");
    }

    #[test]
    fn rows_sort_dedupe_and_map() {
        let v = json!([
            {"url": "https://torrentio.strem.fun/rd=KEY/manifest.json", "sort_order": 2, "enabled": true},
            {"url": "https://v3-cinemeta.strem.io", "sort_order": 0, "enabled": "true", "name": "Meta"},
            {"url": "https://cinemeta-v3.strem.io/manifest.json", "sort_order": 1},
            {"base_url": "https://aio.example/stremio/abc", "position": 3, "enabled": 0},
            {"name": "no url"}
        ]);
        let rows = addon_rows(&v);
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].display_name.as_deref(), Some("Meta"));
        assert!(rows[1].url.contains("torrentio"));
        assert!(!rows[2].enabled);
    }

    #[test]
    fn sessions_from_supabase_shapes() {
        // header.payload.sig with payload {"sub":"u-1","exp":2000000000}
        let payload = plx_base::b64::encode(br#"{"sub":"u-1","exp":2000000000}"#).replace('=', "").replace('+', "-").replace('/', "_");
        let tok = format!("eyJhbGciOiJIUzI1NiJ9.{payload}.sig");
        let s = session_from(&json!({"access_token": tok, "refresh_token": "r"})).unwrap();
        assert_eq!(s.user_id, "u-1");
        assert_eq!(s.expires_at_unix, 2_000_000_000);
        let s = session_from(&json!({"session": {"access_token": "a.b.c", "refresh_token": "r", "expires_at": 5, "user": {"id": "x"}}})).unwrap();
        assert_eq!((s.user_id.as_str(), s.expires_at_unix), ("x", 5));
        assert!(session_from(&json!({"access_token": "a"})).is_none());
    }

    #[test]
    fn profiles_map() {
        let p = map_profile(&json!({"profile_index": 2, "name": "Kids", "uses_primary_addons": "true"})).unwrap();
        assert_eq!((p.id.as_str(), p.name.as_str(), p.uses_primary_addons), ("2", "Kids", true));
        // Deliberately changed pin: a row with no usable slot is dropped
        // (None), not collapsed onto slot 1 as "Profile 1".
        assert!(map_profile(&json!({})).is_none());
        assert!(map_profile(&json!({"profile_index": 0})).is_none());
    }

    #[test]
    fn official_profile_rows_map_avatar_and_lock_fields() {
        let p = map_profile(&json!({
            "id": "2f0d-…", "user_id": "u", "profile_index": 2, "name": "Kids",
            "uses_primary_addons": true, "avatar_id": "avatar_lalo",
            "avatar_url": null, "avatar_color_hex": "#F45392",
            "pin_enabled": true, "pin_locked_until": null
        })).unwrap();
        assert_eq!((p.id.as_str(), p.index, p.name.as_str()), ("2", 2, "Kids"));
        assert!(p.uses_primary_addons && p.pin_enabled);
        assert_eq!(p.avatar_id.as_deref(), Some("avatar_lalo"));
        assert_eq!(p.avatar_color_hex.as_deref(), Some("#F45392"));
        assert!(p.avatar_url.is_none() && p.pin_locked_until.is_none());
        // Deliberately changed pin: an out-of-range slot is dropped outright,
        // never allowed to become slot 1 (or any real account profile).
        assert!(map_profile(&json!({"profile_index": 9})).is_none());
        assert!(map_profile(&json!({"profile_index": 7})).is_none());
    }

    #[test]
    fn retry_is_only_for_gets_and_full_replace_pushes() {
        assert!(retry_safe_classification("GET", "/rest/v1/addons?select=*"));
        assert!(retry_safe_classification("get", "/rest/v1/profiles?user_id=eq.x"));
        assert!(retry_safe_classification("POST", "/rest/v1/rpc/sync_push_profiles"));
        assert!(retry_safe_classification("POST", "/rest/v1/rpc/sync_push_profile_settings_blob"));
        assert!(retry_safe_classification("POST", "/rest/v1/rpc/sync_push_collections"));
        // Never replayed on the fallback host: the one-time exchange, every
        // delete, single-item library writes, incremental pushes/pulls, and
        // token minting/refresh.
        for path in [
            "/functions/v1/tv-logins-exchange",
            "/rest/v1/rpc/sync_delete_profile_data",
            "/rest/v1/rpc/sync_delete_library_items",
            "/rest/v1/rpc/sync_delete_watched_items",
            "/rest/v1/rpc/sync_delete_watch_progress",
            "/rest/v1/rpc/sync_push_library_items",
            "/rest/v1/rpc/sync_push_watch_progress",
            "/rest/v1/rpc/sync_push_watched_items",
            "/rest/v1/rpc/sync_pull_library",
            "/rest/v1/rpc/poll_tv_login_session",
            "/auth/v1/signup",
            "/auth/v1/token?grant_type=refresh_token",
        ] {
            assert!(!retry_safe_classification("POST", path), "{path} must not be replayed");
        }
        // The call-site flag can only narrow the classification, never widen it.
        assert!(!effective_retry_safe(true, "POST", "/functions/v1/tv-logins-exchange"));
        assert!(!effective_retry_safe(false, "GET", "/rest/v1/addons"));
        assert!(effective_retry_safe(true, "GET", "/rest/v1/addons"));
    }

    #[test]
    fn non_json_2xx_body_is_a_parse_error_not_null() {
        assert_eq!(body_value(200, b"").unwrap(), Value::Null);
        assert_eq!(body_value(204, b"  \n").unwrap(), Value::Null);
        assert_eq!(body_value(200, br#"{"a":1}"#).unwrap(), json!({"a": 1}));
        assert!(matches!(body_value(200, b"<html>oops</html>"), Err(Error::Parse(_))));
        assert!(matches!(body_value(201, b"not json"), Err(Error::Parse(_))));
        // Non-2xx: the status carries the failure, so the body stays Null.
        assert_eq!(body_value(500, b"<html>oops</html>").unwrap(), Value::Null);
        assert_eq!(body_value(404, b"").unwrap(), Value::Null);
    }

    #[test]
    fn library_profile_rejects_garbage_instead_of_defaulting_to_one() {
        assert_eq!(library_profile("1").unwrap(), 1);
        assert_eq!(library_profile(" 2 ").unwrap(), 2);
        for bad in ["", "0", "nope", "2x"] {
            assert!(matches!(library_profile(bad), Err(Error::Parse(_))), "{bad:?}");
        }
    }

    fn edit(index: u32, name: &str) -> ProfileEdit {
        ProfileEdit { index, name: name.into(), uses_primary_addons: false,
            avatar_id: None, avatar_url: None, avatar_color_hex: None }
    }

    #[test]
    fn profile_push_is_a_full_roster_with_six_slots_declared() {
        let body = profiles_body(&[edit(1, "Main"), edit(2, "Kids")]).unwrap();
        assert_eq!(body["p_client_max_profiles"], 6);
        assert_eq!(body["p_profiles"][0]["profile_index"], 1);
        assert_eq!(body["p_profiles"][1]["name"], "Kids");
        // never send PIN fields: the server owns them
        assert!(body["p_profiles"][1].get("pin_enabled").is_none());
        // fields the caller did not supply stay absent so a rename keeps the old avatar
        assert!(body["p_profiles"][1].get("avatar_id").is_none());
        assert!(body["p_profiles"][1].get("avatar_url").is_none());
    }

    #[test]
    fn a_partial_or_duplicate_roster_is_refused_before_any_request() {
        assert!(profiles_body(&[]).is_err());
        assert!(profiles_body(&[edit(1, "Main"), edit(1, "Again")]).is_err());
        assert!(profiles_body(&[edit(0, "Zero")]).is_err());
        assert!(profiles_body(&[edit(7, "Seven")]).is_err());
        assert!(profiles_body(&[edit(1, "")]).is_err());
        assert!(profiles_body(&[edit(1, &"x".repeat(65))]).is_err());
        let mut named = edit(1, "Main");
        named.avatar_id = Some("avatar_lalo".into());
        named.avatar_url = Some("https://example.invalid/a.png".into());
        assert_eq!(profiles_body(&[named]).unwrap()["p_profiles"][0]["avatar_id"], "avatar_lalo");
    }

    #[test]
    fn the_primary_profile_cannot_be_deleted() {
        assert!(delete_profile(&Session { access_token: String::new(), refresh_token: String::new(),
            user_id: String::new(), expires_at_unix: 0 }, 1).is_err());
    }

    #[test]
    fn avatar_urls_encode_each_storage_segment() {
        assert_eq!(
            avatar_image_url("https://api.nuvio.tv/", "animals/bram v1.png"),
            "https://api.nuvio.tv/storage/v1/object/public/avatars/animals/bram%20v1.png"
        );
    }

    #[test]
    fn settings_pushes_are_scoped_to_the_native_platform() {
        let mut map = serde_json::Map::new();
        map.insert("defaultSubtitleLanguage".into(), json!("fr"));
        let body = settings_body(3, &map).unwrap();
        assert_eq!(body["p_profile_id"], 3);
        assert_eq!(body["p_platform"], "webos-native");
        assert_eq!(body["p_settings_json"]["defaultSubtitleLanguage"], "fr");
        assert!(settings_body(0, &map).is_err());
    }

    #[test]
    fn collections_rpc_bodies_are_profile_scoped_and_keep_legacy_sources() {
        assert_eq!(collections_pull_body(2).unwrap(), json!({"p_profile_id": 2}));
        assert!(collections_pull_body(0).is_err());
        assert!(collections_pull_body(7).is_err());
        let docs = collections::parse_value(&json!([{
            "id": "c1", "title": "C1", "viewMode": "FOLLOW_LAYOUT",
            "folders": [{
                "id": "f1", "title": "F1",
                "catalogSources": [
                    {"addonId": "aio-metadata", "type": "movie", "catalogId": "top", "genre": "None"}
                ]
            }]
        }]));
        let body = collections_push_body(3, &docs).unwrap();
        assert_eq!(body["p_profile_id"], 3);
        assert_eq!(body["p_collections_json"][0]["id"], "c1");
        assert_eq!(body["p_collections_json"][0]["folders"][0]["sources"][0]["provider"], "addon");
        assert_eq!(
            body["p_collections_json"][0]["folders"][0]["catalogSources"][0]["catalogId"],
            "top"
        );
        assert!(collections_push_body(0, &docs).is_err());
        assert!(collections_pull_body(7).is_err());
    }

    #[test]
    fn collections_pull_response_accepts_rows_strings_and_direct_arrays() {
        let row = json!([{
            "collections_json": [{
                "id": "c1", "title": "C1", "folders": []
            }]
        }]);
        let parsed = parse_pull_collections_response(&row).unwrap().unwrap();
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].id, "c1");

        let string_row = json!([{
            "collectionsJson": "[{\"id\":\"c2\",\"title\":\"C2\",\"folders\":[]}]"
        }]);
        assert_eq!(parse_pull_collections_response(&string_row).unwrap().unwrap()[0].id, "c2");

        let direct = json!([{"id": "c3", "title": "C3", "folders": []}]);
        assert_eq!(parse_pull_collections_response(&direct).unwrap().unwrap()[0].id, "c3");

        // An explicit empty array in a row is a value; no row at all means keep local.
        assert_eq!(
            parse_pull_collections_response(&json!([{"collections_json": []}])).unwrap(),
            Some(Vec::new())
        );
        assert_eq!(parse_pull_collections_response(&json!([])).unwrap(), None);
        assert_eq!(parse_pull_collections_response(&json!([{}])).unwrap(), None);
        assert_eq!(parse_pull_collections_response(&Value::Null).unwrap(), None);

        assert!(matches!(
            parse_pull_collections_response(&json!([{"collections_json": "{bad"}])),
            Err(Error::Parse(_))
        ));
        assert!(matches!(parse_pull_collections_response(&json!(42)), Err(Error::Parse(_))));
    }

    #[test]
    fn nonce_is_urlsafe() {
        let n = nonce();
        assert_eq!(n.len(), 32);
        assert!(n.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'));
        assert_ne!(n, nonce());
    }

    #[test]
    fn unconfigured_build_says_so() {
        configure(Config::default());
        assert!(!available());
        assert!(matches!(start_login(), Err(Error::Parse(_))));
        *OVERRIDE.lock().unwrap() = None;
    }
}

/// Safe account diagnostics supplied by the shim: callers must pass only fixed categories/statuses.
pub fn log_account_event(message: &str) { plx_base::eventlog::log(message); }

/// Account-backed My List, paged with the same RPC as NuvioTVSmart.
/// These rows may include private addon fields; callers must never log the raw response.
pub fn saved_library(session: &Session, profile: &str) -> Result<Vec<crate::model::MetaPreview>> {
    let c = require_config()?;
    let pid = library_profile(profile)?;
    let mut items = Vec::new();
    // Explicit page cap: a server that always returns a full page must not
    // keep this pull looping (200 pages x 500 rows bounds the walk).
    for page in 0u32..200 {
        let offset = page * 500;
        let v = ok(call(&c, "POST", "/rest/v1/rpc/sync_pull_library", Some(&session.access_token),
            Some(&json!({"p_profile_id":pid,"p_limit":500,"p_offset":offset})), false)?)?;
        let rows = v.as_array().ok_or_else(|| Error::Parse("invalid saved library page".into()))?;
        items.extend(rows.iter().filter_map(library_preview));
        if rows.len() < 500 { return Ok(items); }
    }
    Err(Error::Parse("saved library pagination exceeded limit".into()))
}

fn library_profile(profile: &str) -> Result<u32> {
    profile.trim().parse::<u32>().ok().filter(|n| *n > 0)
        .ok_or_else(|| Error::Parse("invalid library profile".into()))
}

fn library_preview(v: &Value) -> Option<crate::model::MetaPreview> {
    let id = str_field(v, &["content_id", "contentId"]);
    let type_ = str_field(v, &["content_type", "contentType"]);
    if id.is_empty() || !matches!(type_.as_str(), "movie" | "series") { return None; }
    Some(crate::model::MetaPreview {
        id, type_, name: str_field(v, &["name", "title"]),
        poster: v["poster"].as_str().map(str::to_string),
        background: v["background"].as_str().map(str::to_string),
        logo: v["logo"].as_str().map(str::to_string),
        description: v["description"].as_str().map(str::to_string),
        release_info: v["release_info"].as_str().map(str::to_string),
        imdb_rating: match &v["imdb_rating"] { Value::Number(n) => Some(n.to_string()), Value::String(s) => Some(s.clone()), _ => None },
        genres: v["genres"].as_array().map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect()).unwrap_or_default(),
        // The account's saved rows carry the same facts a catalog row does, so a My List poster
        // can word Length and Age rating instead of falling back to its year.
        runtime: { let r = str_field(v, &["runtime"]); (!r.is_empty()).then_some(r) },
        certification: {
            let c = str_field(v, &["certification", "ageRating", "age_rating"]);
            (!c.is_empty()).then_some(c)
        },
        ..Default::default()
    })
}

/// Mutate ONE item, rather than replacing the whole library and overwriting another device's changes.
/// The item/delta RPC signatures are verified against the deployed Nuvio backend's OpenAPI schema.
pub fn save_library_item(session: &Session, profile: &str, meta: &crate::model::Meta, saved: bool) -> Result<()> {
    let c = require_config()?;
    let (path, payload) = library_write(profile, meta, saved)?;
    ok(call(&c, "POST", path, Some(&session.access_token), Some(&payload), false)?)?;
    Ok(())
}

fn library_write(profile: &str, meta: &crate::model::Meta, saved: bool) -> Result<(&'static str, Value)> {
    let pid = library_profile(profile)?;
    if !matches!(meta.type_.as_str(), "movie" | "series") || meta.id.is_empty() || meta.id.len() > 512 || meta.id.chars().any(char::is_control) {
        return Err(Error::Parse("invalid saved library item".into()));
    }
    let common = json!({"p_profile_id":pid,"p_origin_client_id":"nuvio-native"});
    let mut payload = common;
    if saved {
        payload["p_items"] = json!([{
            "content_id":meta.id,"content_type":meta.type_,"name":meta.name,
            "poster":meta.poster,"poster_shape":"POSTER","background":meta.background,"logo":meta.logo,
            "description":meta.description,"release_info":meta.release_info,
            "imdb_rating":meta.imdb_rating.as_deref().and_then(|s| s.parse::<f64>().ok()).filter(|n| n.is_finite()),
            "genres":meta.genres,"addon_base_url":null,"added_at":now_unix()*1000
        }]);
        Ok(("/rest/v1/rpc/sync_push_library_items", payload))
    } else {
        payload["p_keys"] = json!([{"content_id":meta.id,"content_type":meta.type_}]);
        Ok(("/rest/v1/rpc/sync_delete_library_items", payload))
    }
}

// account watch progress. Nuvio's own clients write these rows through the same
// Supabase backend as My List; the shim mirrors `/:timeline` into it and pulls other devices' rows
// back. These are the household's viewing record — never log a raw response.
/// One title's resume point. `last_watched` and the positions are unix milliseconds / durations in
/// ms, as Nuvio's `sync_push_watch_progress` takes them.
#[derive(Clone, Debug, PartialEq)]
pub struct WatchProgress {
    pub content_id: String,   // "tt0133093" (movie) or "tt0944947" (series)
    pub content_type: String, // "movie" | "series"
    pub video_id: String,     // the film's own id or the episode's addon id
    pub season: Option<i64>,
    pub episode: Option<i64>,
    pub position: i64,
    pub duration: i64,
    pub last_watched: i64,
}

impl WatchProgress {
    /// Nuvio keys a film by its `content_id` and an episode by `content_id_s{season}e{episode}`.
    pub fn progress_key(&self) -> String {
        watch_progress_key(&self.content_id, self.season, self.episode)
    }
}

/// The `progress_key` Nuvio keys a resume point by: the film's `content_id`, or
/// `content_id_s{season}e{episode}` for an episode. The delete RPC takes this
/// key rather than the entry fields, so callers build it from the same
/// identity they pushed the entry under.
pub fn watch_progress_key(content_id: &str, season: Option<i64>, episode: Option<i64>) -> String {
    match (season, episode) {
        (Some(s), Some(e)) => format!("{content_id}_s{s}e{e}"),
        _ => content_id.to_string(),
    }
}

pub fn push_watch_progress(session: &Session, profile: &str, entries: &[WatchProgress]) -> Result<()> {
    if entries.is_empty() { return Ok(()); }
    let c = require_config()?;
    let (path, payload) = watch_push_body(profile, entries)?;
    ok(call(&c, "POST", path, Some(&session.access_token), Some(&payload), false)?)?;
    Ok(())
}

fn watch_id_ok(s: &str) -> bool {
    !s.is_empty() && s.len() <= 512 && !s.chars().any(char::is_control)
}

fn watch_push_body(profile: &str, entries: &[WatchProgress]) -> Result<(&'static str, Value)> {
    let pid = library_profile(profile)?;
    if entries.len() > 50 { return Err(Error::Parse("watch progress batch too large".into())); }
    let mut rows = Vec::with_capacity(entries.len());
    for e in entries {
        if !matches!(e.content_type.as_str(), "movie" | "series")
            || !watch_id_ok(&e.content_id) || !watch_id_ok(&e.video_id) {
            return Err(Error::Parse("invalid watch progress entry".into()));
        }
        rows.push(json!({
            "content_id":e.content_id,"content_type":e.content_type,"video_id":e.video_id,
            "season":e.season,"episode":e.episode,"position":e.position,"duration":e.duration,
            "last_watched":e.last_watched,"progress_key":e.progress_key()
        }));
    }
    Ok(("/rest/v1/rpc/sync_push_watch_progress", json!({"p_profile_id":pid,"p_entries":rows})))
}

pub fn pull_watch_progress(session: &Session, profile: &str) -> Result<Vec<WatchProgress>> {
    let c = require_config()?;
    let pid = library_profile(profile)?;
    let v = ok(call(&c, "POST", "/rest/v1/rpc/sync_pull_watch_progress", Some(&session.access_token),
        Some(&json!({"p_profile_id":pid,"p_limit":200})), false)?)?;
    // A non-array is a backend change, not an empty history — treating it as empty would silently
    // erase a person's resume points on the next merge.
    if !v.is_array() { return Err(Error::Parse("invalid watch progress page".into())); }
    Ok(v.as_array().into_iter().flatten().filter_map(watch_progress_row).collect())
}

fn i64_field(v: &Value, keys: &[&str]) -> i64 {
    opt_i64_field(v, keys).unwrap_or(0)
}

/// Absent stays `None` rather than 0: that is what names "no episode" instead of season zero.
fn opt_i64_field(v: &Value, keys: &[&str]) -> Option<i64> {
    keys.iter().find_map(|k| v.get(*k).and_then(|x| match x {
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
        Value::String(s) => s.trim().parse::<i64>().ok(),
        _ => None,
    }))
}

/// One watched-history row. `watched_at` is unix milliseconds, as
/// `sync_push_watched_items` takes it and `sync_pull_watched_items` returns
/// it. A series episode carries its season/episode; a film carries neither.
#[derive(Clone, Debug, PartialEq)]
pub struct WatchedItem {
    pub content_id: String,
    pub content_type: String, // "movie" | "series"
    pub title: Option<String>,
    pub season: Option<i64>,
    pub episode: Option<i64>,
    pub watched_at: i64,
}

/// The identity a watched-history delete names: a film by `content_id`, an
/// episode by `content_id` plus season/episode (the documented key shape
/// carries no `content_type`).
#[derive(Clone, Debug, PartialEq)]
pub struct WatchedKey {
    pub content_id: String,
    pub season: Option<i64>,
    pub episode: Option<i64>,
}

pub fn push_watched_items(session: &Session, profile: &str, items: &[WatchedItem]) -> Result<()> {
    if items.is_empty() { return Ok(()); }
    let c = require_config()?;
    let (path, payload) = watched_push_body(profile, items)?;
    ok(call(&c, "POST", path, Some(&session.access_token), Some(&payload), false)?)?;
    Ok(())
}

fn watched_push_body(profile: &str, items: &[WatchedItem]) -> Result<(&'static str, Value)> {
    let pid = library_profile(profile)?;
    if items.len() > 50 { return Err(Error::Parse("watched items batch too large".into())); }
    let mut rows = Vec::with_capacity(items.len());
    for it in items {
        if !matches!(it.content_type.as_str(), "movie" | "series") || !watch_id_ok(&it.content_id) {
            return Err(Error::Parse("invalid watched item".into()));
        }
        // The documented examples omit `title`/`season`/`episode` when they do
        // not apply (a film has no season), so absent fields stay absent.
        let mut row = json!({
            "content_id":it.content_id,"content_type":it.content_type,"watched_at":it.watched_at
        });
        if let Some(title) = &it.title { row["title"] = json!(title); }
        if let Some(s) = it.season { row["season"] = json!(s); }
        if let Some(e) = it.episode { row["episode"] = json!(e); }
        rows.push(row);
    }
    Ok(("/rest/v1/rpc/sync_push_watched_items", json!({"p_profile_id":pid,"p_items":rows})))
}

pub fn delete_watched_items(session: &Session, profile: &str, keys: &[WatchedKey]) -> Result<()> {
    if keys.is_empty() { return Ok(()); }
    let c = require_config()?;
    let (path, payload) = watched_delete_body(profile, keys)?;
    ok(call(&c, "POST", path, Some(&session.access_token), Some(&payload), false)?)?;
    Ok(())
}

fn watched_delete_body(profile: &str, keys: &[WatchedKey]) -> Result<(&'static str, Value)> {
    let pid = library_profile(profile)?;
    if keys.len() > 50 { return Err(Error::Parse("watched keys batch too large".into())); }
    let mut rows = Vec::with_capacity(keys.len());
    for k in keys {
        if !watch_id_ok(&k.content_id) {
            return Err(Error::Parse("invalid watched key".into()));
        }
        let mut row = json!({"content_id":k.content_id});
        if let Some(s) = k.season { row["season"] = json!(s); }
        if let Some(e) = k.episode { row["episode"] = json!(e); }
        rows.push(row);
    }
    Ok(("/rest/v1/rpc/sync_delete_watched_items", json!({"p_profile_id":pid,"p_keys":rows})))
}

/// Delete resume points by `progress_key` (see [`watch_progress_key`]). One key
/// uses the documented single shape (`p_progress_key`); more use `p_keys`.
pub fn delete_watch_progress(session: &Session, profile: &str, progress_keys: &[String]) -> Result<()> {
    if progress_keys.is_empty() { return Ok(()); }
    let c = require_config()?;
    let (path, payload) = delete_progress_body(profile, progress_keys)?;
    ok(call(&c, "POST", path, Some(&session.access_token), Some(&payload), false)?)?;
    Ok(())
}

fn delete_progress_body(profile: &str, progress_keys: &[String]) -> Result<(&'static str, Value)> {
    let pid = library_profile(profile)?;
    if progress_keys.len() > 50 { return Err(Error::Parse("watch progress delete batch too large".into())); }
    if progress_keys.iter().any(|k| !watch_id_ok(k)) {
        return Err(Error::Parse("invalid watch progress key".into()));
    }
    let body = if progress_keys.len() == 1 {
        json!({"p_profile_id":pid,"p_progress_key":progress_keys[0]})
    } else {
        json!({"p_profile_id":pid,"p_keys":progress_keys})
    };
    Ok(("/rest/v1/rpc/sync_delete_watch_progress", body))
}

/// The profile's watched history, newest first. Pages of 500 until a short
/// page; the page count is bounded so a pathological history cannot keep a
/// boot pull going forever — the newest pages are the ones that matter.
pub fn pull_watched_items(session: &Session, profile: &str) -> Result<Vec<WatchedItem>> {
    let c = require_config()?;
    let pid = library_profile(profile)?;
    let mut out = Vec::new();
    for page in 1..=20u32 {
        let v = ok(call(&c, "POST", "/rest/v1/rpc/sync_pull_watched_items", Some(&session.access_token),
            Some(&json!({"p_profile_id":pid,"p_page":page,"p_page_size":500})), false)?)?;
        // A non-array is a backend change, not an empty history (as for progress).
        if !v.is_array() { return Err(Error::Parse("invalid watched items page".into())); }
        let rows = v.as_array().into_iter().flatten();
        let mut page_len = 0usize;
        for r in rows {
            page_len += 1;
            if let Some(item) = watched_item_row(r) { out.push(item); }
        }
        if page_len < 500 { break; }
    }
    Ok(out)
}

fn watched_item_row(v: &Value) -> Option<WatchedItem> {
    let content_id = str_field(v, &["content_id", "contentId"]);
    let content_type = str_field(v, &["content_type", "contentType"]);
    if content_id.is_empty() || !matches!(content_type.as_str(), "movie" | "series") { return None; }
    let title = str_field(v, &["title"]);
    Some(WatchedItem {
        content_id, content_type,
        title: (!title.is_empty()).then_some(title),
        season: opt_i64_field(v, &["season", "season_number"]),
        episode: opt_i64_field(v, &["episode", "episode_number"]),
        watched_at: i64_field(v, &["watched_at", "watchedAt"]),
    })
}

fn watch_progress_row(v: &Value) -> Option<WatchProgress> {
    let content_id = str_field(v, &["content_id", "contentId"]);
    let content_type = str_field(v, &["content_type", "contentType"]);
    let video_id = str_field(v, &["video_id", "videoId"]);
    if content_id.is_empty() || video_id.is_empty() || !matches!(content_type.as_str(), "movie" | "series") { return None; }
    Some(WatchProgress {
        content_id, content_type, video_id,
        season: opt_i64_field(v, &["season", "season_number"]),
        episode: opt_i64_field(v, &["episode", "episode_number"]),
        position: i64_field(v, &["position"]), duration: i64_field(v, &["duration"]),
        last_watched: i64_field(v, &["last_watched", "lastWatched"]),
    })
}

#[cfg(test)]
mod progress_tests {
    use super::*;
    fn entry() -> WatchProgress {
        WatchProgress { content_id:"tmdb:550".into(), content_type:"movie".into(), video_id:"tmdb:550".into(),
            season:None, episode:None, position:60_000, duration:7_200_000, last_watched:1_700_000_000_000 }
    }
    #[test]
    fn watch_push_body_is_profile_scoped_and_ms_shaped() {
        let (path, body) = watch_push_body("3", &[entry()]).unwrap();
        assert_eq!(path, "/rest/v1/rpc/sync_push_watch_progress");
        assert_eq!(body["p_profile_id"], 3);
        assert_eq!(body["p_entries"][0], json!({
            "content_id":"tmdb:550","content_type":"movie","video_id":"tmdb:550",
            "season":null,"episode":null,"position":60_000,"duration":7_200_000,
            "last_watched":1_700_000_000_000i64,"progress_key":"tmdb:550"
        }));
    }
    #[test]
    fn an_episode_row_names_its_series_and_its_own_progress_key() {
        let e = WatchProgress { content_id:"tt0944947".into(), content_type:"series".into(),
            video_id:"tt0944947:1:2".into(), season:Some(1), episode:Some(2),
            position:60_000, duration:3_600_000, last_watched:1_700_000_000_000 };
        assert_eq!(e.progress_key(), "tt0944947_s1e2");
        let (_, body) = watch_push_body("1", &[e]).unwrap();
        assert_eq!(body["p_entries"][0]["season"], 1);
        assert_eq!(body["p_entries"][0]["episode"], 2);
        assert_eq!(body["p_entries"][0]["progress_key"], "tt0944947_s1e2");
    }
    #[test]
    fn empty_batch_is_a_noop_and_bad_rows_are_refused_before_any_request() {
        let session = Session { access_token:String::new(), refresh_token:String::new(), user_id:String::new(), expires_at_unix:0 };
        assert!(push_watch_progress(&session, "not-a-profile", &[]).is_ok());
        assert!(matches!(watch_push_body("0", &[entry()]), Err(Error::Parse(_))));
        let mut e = entry(); e.content_type = "episode".into();
        assert!(matches!(watch_push_body("1", &[e]), Err(Error::Parse(_))));
        let mut e = entry(); e.video_id = String::new();
        assert!(matches!(watch_push_body("1", &[e]), Err(Error::Parse(_))));
        let mut e = entry(); e.content_id = "a".repeat(513);
        assert!(matches!(watch_push_body("1", &[e]), Err(Error::Parse(_))));
        let mut e = entry(); e.content_id = "tmdb:\u{7}".into();
        assert!(matches!(watch_push_body("1", &[e]), Err(Error::Parse(_))));
        assert!(matches!(watch_push_body("1", &vec![entry(); 51]), Err(Error::Parse(_))));
        assert!(watch_push_body("1", &vec![entry(); 50]).is_ok());
    }
    #[test]
    fn watch_progress_rows_map_both_spellings_and_drop_malformed_rows() {
        let page = json!([
            {"content_id":"tmdb:550","content_type":"movie","video_id":"tmdb:550",
             "position":1000,"duration":2000,"last_watched":3000},
            {"contentId":"tt0944947","contentType":"series","videoId":"tt0944947:1:2",
             "season":1,"episode":2,"position":"4000","duration":5000.0,"lastWatched":6000},
            {"content_id":"","content_type":"movie","video_id":"tmdb:1"},
            {"content_id":"tmdb:3","content_type":"movie","video_id":""}
        ]);
        let rows: Vec<_> = page.as_array().unwrap().iter().filter_map(watch_progress_row).collect();
        assert_eq!(rows, vec![
            WatchProgress { content_id:"tmdb:550".into(), content_type:"movie".into(), video_id:"tmdb:550".into(),
                season:None, episode:None, position:1000, duration:2000, last_watched:3000 },
            WatchProgress { content_id:"tt0944947".into(), content_type:"series".into(), video_id:"tt0944947:1:2".into(),
                season:Some(1), episode:Some(2), position:4000, duration:5000, last_watched:6000 },
        ]);
        assert!(i64_field(&json!({"lastWatched":"6000"}), &["last_watched","lastWatched"]) == 6000);
    }
    fn watched() -> WatchedItem {
        WatchedItem { content_id:"tt0133093".into(), content_type:"movie".into(), title:None,
            season:None, episode:None, watched_at:1_700_000_000_000 }
    }
    #[test]
    fn watched_push_body_is_profile_scoped_and_omits_absent_fields() {
        let (path, body) = watched_push_body("2", &[watched()]).unwrap();
        assert_eq!(path, "/rest/v1/rpc/sync_push_watched_items");
        assert_eq!(body["p_profile_id"], 2);
        assert_eq!(body["p_items"][0], json!({
            "content_id":"tt0133093","content_type":"movie","watched_at":1_700_000_000_000i64
        }));
        let ep = WatchedItem { content_id:"tt0944947".into(), content_type:"series".into(),
            title:Some("Winter Is Coming".into()), season:Some(1), episode:Some(2),
            watched_at:1_700_000_000_000 };
        let (_, body) = watched_push_body("2", &[ep]).unwrap();
        assert_eq!(body["p_items"][0], json!({
            "content_id":"tt0944947","content_type":"series","title":"Winter Is Coming",
            "season":1,"episode":2,"watched_at":1_700_000_000_000i64
        }));
    }
    #[test]
    fn watched_bodies_refuse_bad_rows_and_oversized_batches_before_any_request() {
        let session = Session { access_token:String::new(), refresh_token:String::new(), user_id:String::new(), expires_at_unix:0 };
        assert!(push_watched_items(&session, "not-a-profile", &[]).is_ok());
        assert!(delete_watched_items(&session, "not-a-profile", &[]).is_ok());
        assert!(delete_watch_progress(&session, "not-a-profile", &[]).is_ok());
        assert!(matches!(watched_push_body("0", &[watched()]), Err(Error::Parse(_))));
        let mut it = watched(); it.content_type = "episode".into();
        assert!(matches!(watched_push_body("1", &[it]), Err(Error::Parse(_))));
        let mut it = watched(); it.content_id = String::new();
        assert!(matches!(watched_push_body("1", &[it]), Err(Error::Parse(_))));
        assert!(matches!(watched_push_body("1", &vec![watched(); 51]), Err(Error::Parse(_))));
        assert!(watched_push_body("1", &vec![watched(); 50]).is_ok());
        let bad_key = WatchedKey { content_id: "a\u{7}".into(), season: None, episode: None };
        assert!(matches!(watched_delete_body("1", &[bad_key]), Err(Error::Parse(_))));
        let key = WatchedKey { content_id: "tt0944947".into(), season: Some(1), episode: Some(2) };
        assert!(matches!(watched_delete_body("1", &vec![key; 51]), Err(Error::Parse(_))));
    }
    #[test]
    fn watched_delete_body_names_episodes_by_season_and_episode() {
        let keys = vec![
            WatchedKey { content_id:"tt0133093".into(), season:None, episode:None },
            WatchedKey { content_id:"tt0944947".into(), season:Some(1), episode:Some(2) },
        ];
        let (path, body) = watched_delete_body("3", &keys).unwrap();
        assert_eq!(path, "/rest/v1/rpc/sync_delete_watched_items");
        assert_eq!(body["p_profile_id"], 3);
        assert_eq!(body["p_keys"], json!([
            {"content_id":"tt0133093"},
            {"content_id":"tt0944947","season":1,"episode":2}
        ]));
    }
    #[test]
    fn delete_progress_body_uses_the_single_key_shape_for_one_key() {
        let (path, body) = delete_progress_body("1", &["tt0944947_s1e2".into()]).unwrap();
        assert_eq!(path, "/rest/v1/rpc/sync_delete_watch_progress");
        assert_eq!(body, json!({"p_profile_id":1,"p_progress_key":"tt0944947_s1e2"}));
        let (path, body) = delete_progress_body("1", &["tt0133093".into(), "tt0944947_s1e2".into()]).unwrap();
        assert_eq!(path, "/rest/v1/rpc/sync_delete_watch_progress");
        assert_eq!(body, json!({"p_profile_id":1,"p_keys":["tt0133093","tt0944947_s1e2"]}));
        assert!(matches!(delete_progress_body("0", &["tt0133093".into()]), Err(Error::Parse(_))));
        assert!(matches!(delete_progress_body("1", &[String::new()]), Err(Error::Parse(_))));
        assert!(matches!(delete_progress_body("1", &vec!["tt0133093".to_string(); 51]), Err(Error::Parse(_))));
        assert_eq!(watch_progress_key("tt0944947", Some(1), Some(2)), "tt0944947_s1e2");
        assert_eq!(watch_progress_key("tt0133093", None, None), "tt0133093");
    }
    #[test]
    fn watched_rows_map_both_spellings_and_drop_malformed_rows() {
        let page = json!([
            {"content_id":"tt0133093","content_type":"movie","title":"The Matrix","watched_at":3000},
            {"contentId":"tt0944947","contentType":"series","season":1,"episode":2,"watchedAt":"6000"},
            {"content_id":"","content_type":"movie","watched_at":1},
            {"content_id":"tt1","content_type":"episode","watched_at":1}
        ]);
        let rows: Vec<_> = page.as_array().unwrap().iter().filter_map(watched_item_row).collect();
        assert_eq!(rows, vec![
            WatchedItem { content_id:"tt0133093".into(), content_type:"movie".into(),
                title:Some("The Matrix".into()), season:None, episode:None, watched_at:3000 },
            WatchedItem { content_id:"tt0944947".into(), content_type:"series".into(),
                title:None, season:Some(1), episode:Some(2), watched_at:6000 },
        ]);
    }
}

#[cfg(test)]
mod library_tests {
    use super::*;
    #[test]
    fn single_item_writes_are_profile_scoped_and_do_not_replace_other_titles() {
        let m = crate::model::Meta { id:"tt0133093".into(),type_:"movie".into(),name:"The Matrix".into(),..Default::default() };
        let (path, body) = library_write("2", &m, true).unwrap();
        assert_eq!(path,"/rest/v1/rpc/sync_push_library_items");
        assert_eq!(body["p_profile_id"],2);
        assert_eq!(body["p_items"].as_array().unwrap().len(),1);
        assert!(body["p_items"][0]["addon_base_url"].is_null());
        let (path, body) = library_write("2", &m, false).unwrap();
        assert_eq!(path,"/rest/v1/rpc/sync_delete_library_items");
        assert_eq!(body["p_keys"],json!([{"content_id":"tt0133093","content_type":"movie"}]));
        assert!(library_write("0",&m,true).is_err());
        assert!(library_write("1",&crate::model::Meta::default(),true).is_err());
    }
    #[test]
    fn library_rows_map_without_exposing_addon_configuration() {
        let p = library_preview(&json!({"content_id":"tt0133093","content_type":"movie","name":"The Matrix","imdb_rating":8.7,"genres":["Action"],"profile_id":2})).unwrap();
        assert_eq!(p.imdb_rating.as_deref(),Some("8.7"));
        assert_eq!(p.type_,"movie");
        assert!(library_preview(&json!({"name":"missing identity"})).is_none());
    }
}
