//! Loopback browser console. The browser session only authorizes routes under /ui.

mod actions;
mod engine_settings;
#[cfg(not(target_os = "android"))]
mod hls;
mod icons;
mod network_access;
mod player;
mod reference;
mod settings;
mod views;

use std::{
    net::SocketAddr,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use axum::{
    Extension, Form, Router,
    extract::{ConnectInfo, Request, State},
    http::{HeaderMap, HeaderValue, Method, StatusCode, header, uri::Authority},
    middleware::{self, Next},
    response::{Html, IntoResponse, Redirect, Response, Sse, sse::KeepAlive},
    routing::{get, post},
};
use datastar::prelude::{ElementPatchMode, PatchElements, PatchSignals};
use futures::{StreamExt, stream};
use ring::hmac;
use seedpipe_engine::{Engine, MetaStore};
use serde::Deserialize;
use tokio::sync::{Semaphore, watch};

use crate::{
    Authenticator,
    auth::{FAILED_LOGIN_DELAY, LoginThrottle, LoopbackPeer},
    pairing::Redeemed,
};

const SESSION_COOKIE: &str = "seedpipe_ui";
/// The session cookie's name over TLS. Browsers key cookies by name, domain
/// and path but not by port or scheme, so with one name the HTTP and HTTPS
/// consoles on the same host would overwrite each other's (port-bound)
/// cookie, and a `Secure` one would shadow the HTTP sign-in for good.
const SECURE_SESSION_COOKIE: &str = "__Secure-seedpipe_ui";
/// How long a browser stays signed in without using the console: a phone is
/// paired once, not on every visit. A new token ends every session sooner.
const SESSION_SECONDS: u64 = 90 * 24 * 3600;
/// A session with less than this left (one last renewed over a day ago) is
/// renewed by the next request.
const RENEW_BELOW_SECONDS: u64 = SESSION_SECONDS - 24 * 3600;
/// Meta-store key of the session-signing key, so an engine or daemon restart
/// does not sign everyone out.
const SESSION_KEY: &str = "web_ui_session_key_v1";
const MAX_VIEWERS: usize = 16;
/// A second "Save and restart" within this many seconds saves but does not
/// restart again (a double click, or a TV remote repeating OK).
const RESTART_COOLDOWN_SECS: u64 = 10;

#[derive(Clone)]
struct Ui {
    network_access: Option<std::sync::Weak<crate::NetworkAccess>>,
    auth: Arc<dyn Authenticator>,
    engine: Engine,
    #[cfg(not(target_os = "android"))]
    hls: Option<crate::Hls>,
    session_key: Option<Arc<hmac::Key>>,
    lan: bool,
    /// This machine's own `.local` name, accepted in `Host` when `lan`.
    local_name: Option<Arc<str>>,
    settings: settings::Settings,
    engine_settings: Arc<crate::SettingsService>,
    snapshots: watch::Receiver<Arc<views::Snapshot>>,
    viewers: Arc<Semaphore>,
    /// Whether the sampler is sampling, i.e. the snapshot is current; it
    /// idles while nobody watches ([`views::sample`]).
    sampling: Arc<AtomicBool>,
    /// Sign-in throttle for authenticators without a shared `guess_throttle`.
    login_throttle: Arc<LoginThrottle>,
    /// When the console last asked for an engine restart (Unix seconds).
    restarted_at: Arc<AtomicU64>,
    /// Magnets added here that are still fetching their metadata.
    adding: Arc<views::Adding>,
    /// One-time pairing codes that sign a browser in (`/ui/pair`).
    pairing: Option<Arc<crate::Pairing>>,
    /// See [`WebUiOptions::access`].
    access: Option<Arc<crate::AccessRequests>>,
    /// See [`WebUiOptions::http_port`].
    http_port: Option<u16>,
    /// See [`WebUiOptions::update`].
    update: Option<crate::update::UpdateCheck>,
}

impl Ui {
    fn has_hls(&self) -> bool {
        #[cfg(not(target_os = "android"))]
        return self.hls.is_some();
        #[cfg(target_os = "android")]
        false
    }

    /// Whether a restart may start now: none was asked for in the last
    /// [`RESTART_COOLDOWN_SECS`]. Claims the slot when it may.
    fn claim_restart(&self) -> bool {
        claim_restart(
            &self.restarted_at,
            super::auth::unix_seconds().unwrap_or_default(),
        )
    }
}

/// Claim a restart at `now` (Unix seconds) unless one was claimed within the
/// cooldown. 0 in `restarted_at` means never.
fn claim_restart(restarted_at: &AtomicU64, now: u64) -> bool {
    let last = restarted_at.load(Ordering::Acquire);
    (last == 0 || now >= last + RESTART_COOLDOWN_SECS)
        && restarted_at
            .compare_exchange(last, now.max(1), Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
}

#[derive(Clone)]
struct BrowserSession {
    loopback: bool,
    expiry: Option<u64>,
    /// The Host, which a session cookie is signed for.
    host: String,
    /// Over TLS: cookies are `Secure` and named apart (WEB-6).
    secure: bool,
    /// Where links for other players point by default: the browser's origin
    /// (scheme and Host), or over TLS
    /// the plain-HTTP listener when other devices can reach it.
    link_origin: String,
}

/// Defaults and persistence for the optional browser console.
#[derive(Default)]
pub struct WebUiOptions {
    /// Runtime network settings for the embedded server; daemon listeners are set at launch.
    pub network_access: Option<std::sync::Weak<crate::NetworkAccess>>,
    /// Desktop HLS ([`crate::Hls::start`], which checks the worker's
    /// GStreamer plugins): the console then plays MKV files. Give the same
    /// one to [`crate::with_hls`] for the API.
    #[cfg(not(target_os = "android"))]
    pub hls: Option<crate::Hls>,
    pub token_required: bool,
    pub playback_origin: Option<String>,
    pub store: Option<Arc<dyn MetaStore>>,
    /// Also accept browsers on the local network, addressed by IP literal
    /// (or by `local_name`). Requires `token_required`.
    pub lan: bool,
    /// The machine's own mDNS name (`nas.local`), accepted in `Host` besides
    /// IP literals when `lan` is on. Only that name: where a unicast DNS
    /// server answers for `.local`, other `.local` names could be rebound.
    pub local_name: Option<String>,
    /// The session-signing key to use without a `store`, so a console rebuilt
    /// in the same process (an engine restart) keeps its sign-ins. `None`
    /// makes a new one.
    pub session_secret: Option<[u8; 32]>,
    /// Saved engine settings, shared with the REST API. `None` builds one from
    /// `store` and the running configuration, with nothing locked and no restart.
    pub engine_settings: Option<Arc<crate::SettingsService>>,
    /// The names tokenless playback answers to, given to
    /// [`crate::with_playback_hosts`] too: the console keeps its playback
    /// origin's host in them. `None` uses a list of the console's own.
    pub playback_hosts: Option<crate::PlaybackHosts>,
    /// Pairing codes that sign a browser in without the token (the sign-in
    /// page then offers a code field). Ignored without `token_required`.
    pub pairing: Option<Arc<crate::Pairing>>,
    /// Apps asking for the token, which the library page lists to allow or
    /// refuse. Give the same one to [`crate::with_access_requests`].
    /// Ignored without `token_required`.
    pub access: Option<Arc<crate::AccessRequests>>,
    /// The plain-HTTP listener's port, when other devices can reach it. On
    /// the HTTPS console, stream and playlist links then default to
    /// `http://{host}:{port}` rather than the browser's `https://` origin:
    /// VLC, Kodi and TV players often refuse a self-signed certificate.
    pub http_port: Option<u16>,
    /// The daemon's update check, shown as a notice when a newer release is
    /// out; `None` shows none.
    pub update: Option<crate::update::UpdateCheck>,
}

pub use settings::parse_web_playback_origin;

/// Mount the opt-in browser console on a router, for the plain HTTP listener
/// or the HTTPS one (or both). Requests are accepted only from actual
/// loopback peers with a loopback Host header, unless `options.lan` (or, on
/// the HTTPS listener, a required token) also admits other peers whose Host
/// is an IP literal or the machine's own `.local` name (a rebinding attacker
/// can only present a public DNS name). Over HTTPS the session cookie is
/// `Secure` and form posts must come from the `https://` origin.
pub async fn with_web_ui(
    router: Router,
    engine: Engine,
    auth: Arc<dyn Authenticator>,
    options: WebUiOptions,
) -> std::io::Result<Router> {
    if options.lan && !options.token_required {
        return Err(std::io::Error::other(
            "a LAN web console requires a management token",
        ));
    }
    let session_key = if options.token_required {
        let secret = session_secret(options.store.clone(), options.session_secret).await?;
        // The stored secret keeps sessions across restarts; the token binding ends
        // them when the token changes (a leaked token stops working everywhere).
        let key = match auth.session_binding() {
            Some(binding) => {
                let root = hmac::Key::new(hmac::HMAC_SHA256, &secret);
                hmac::sign(&root, &binding).as_ref().to_vec()
            }
            None => secret.to_vec(),
        };
        Some(Arc::new(hmac::Key::new(hmac::HMAC_SHA256, &key)))
    } else {
        None
    };
    let (snapshots_tx, snapshots) = watch::channel(Arc::new(views::Snapshot::initial(&engine)));
    let viewers = Arc::new(Semaphore::new(MAX_VIEWERS));
    let adding = Arc::new(views::Adding::default());
    let sampling = Arc::new(AtomicBool::new(false));
    let playback_hosts = options.playback_hosts.unwrap_or_default();
    let access = options.access.filter(|_| options.token_required);
    tokio::spawn(views::sample(
        engine.clone(),
        snapshots_tx,
        viewers.clone(),
        sampling.clone(),
        adding.clone(),
        access.clone(),
    ));
    let engine_settings = options.engine_settings.unwrap_or_else(|| {
        Arc::new(crate::SettingsService::new(
            options.store.clone(),
            engine.config().clone(),
            seedpipe_engine::Locked::default(),
            None,
        ))
    });
    let state = Ui {
        network_access: options.network_access,
        #[cfg(not(target_os = "android"))]
        hls: options.hls,
        auth,
        engine,
        session_key,
        lan: options.lan,
        local_name: options.local_name.map(Arc::from),
        http_port: options.http_port,
        update: options.update,
        engine_settings,
        settings: settings::Settings::load(
            options.playback_origin,
            options.store,
            playback_hosts.clone(),
        )
        .await,
        snapshots,
        viewers,
        sampling,
        login_throttle: Arc::default(),
        restarted_at: Arc::default(),
        adding,
        pairing: options.pairing.filter(|_| options.token_required),
        access,
    };
    let routes = Router::new()
        .merge(player::routes())
        .route("/", get(page))
        .route("/session", post(login))
        .route("/pair", post(pair))
        .route("/sign-out", post(logout))
        .route("/lang", get(switch_language))
        .route("/events", get(events))
        .route("/settings", get(settings::page).post(settings::save))
        .route("/settings/engine", post(engine_settings::save))
        .route(
            "/settings/network-access",
            // GET: the address a submit leaves in the browser, reloaded.
            get(|| async { Redirect::to("/ui/settings#network-access") })
                .post(network_access::save)
                .layer(axum::extract::DefaultBodyLimit::max(
                    3 * crate::network_access::MAX_PEM,
                )),
        )
        // The API reference moved to `/api/docs` (feature `api-docs`).
        .route("/api", get(reference::moved))
        .route("/api/openapi.yaml", get(reference::specification))
        // .torrent uploads: the same 16 MiB limit as the REST add route.
        .route(
            "/torrents",
            post(actions::add).layer(axum::extract::DefaultBodyLimit::max(
                crate::api::MAX_TORRENT_BODY,
            )),
        )
        .route(
            "/torrents/{ih}",
            get(actions::detail).delete(actions::remove),
        )
        .route(
            "/library/remove",
            get(actions::confirm_remove_all).post(actions::remove_all),
        )
        .route("/access/{id}/allow", post(actions::allow_access))
        .route("/access/{id}/deny", post(actions::deny_access))
        .route("/torrents/{ih}/watch", get(actions::watch))
        .route("/torrents/{ih}/files", get(actions::files))
        .route(
            "/torrents/{ih}/edit",
            get(actions::edit_form).post(actions::save_edit),
        )
        .route("/torrents/{ih}/remove", get(actions::confirm_remove))
        .route("/torrents/{ih}/magnet", get(actions::magnet))
        .route("/torrents/{ih}/debug", get(actions::debug_report))
        .route("/torrents/{ih}/playback", post(actions::playback))
        .route("/torrents/{ih}/link", get(actions::link))
        .route("/torrents/{ih}/resume", post(actions::clear_resume))
        .route("/torrents/{ih}/keep", post(actions::keep))
        .route(
            "/torrents/{ih}/prebuffer",
            get(actions::prebuffer)
                .post(actions::retry_prebuffer)
                .delete(actions::stop_prebuffer),
        )
        .route("/assets/{name}", get(asset));
    #[cfg(not(target_os = "android"))]
    let routes = if state.has_hls() {
        routes.merge(hls::routes())
    } else {
        routes
    };
    let routes = routes.with_state(state.clone());
    Ok(router
        .merge(
            Router::new()
                .nest("/ui", routes)
                .route_layer(middleware::from_fn_with_state(state, browser_access)),
        )
        .layer(axum::Extension(playback_hosts)))
}

/// The session-signing key: the stored one, else a new one that is stored for
/// the next start. Without a store (or if it fails) the key is `given`, else
/// a new one, and lasts this process.
async fn session_secret(
    store: Option<Arc<dyn MetaStore>>,
    given: Option<[u8; 32]>,
) -> std::io::Result<[u8; 32]> {
    let fresh = || {
        given
            .or_else(crate::random_secret)
            .ok_or_else(|| std::io::Error::other("cannot generate session key"))
    };
    let Some(store) = store else {
        return fresh();
    };
    let saved = tokio::task::spawn_blocking(move || {
        if let Some(saved) = store.get_value(SESSION_KEY).map_err(|e| e.0)?
            && let Ok(secret) = <[u8; 32]>::try_from(saved.as_slice())
        {
            return Ok(secret);
        }
        let secret = crate::random_secret().ok_or("no random source")?;
        store.put_value(SESSION_KEY, &secret).map_err(|e| e.0)?;
        Ok::<_, String>(secret)
    })
    .await
    .map_err(|e| e.to_string())
    .flatten();
    saved.or_else(|error| {
        tracing::warn!(%error, "web console sessions will not survive a restart");
        fresh()
    })
}

async fn browser_access(State(ui): State<Ui>, mut req: Request, next: Next) -> Response {
    // Over TLS (the HTTPS listener, WEB-6) a console with a token admits other
    // devices as the API does; over plain HTTP only with LAN control.
    let secure = req
        .extensions()
        .get::<crate::playlist::Scheme>()
        .is_some_and(|scheme| scheme.0 == "https");
    let remote = ui.lan || (secure && ui.session_key.is_some());
    let loopback = req
        .extensions()
        .get::<LoopbackPeer>()
        .is_some_and(|peer| peer.0);
    if !remote && !loopback {
        return StatusCode::FORBIDDEN.into_response();
    }
    let Some(host) = browser_host(req.headers(), remote, secure, ui.local_name.as_deref()) else {
        return StatusCode::FORBIDDEN.into_response();
    };
    let origin = format!("{}://{host}", if secure { "https" } else { "http" });
    let link_origin = match ui.http_port {
        Some(port) if secure => format!("http://{}:{port}", host.host()),
        _ => origin.clone(),
    };
    if req.method() != Method::GET
        && req.method() != Method::HEAD
        && req
            .headers()
            .get(header::ORIGIN)
            .and_then(|value| value.to_str().ok())
            != Some(&origin)
    {
        return StatusCode::FORBIDDEN.into_response();
    }
    let mut expiry = ui
        .session_key
        .as_ref()
        .and_then(|key| session_expiry(req.headers(), key, host.as_str(), secure));
    let signed_in = ui.session_key.is_none() || expiry.is_some();
    let path = req.uri().path();
    if !signed_in
        && path != "/ui"
        && path != "/ui/"
        && path != "/ui/session"
        && path != "/ui/pair"
        && path != "/ui/lang"
        && !path.starts_with("/ui/assets/")
    {
        // A Datastar fetch would follow a redirect and patch the sign-in page
        // into this one, so it gets an event that navigates there instead.
        return if req.headers().contains_key("datastar-request") {
            sign_in_again()
        } else {
            Redirect::to("/ui").into_response()
        };
    }
    // Sliding sessions: a request renews a session about once a day, so the
    // console signs out only after about 90 days unused.
    let renewal = match (&ui.session_key, expiry, super::auth::unix_seconds()) {
        (Some(key), Some(current), Some(now))
            if current < now + RENEW_BELOW_SECONDS && path != "/ui/sign-out" =>
        {
            expiry = Some(now + SESSION_SECONDS);
            Some(session_cookie(
                key,
                host.as_str(),
                now + SESSION_SECONDS,
                secure,
            ))
        }
        _ => None,
    };
    let hls_player = ui.has_hls() && path.starts_with("/ui/torrents/") && path.ends_with("/watch");
    req.extensions_mut().insert(BrowserSession {
        loopback,
        expiry,
        host: host.as_str().to_owned(),
        secure,
        link_origin,
    });
    let lang = crate::i18n::Lang::of(req.headers());
    let mut response = crate::i18n::localize_page(lang, next.run(req).await).await;
    let headers = response.headers_mut();
    if let Some(cookie) = renewal.and_then(|cookie| HeaderValue::from_str(&cookie).ok()) {
        headers.append(header::SET_COOKIE, cookie);
    }
    let csp = if hls_player {
        "default-src 'none'; script-src 'self' 'unsafe-eval'; style-src 'self'; img-src http: https: data:; media-src 'self' blob:; connect-src 'self'; base-uri 'none'; form-action 'self'; frame-ancestors 'none'"
    } else {
        "default-src 'none'; script-src 'self' 'unsafe-eval'; style-src 'self'; img-src http: https: data:; media-src 'self'; connect-src 'self'; base-uri 'none'; form-action 'self'; frame-ancestors 'none'"
    };
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(csp),
    );
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("same-origin"),
    );
    response
}

/// What a Datastar request without a valid session gets: an event that opens
/// the sign-in page. It runs as a Datastar expression, which the page's script
/// policy allows, where an inline script would be blocked.
fn sign_in_again() -> Response {
    let redirect = PatchElements::new(SIGN_IN_AGAIN)
        .selector("body")
        .mode(ElementPatchMode::Append)
        .write_as_axum_sse_event();
    (
        [(header::CACHE_CONTROL, "no-store")],
        Sse::new(stream::iter([Ok::<_, std::convert::Infallible>(redirect)])),
    )
        .into_response()
}

const SIGN_IN_AGAIN: &str = r#"<div hidden data-init="window.location.assign('/ui')"></div>"#;

#[derive(Deserialize)]
struct LanguageChoice {
    lang: Option<String>,
}

/// The cookie wins over Accept-Language. Keep the original toggle for old pages.
async fn switch_language(
    headers: HeaderMap,
    axum::extract::Query(choice): axum::extract::Query<LanguageChoice>,
) -> Response {
    use crate::i18n::{LANG_COOKIE, Lang};
    let next = match choice.lang {
        Some(code) => match Lang::from_tag(&code) {
            Some(lang) => lang,
            None => return StatusCode::BAD_REQUEST.into_response(),
        },
        None if Lang::of(&headers) == Lang::En => Lang::Ru,
        None => Lang::En,
    };
    let back = headers
        .get(header::REFERER)
        .and_then(|value| value.to_str().ok())
        .and_then(|referer| url::Url::parse(referer).ok())
        .filter(|url| url.path().starts_with("/ui") && url.path() != "/ui/lang")
        .map_or_else(
            || "/ui".to_owned(),
            |url| match url.query() {
                Some(query) => format!("{}?{query}", url.path()),
                None => url.path().to_owned(),
            },
        );
    let mut response = Redirect::to(&back).into_response();
    if let Ok(cookie) = HeaderValue::from_str(&format!(
        "{LANG_COOKIE}={}; Path=/ui; Max-Age=31536000; SameSite=Lax",
        next.code()
    )) {
        response.headers_mut().insert(header::SET_COOKIE, cookie);
    }
    response
}

/// The session cookie's name: a separate one over TLS (`secure`).
fn cookie_name(secure: bool) -> &'static str {
    if secure {
        SECURE_SESSION_COOKIE
    } else {
        SESSION_COOKIE
    }
}

/// A signed session cookie for `host` that expires at `expiry` (Unix
/// seconds); over TLS (`secure`) under its own name and sent only over TLS.
fn session_cookie(key: &hmac::Key, host: &str, expiry: u64, secure: bool) -> String {
    let signature = hmac::sign(key, format!("{host}:{expiry}").as_bytes());
    format!(
        "{}={expiry}.{}; Path=/ui; HttpOnly; SameSite=Strict; Max-Age={SESSION_SECONDS}{}",
        cookie_name(secure),
        hex::encode(signature.as_ref()),
        if secure { "; Secure" } else { "" }
    )
}

/// The `Host` a browser used, when the console answers it: loopback names;
/// with `lan`, IP literals and this machine's own `.local` name too. Other
/// names could be an attacker's, rebound to this machine (DNS rebinding),
/// except over TLS (`tls`), where the browser has checked the certificate
/// against the name, so a DNS name with a real `--tls-cert` works.
fn browser_host(
    headers: &HeaderMap,
    lan: bool,
    tls: bool,
    local_name: Option<&str>,
) -> Option<Authority> {
    let host: Authority = headers.get(header::HOST)?.to_str().ok()?.parse().ok()?;
    let name = host.host();
    (matches!(name, "127.0.0.1" | "localhost" | "[::1]")
        || lan && tls
        || lan
            && (name
                .trim_start_matches('[')
                .trim_end_matches(']')
                .parse::<std::net::IpAddr>()
                .is_ok()
                || local_name.is_some_and(|own| {
                    name.strip_suffix('.')
                        .unwrap_or(name)
                        .eq_ignore_ascii_case(own)
                })))
    .then_some(host)
}

fn session_expiry(headers: &HeaderMap, key: &hmac::Key, host: &str, secure: bool) -> Option<u64> {
    let name = cookie_name(secure);
    let cookie = headers
        .get(header::COOKIE)?
        .to_str()
        .ok()?
        .split(';')
        .filter_map(|field| field.trim().split_once('='))
        .find_map(|(field, value)| (field == name).then_some(value))?;
    let (expiry, tag) = cookie.split_once('.')?;
    let expiry = expiry.parse().ok()?;
    if super::auth::unix_seconds()? >= expiry {
        return None;
    }
    let mut bytes = [0; 32];
    hex::decode_to_slice(tag, &mut bytes).ok()?;
    hmac::verify(key, format!("{host}:{expiry}").as_bytes(), &bytes).ok()?;
    Some(expiry)
}

#[derive(Deserialize)]
struct Login {
    token: String,
}

async fn login(
    State(ui): State<Ui>,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    Extension(session): Extension<BrowserSession>,
    Form(login): Form<Login>,
) -> Response {
    let Some(key) = ui.session_key else {
        return StatusCode::NOT_FOUND.into_response();
    };
    // Per client, so one device guessing (or mistyping) does not lock out others.
    let client = LoginThrottle::client(peer.map(|Extension(ConnectInfo(addr))| addr));
    // Shared with remote `/metrics` when the authenticator offers one.
    let throttle = ui.auth.guess_throttle().unwrap_or(&ui.login_throttle);
    if !throttle.try_begin(client, Instant::now()) {
        return (
            StatusCode::TOO_MANY_REQUESTS,
            [
                (header::RETRY_AFTER, "1"),
                (header::CACHE_CONTROL, "no-store"),
            ],
            Html(views::login(
                Some(views::SignInError::Busy),
                ui.pairing.is_some(),
            )),
        )
            .into_response();
    };
    let allow = |token: &str| {
        HeaderValue::from_str(token).is_ok_and(|credential| {
            let mut request = axum::http::Request::new(());
            request.headers_mut().insert("x-seedpipe-token", credential);
            ui.auth.allow(&request.into_parts().0)
        })
    };
    // Phones often type short tokens such as ABCD-1234 in lowercase.
    let token = login.token.trim();
    let upper = token.to_ascii_uppercase();
    let accepted = allow(token) || (upper != token && allow(&upper));
    if !accepted {
        // Answer when this client may try again, so a person retyping is not refused.
        tokio::time::sleep(FAILED_LOGIN_DELAY).await;
        return failed_login(views::SignInError::Token, ui.pairing.is_some());
    }
    throttle.succeeded(client);
    let Some(now) = super::auth::unix_seconds() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let cookie = session_cookie(&key, &session.host, now + SESSION_SECONDS, session.secure);
    ([(header::SET_COOKIE, cookie)], Redirect::to("/ui")).into_response()
}

fn failed_login(error: views::SignInError, pairing: bool) -> Response {
    (
        StatusCode::UNAUTHORIZED,
        [(header::CACHE_CONTROL, "no-store")],
        Html(views::login(Some(error), pairing)),
    )
        .into_response()
}

#[derive(Deserialize)]
struct Pair {
    code: String,
}

/// Sign a browser in with a one-time pairing code instead of the token.
async fn pair(
    State(ui): State<Ui>,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    Extension(session): Extension<BrowserSession>,
    Form(form): Form<Pair>,
) -> Response {
    let (Some(key), Some(pairing)) = (ui.session_key, ui.pairing) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    match pairing.redeem(peer.map(|Extension(ConnectInfo(addr))| addr), &form.code) {
        Redeemed::Accepted => {}
        Redeemed::Rejected => {
            // Answer when this client may try again, as a token sign-in does.
            tokio::time::sleep(FAILED_LOGIN_DELAY).await;
            return failed_login(views::SignInError::Code, true);
        }
        Redeemed::Throttled => {
            return (
                StatusCode::TOO_MANY_REQUESTS,
                [
                    (header::RETRY_AFTER, "1"),
                    (header::CACHE_CONTROL, "no-store"),
                ],
                Html(views::login(Some(views::SignInError::Busy), true)),
            )
                .into_response();
        }
    }
    let Some(now) = super::auth::unix_seconds() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let cookie = session_cookie(&key, &session.host, now + SESSION_SECONDS, session.secure);
    ([(header::SET_COOKIE, cookie)], Redirect::to("/ui")).into_response()
}

async fn logout(Extension(session): Extension<BrowserSession>) -> impl IntoResponse {
    let cookie = format!(
        "{}=; Path=/ui; HttpOnly; SameSite=Strict; Max-Age=0{}",
        cookie_name(session.secure),
        if session.secure { "; Secure" } else { "" }
    );
    ([(header::SET_COOKIE, cookie)], Redirect::to("/ui"))
}

/// What starts the library page's update stream, in the order of the page's
/// `sort` signal (Datastar sends it in the `datastar` query parameter). The URL
/// never changes, so starting one ends the one before: Datastar cancels an
/// earlier request to the same method and URL by itself.
pub(super) const EVENTS: &str = "@get('/ui/events')";

/// `sort=` in the query of the library page.
fn sort_of(query: Option<&str>) -> views::Sort {
    let sort = query.and_then(|query| {
        url::form_urlencoded::parse(query.as_bytes())
            .find(|(name, _)| name == "sort")
            .map(|(_, value)| value.into_owned())
    });
    views::Sort::parse(sort.as_deref())
}

/// The `sort` signal in the `datastar` query parameter of the update stream.
fn sort_signal(query: Option<&str>) -> views::Sort {
    let signals = query.and_then(|query| {
        url::form_urlencoded::parse(query.as_bytes())
            .find(|(name, _)| name == "datastar")
            .and_then(|(_, value)| serde_json::from_str::<serde_json::Value>(&value).ok())
    });
    views::Sort::parse(
        signals
            .as_ref()
            .and_then(|signals| signals.get("sort"))
            .and_then(serde_json::Value::as_str),
    )
}

async fn page(
    State(ui): State<Ui>,
    Extension(session): Extension<BrowserSession>,
    axum::extract::RawQuery(query): axum::extract::RawQuery,
) -> impl IntoResponse {
    let sort = sort_of(query.as_deref());
    let body = if ui.session_key.is_some() && session.expiry.is_none() {
        views::login(None, ui.pairing.is_some())
    } else {
        // Rendered afresh: the sampler idles while nobody watches, so its last
        // snapshot can be far behind.
        let library = views::library(&ui.engine, &ui.adding);
        let playback = views::playback(&ui.engine).await;
        let notice = views::update_notice(
            ui.update
                .as_ref()
                .and_then(|check| check.available())
                .as_ref(),
        );
        views::page(
            ui.session_key.is_some(),
            &library.html(sort),
            &playback,
            sort,
            &notice,
            &views::access_requests(ui.access.as_deref()),
        )
    };
    ([(header::CACHE_CONTROL, "no-store")], Html(body))
}

async fn events(
    State(ui): State<Ui>,
    Extension(session): Extension<BrowserSession>,
    axum::extract::RawQuery(query): axum::extract::RawQuery,
) -> Response {
    let sort = sort_signal(query.as_deref());
    let Ok(permit) = ui.viewers.clone().try_acquire_owned() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            [(header::RETRY_AFTER, "5")],
        )
            .into_response();
    };
    // Every new stream (a fresh page, a reconnect or another sort) starts with
    // the full state. While the sampler idles its snapshot may be stale: then
    // wait for its next sample, which it sends even if nothing changed, instead
    // of sending old cards. Not "the only viewer": a stream that replaces the
    // page's last one (another sort) would wait for a change that may not come.
    // Seen first, so that a sample sent after the check is not missed.
    let mut snapshots = ui.snapshots.clone();
    snapshots.mark_unchanged();
    let idle = !ui.sampling.load(Ordering::Acquire);
    // The page shows a notice when updates stop; a working stream clears it.
    let live = stream::once(async {
        Ok::<_, std::convert::Infallible>(
            PatchSignals::new(r#"{"_liveLost":false}"#).write_as_axum_sse_event(),
        )
    });
    let updates = stream::unfold(
        (snapshots, None::<Arc<views::Snapshot>>, idle),
        move |(mut rx, previous, wait_fresh)| async move {
            if previous.is_some() || wait_fresh {
                rx.changed().await.ok()?;
            }
            let current = rx.borrow_and_update().clone();
            let mut patches = Vec::with_capacity(5);
            // Only the items that changed, came or went.
            let library = match &previous {
                Some(old) if Arc::ptr_eq(&old.library, &current.library) => Some(Vec::new()),
                Some(old) => current.library.changes_since(&old.library, sort),
                None => None,
            };
            match library {
                Some(changes) => patches.extend(changes.into_iter().map(library_event)),
                None => patches
                    .push(PatchElements::new(current.library.html(sort)).write_as_axum_sse_event()),
            }
            if previous
                .as_ref()
                .is_none_or(|old| old.library_revision != current.library_revision)
            {
                // Recheck active filters if a card's search text or category changed.
                let signal = format!(r#"{{"_libraryRevision":{}}}"#, current.library_revision);
                patches.push(PatchSignals::new(signal).write_as_axum_sse_event());
            }
            if previous
                .as_ref()
                .is_none_or(|old| old.playback != current.playback)
            {
                patches.push(PatchElements::new(&current.playback).write_as_axum_sse_event());
            }
            if previous
                .as_ref()
                .is_none_or(|old| old.access != current.access)
            {
                patches.push(PatchElements::new(&current.access).write_as_axum_sse_event());
            }
            // A subscriber can skip updates that change away and back before it polls.
            Some((
                stream::iter(patches.into_iter().map(Ok::<_, std::convert::Infallible>)),
                (rx, Some(current), false),
            ))
        },
    )
    .flatten();
    // One long request renews nothing, so a page that only watches would be
    // signed out when its session ends. Past half the session's life the stream
    // ends and asks the page to reconnect; that request renews the cookie (or,
    // if the session has ended meanwhile, leads to sign-in).
    let renewed = Arc::new(AtomicBool::new(false));
    let renew_at = {
        let renewed = renewed.clone();
        async move {
            let Some(expires) = session.expiry else {
                return std::future::pending().await;
            };
            let at = renewal_due(expires);
            let now = super::auth::unix_seconds().unwrap_or(at);
            tokio::time::sleep(Duration::from_secs(at.saturating_sub(now))).await;
            renewed.store(true, Ordering::Release);
        }
    };
    // Only when the timer ended the stream: updates that end for another
    // reason (the console shutting down) must not start a reconnect loop.
    let reconnect = stream::once(async move { renewed.load(Ordering::Acquire) })
        .flat_map(|due| stream::iter(due.then(reconnect_events).into_iter().flatten()));
    let events = live
        .chain(updates.take_until(renew_at))
        .chain(reconnect)
        .map(move |event| {
            let _permit = &permit;
            event
        });
    (
        [("cache-control", "no-store"), ("x-accel-buffering", "no")],
        Sse::new(events).keep_alive(KeepAlive::default()),
    )
        .into_response()
}

/// The event that applies `patch` to a viewer's library.
fn library_event(patch: views::Patch) -> axum::response::sse::Event {
    match patch {
        views::Patch::Morph(html) => PatchElements::new(html),
        views::Patch::Remove(selector) => PatchElements::new_remove(selector),
        views::Patch::After(selector, html) => PatchElements::new(html)
            .selector(selector)
            .mode(ElementPatchMode::After),
        views::Patch::Prepend(html) => PatchElements::new(html)
            .selector("#library-list")
            .mode(ElementPatchMode::Prepend),
    }
    .write_as_axum_sse_event()
}

/// When a stream opened with a session that `expires` should end, so that its
/// reconnect lands where a request renews the session.
fn renewal_due(expires: u64) -> u64 {
    expires.saturating_sub(RENEW_BELOW_SECONDS) + 1
}

/// Events that add a new reconnect element, so its `data-init` surely runs (a
/// morph into an identical element would not), then drop the old ones so they
/// do not pile up. Added first: removing the element that owns this stream
/// must not cost the reconnect.
fn reconnect_events() -> [Result<axum::response::sse::Event, std::convert::Infallible>; 2] {
    static SEQUENCE: AtomicU64 = AtomicU64::new(0);
    let n = SEQUENCE.fetch_add(1, Ordering::Relaxed);
    [
        Ok(PatchElements::new(format!(
            r#"<div id="events-{n}" hidden data-events-reconnect data-init="{EVENTS}"></div>"#
        ))
        .selector("body")
        .mode(ElementPatchMode::Append)
        .write_as_axum_sse_event()),
        Ok(
            PatchElements::new_remove(format!("[data-events-reconnect]:not(#events-{n})"))
                .write_as_axum_sse_event(),
        ),
    ]
}

/// The console's static files, gzipped at build time.
const ASSETS: &[(&str, &crate::precompressed::Precompressed)] = {
    #[cfg(not(target_os = "android"))]
    use crate::precompressed::HLS_MIN_JS;
    use crate::precompressed::{
        APP_CSS, CONSOLE_JS, DATASTAR_JS, ICON_SVG, LOGIN_JS, PLAYER_CSS, PLAYER_JS, POSTERS_JS,
    };
    &[
        ("app.css", &APP_CSS),
        ("console.js", &CONSOLE_JS),
        ("datastar.js", &DATASTAR_JS),
        ("login.js", &LOGIN_JS),
        #[cfg(not(target_os = "android"))]
        ("hls.min.js", &HLS_MIN_JS),
        ("player.js", &PLAYER_JS),
        ("posters.js", &POSTERS_JS),
        ("player.css", &PLAYER_CSS),
        ("seedpipe-icon.svg", &ICON_SVG),
    ]
};

/// `/ui/assets/{name}`: the page's URLs carry `?v=` the asset's tag (see
/// [`asset_url`]), so a matching request may be cached for good; any other
/// is revalidated by ETag.
async fn asset(
    axum::extract::Path(name): axum::extract::Path<String>,
    axum::extract::RawQuery(query): axum::extract::RawQuery,
    method: Method,
    headers: HeaderMap,
) -> Response {
    let Some((_, asset)) = ASSETS.iter().find(|(file, _)| *file == name) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let versioned = query
        .as_deref()
        .and_then(|query| query.strip_prefix("v="))
        .is_some_and(|version| version == asset.tag);
    asset.respond(&method, &headers, versioned, "no-cache")
}

/// The versioned URL of the asset `name` (`/ui/assets/app.css?v=…`).
pub(super) fn asset_url(name: &str) -> String {
    let tag = ASSETS
        .iter()
        .find(|(file, _)| *file == name)
        .map_or("", |(_, asset)| asset.tag);
    format!("/ui/assets/{name}?v={tag}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::LOGIN_CLIENTS;

    fn host(value: &str, lan: bool) -> bool {
        let mut headers = HeaderMap::new();
        headers.insert(header::HOST, HeaderValue::from_str(value).unwrap());
        browser_host(&headers, lan, false, None).is_some()
    }

    fn named_host(value: &str, local_name: &str) -> bool {
        let mut headers = HeaderMap::new();
        headers.insert(header::HOST, HeaderValue::from_str(value).unwrap());
        browser_host(&headers, true, false, Some(local_name)).is_some()
    }

    async fn sign_in(app: &Router, token: &str) -> StatusCode {
        sign_in_from(app, token, None).await
    }

    async fn sign_in_from(app: &Router, token: &str, peer: Option<&str>) -> StatusCode {
        use tower::ServiceExt;
        let mut request = axum::http::Request::builder()
            .method(Method::POST)
            .uri("/ui/session")
            .header(header::HOST, "192.168.0.9:7373")
            .header(header::ORIGIN, "http://192.168.0.9:7373")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(axum::body::Body::from(format!("token={token}")))
            .unwrap_or_default();
        if let Some(peer) = peer.and_then(|peer| peer.parse::<SocketAddr>().ok()) {
            request.extensions_mut().insert(ConnectInfo(peer));
        }
        match app.clone().oneshot(request).await {
            Ok(response) => response.status(),
            Err(never) => match never {},
        }
    }

    /// A LAN browser signs in with a one-time pairing code: the sign-in page
    /// offers the field, the code works once, and only from an allowed Host.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn pairing_code_signs_a_browser_in_once() {
        use tower::ServiceExt;
        let engine = Engine::start(seedpipe_engine::EngineConfig::default()).await;
        let auth: Arc<dyn Authenticator> = Arc::new(crate::TokenAuth::new("AURJ-78DD"));
        let pairing = Arc::new(crate::Pairing::new("AURJ-78DD"));
        let options = WebUiOptions {
            token_required: true,
            lan: true,
            pairing: Some(pairing.clone()),
            ..WebUiOptions::default()
        };
        let app = with_web_ui(Router::new(), engine.clone(), auth, options)
            .await
            .unwrap_or_default()
            .layer(Extension(LoopbackPeer(false)));
        let send = |request: axum::http::Request<axum::body::Body>| {
            let app = app.clone();
            async move {
                match app.oneshot(request).await {
                    Ok(response) => response,
                    Err(never) => match never {},
                }
            }
        };
        let get = axum::http::Request::builder()
            .uri("/ui")
            .header(header::HOST, "192.168.0.9:7373")
            .body(axum::body::Body::empty())
            .unwrap_or_default();
        let page = send(get).await;
        let page = axum::body::to_bytes(page.into_body(), usize::MAX)
            .await
            .unwrap_or_default();
        assert!(String::from_utf8_lossy(&page).contains(r#"action="/ui/pair""#));
        let pair = |code: &str, host: &str, peer: &str| {
            let mut request = axum::http::Request::builder()
                .method(Method::POST)
                .uri("/ui/pair")
                .header(header::HOST, host)
                .header(header::ORIGIN, format!("http://{host}"))
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(axum::body::Body::from(format!("code={code}")))
                .unwrap_or_default();
            if let Ok(peer) = peer.parse::<SocketAddr>() {
                request.extensions_mut().insert(ConnectInfo(peer));
            }
            send(request)
        };
        let code = pairing.issue().map(|c| c.code).unwrap_or_default();
        // A rebinding attacker's name never reaches the code.
        let named = pair(&code, "evil.example:7373", "192.168.0.20:1").await;
        assert_eq!(named.status(), StatusCode::FORBIDDEN);
        let paired = pair(&code.to_lowercase(), "192.168.0.9:7373", "192.168.0.20:1").await;
        assert_eq!(paired.status(), StatusCode::SEE_OTHER);
        let cookie = paired
            .headers()
            .get(header::SET_COOKIE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default();
        assert!(cookie.starts_with("seedpipe_ui="), "{cookie}");
        let again = pair(&code, "192.168.0.9:7373", "192.168.0.21:1").await;
        assert_eq!(again.status(), StatusCode::UNAUTHORIZED, "used up");
        engine.shutdown().await;
    }

    /// Without a store, a console rebuilt with the same `session_secret` (an
    /// engine restart in `serve`) keeps the sign-ins of the one before.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_given_session_secret_keeps_sign_ins_across_rebuilds() {
        use tower::ServiceExt;
        let engine = Engine::start(seedpipe_engine::EngineConfig::default()).await;
        let secret = crate::random_secret();
        let console = |secret: Option<[u8; 32]>, pairing: Option<Arc<crate::Pairing>>| {
            let engine = engine.clone();
            async move {
                let auth: Arc<dyn Authenticator> = Arc::new(crate::TokenAuth::new("AURJ-78DD"));
                let options = WebUiOptions {
                    token_required: true,
                    lan: true,
                    pairing,
                    session_secret: secret,
                    ..WebUiOptions::default()
                };
                with_web_ui(Router::new(), engine, auth, options)
                    .await
                    .unwrap_or_default()
                    .layer(Extension(LoopbackPeer(false)))
            }
        };
        let send = |app: Router, request: axum::http::Request<axum::body::Body>| async move {
            match app.oneshot(request).await {
                Ok(response) => response,
                Err(never) => match never {},
            }
        };
        let pairing = Arc::new(crate::Pairing::new("AURJ-78DD"));
        let code = pairing.issue().map(|c| c.code).unwrap_or_default();
        let mut request = axum::http::Request::builder()
            .method(Method::POST)
            .uri("/ui/pair")
            .header(header::HOST, "192.168.0.9:7373")
            .header(header::ORIGIN, "http://192.168.0.9:7373")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(axum::body::Body::from(format!("code={code}")))
            .unwrap_or_default();
        request
            .extensions_mut()
            .insert(ConnectInfo("192.168.0.20:1".parse::<SocketAddr>().unwrap()));
        let paired = send(console(secret, Some(pairing)).await, request).await;
        assert_eq!(paired.status(), StatusCode::SEE_OTHER);
        let cookie = paired
            .headers()
            .get(header::SET_COOKIE)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.split(';').next())
            .unwrap_or_default()
            .to_owned();
        let signed_in = |app: Router| {
            let cookie = cookie.clone();
            async move {
                let request = axum::http::Request::builder()
                    .uri("/ui")
                    .header(header::HOST, "192.168.0.9:7373")
                    .header(header::COOKIE, cookie)
                    .body(axum::body::Body::empty())
                    .unwrap_or_default();
                let page = send(app, request).await;
                let page = axum::body::to_bytes(page.into_body(), usize::MAX)
                    .await
                    .unwrap_or_default();
                !String::from_utf8_lossy(&page).contains(r#"action="/ui/session""#)
            }
        };
        assert!(signed_in(console(secret, None).await).await);
        assert!(!signed_in(console(None, None).await).await);
        engine.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn lan_sign_in_is_case_insensitive_and_throttled() {
        let engine = Engine::start(seedpipe_engine::EngineConfig::default()).await;
        let auth: Arc<dyn Authenticator> = Arc::new(crate::TokenAuth::new("AURJ-78DD"));
        let options = WebUiOptions {
            token_required: true,
            playback_origin: None,
            store: None,
            lan: true,
            ..WebUiOptions::default()
        };
        let app = with_web_ui(Router::new(), engine.clone(), auth, options)
            .await
            .unwrap_or_default()
            .layer(Extension(LoopbackPeer(false)));
        assert_eq!(sign_in(&app, "aurj-78dd").await, StatusCode::SEE_OTHER);
        assert_eq!(sign_in(&app, " AURJ-78DD ").await, StatusCode::SEE_OTHER);
        // A rejected attempt holds its client back; another from it arriving
        // meanwhile is refused at once instead of queueing.
        let (first, second) = tokio::join!(sign_in(&app, "WRNG-0000"), async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            sign_in(&app, "AURJ-78DD").await
        });
        assert_eq!(first, StatusCode::UNAUTHORIZED);
        assert_eq!(second, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(sign_in(&app, "AURJ-78DD").await, StatusCode::SEE_OTHER);
        // Other devices are not: one guessing does not lock out the real user.
        let guesser = Some("192.168.0.66:50000");
        let (first, same, other) = tokio::join!(
            sign_in_from(&app, "WRNG-0000", guesser),
            async {
                tokio::time::sleep(Duration::from_millis(100)).await;
                sign_in_from(&app, "WRNG-0001", Some("192.168.0.66:50001")).await
            },
            async {
                tokio::time::sleep(Duration::from_millis(100)).await;
                sign_in_from(&app, "aurj-78dd", Some("192.168.0.20:40000")).await
            }
        );
        assert_eq!(first, StatusCode::UNAUTHORIZED);
        assert_eq!(same, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(other, StatusCode::SEE_OTHER);
        engine.shutdown().await;
    }

    #[test]
    fn login_throttle_is_per_client_and_bounded() {
        let throttle = LoginThrottle::default();
        let now = Instant::now();
        let ip = |text: &str| LoginThrottle::client(text.parse().ok());
        assert!(throttle.try_begin(ip("10.0.0.1:1"), now));
        assert!(!throttle.try_begin(ip("10.0.0.1:2"), now));
        assert!(throttle.try_begin(ip("10.0.0.2:1"), now));
        // One IPv6 host can pick any address in its /64.
        assert!(throttle.try_begin(ip("[fd00::1]:1"), now));
        assert!(!throttle.try_begin(ip("[fd00::2]:1"), now));
        assert!(throttle.try_begin(ip("[fd00:0:0:1::1]:1"), now));
        // An IPv4-mapped peer is the IPv4 client.
        assert!(!throttle.try_begin(ip("[::ffff:10.0.0.1]:1"), now));
        // A success frees its client; time frees everyone.
        throttle.succeeded(ip("10.0.0.2:1"));
        assert!(throttle.try_begin(ip("10.0.0.2:1"), now));
        let later = now + FAILED_LOGIN_DELAY;
        assert!(throttle.try_begin(ip("10.0.0.1:1"), later));
        // Once the map is full, new clients share one attempt per delay.
        // 10.0.0.1 holds one slot, so LOGIN_CLIENTS - 1 more fill the map
        // exactly without taking the shared attempt.
        for n in 0..LOGIN_CLIENTS - 1 {
            let _ = throttle.try_begin(ip(&format!("10.1.{}.{}:1", n / 250, n % 250)), later);
        }
        assert!(
            throttle.try_begin(ip("10.9.9.8:1"), later),
            "the shared attempt"
        );
        assert!(!throttle.try_begin(ip("10.9.9.9:1"), later));
        assert!(throttle.try_begin(ip("10.9.9.9:1"), later + FAILED_LOGIN_DELAY));
    }

    #[test]
    fn restart_is_claimed_once_per_cooldown() {
        let restarted_at = AtomicU64::new(0);
        let now = 1_000_000;
        assert!(claim_restart(&restarted_at, now));
        assert!(
            !claim_restart(&restarted_at, now),
            "a double click restarts once"
        );
        assert!(!claim_restart(
            &restarted_at,
            now + RESTART_COOLDOWN_SECS - 1
        ));
        assert!(claim_restart(&restarted_at, now + RESTART_COOLDOWN_SECS));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn update_streams_end_when_renewal_is_due_and_reconnect() {
        let engine = Engine::start(seedpipe_engine::EngineConfig::default()).await;
        let store = Arc::new(seedpipe_engine::MemStore::default());
        let app = console(&engine, &store).await;
        let secret = store
            .get_value(SESSION_KEY)
            .ok()
            .flatten()
            .unwrap_or_default();
        let binding = crate::TokenAuth::new("AURJ-78DD")
            .session_binding()
            .unwrap_or_default();
        let derived = hmac::sign(&hmac::Key::new(hmac::HMAC_SHA256, &secret), &binding);
        let key = hmac::Key::new(hmac::HMAC_SHA256, derived.as_ref());
        let now = crate::auth::unix_seconds().unwrap_or_default();
        // Just too fresh for this request to renew it, so the stream reaches
        // the renewal two seconds from now.
        let expiry = now + RENEW_BELOW_SECONDS + 1;
        assert_eq!(renewal_due(expiry), now + 2);
        let cookie = session_cookie(&key, "192.168.0.9:7373", expiry, false);
        let cookie = cookie.split(';').next().unwrap_or_default().to_owned();
        let stream = send(&app, "/ui/events", Some(&cookie), true).await;
        assert!(stream.headers().get(header::SET_COOKIE).is_none());
        let body = tokio::time::timeout(
            Duration::from_secs(10),
            axum::body::to_bytes(stream.into_body(), 1 << 20),
        )
        .await;
        let body = body.ok().and_then(Result::ok).unwrap_or_default();
        let body = String::from_utf8_lossy(&body);
        assert!(body.contains(r#""_liveLost":false"#), "{body}");
        let reconnect = body.find(&format!(r#"data-events-reconnect data-init="{EVENTS}""#));
        let cleanup = body.find("[data-events-reconnect]:not(#events-");
        assert!(reconnect.is_some() && reconnect < cleanup, "{body}");
        engine.shutdown().await;
    }

    async fn send(app: &Router, uri: &str, cookie: Option<&str>, datastar: bool) -> Response {
        use tower::ServiceExt;
        let mut request = axum::http::Request::builder()
            .uri(uri)
            .header(header::HOST, "192.168.0.9:7373");
        if let Some(cookie) = cookie {
            request = request.header(header::COOKIE, cookie);
        }
        if datastar {
            request = request.header("datastar-request", "true");
        }
        let request = request.body(axum::body::Body::empty()).unwrap_or_default();
        match app.clone().oneshot(request).await {
            Ok(response) => response,
            Err(never) => match never {},
        }
    }

    async fn console(engine: &Engine, store: &Arc<seedpipe_engine::MemStore>) -> Router {
        console_with(engine, store, "AURJ-78DD").await
    }

    async fn console_with(
        engine: &Engine,
        store: &Arc<seedpipe_engine::MemStore>,
        token: &str,
    ) -> Router {
        let auth: Arc<dyn Authenticator> = Arc::new(crate::TokenAuth::new(token));
        let options = WebUiOptions {
            token_required: true,
            store: Some(store.clone()),
            lan: true,
            ..WebUiOptions::default()
        };
        with_web_ui(Router::new(), engine.clone(), auth, options)
            .await
            .unwrap_or_default()
            .layer(Extension(LoopbackPeer(false)))
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn expired_sessions_go_to_sign_in_and_survive_restarts() {
        let engine = Engine::start(seedpipe_engine::EngineConfig::default()).await;
        let store = Arc::new(seedpipe_engine::MemStore::default());
        let app = console(&engine, &store).await;

        // Pages redirect to sign-in; Datastar requests get an event that goes there.
        let page = send(&app, "/ui/settings", None, false).await;
        assert_eq!(page.status(), StatusCode::SEE_OTHER);
        assert_eq!(
            page.headers().get(header::LOCATION).map(|v| v.as_bytes()),
            Some(&b"/ui"[..])
        );
        let fetch = send(&app, "/ui/events", Some("seedpipe_ui=1.00"), true).await;
        assert_eq!(fetch.status(), StatusCode::OK);
        let body = axum::body::to_bytes(fetch.into_body(), 1 << 16)
            .await
            .unwrap_or_default();
        assert!(String::from_utf8_lossy(&body).contains("location.assign('/ui')"));

        // The signing key is stored, so a rebuilt console (an engine restart)
        // accepts the same cookie.
        let secret = store
            .get_value(SESSION_KEY)
            .ok()
            .flatten()
            .unwrap_or_default();
        assert_eq!(secret.len(), 32);
        let binding = crate::TokenAuth::new("AURJ-78DD")
            .session_binding()
            .unwrap_or_default();
        let derived = hmac::sign(&hmac::Key::new(hmac::HMAC_SHA256, &secret), &binding);
        let key = hmac::Key::new(hmac::HMAC_SHA256, derived.as_ref());
        let now = crate::auth::unix_seconds().unwrap_or_default();
        let fresh = session_cookie(&key, "192.168.0.9:7373", now + SESSION_SECONDS, false);
        let fresh = fresh.split(';').next().unwrap_or_default().to_owned();
        let restarted = console(&engine, &store).await;
        let page = send(&restarted, "/ui/settings", Some(&fresh), false).await;
        assert_eq!(page.status(), StatusCode::OK);
        // A new token ends every session, even with the same stored secret.
        let rotated = console_with(&engine, &store, "NEWT-0K3N").await;
        let signed_out = send(&rotated, "/ui/settings", Some(&fresh), false).await;
        assert_eq!(signed_out.status(), StatusCode::SEE_OTHER);
        // Fresh sessions are not re-issued; ones over a day old are.
        assert!(page.headers().get(header::SET_COOKIE).is_none());
        let old = session_cookie(
            &key,
            "192.168.0.9:7373",
            now + RENEW_BELOW_SECONDS - 1,
            false,
        );
        let old = old.split(';').next().unwrap_or_default().to_owned();
        let page = send(&restarted, "/ui/settings", Some(&old), false).await;
        assert_eq!(page.status(), StatusCode::OK);
        let renewed = page
            .headers()
            .get(header::SET_COOKIE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default();
        assert!(
            renewed.starts_with(&format!("{SESSION_COOKIE}={}.", now + SESSION_SECONDS))
                || renewed.starts_with(&format!("{SESSION_COOKIE}={}.", now + 1 + SESSION_SECONDS)),
            "{renewed}"
        );
        engine.shutdown().await;
    }

    /// On the HTTPS listener a console with a token answers other devices
    /// (as the API does there) without LAN control, checks posts against the
    /// `https://` origin and sets a `Secure` cookie under its own name, so it
    /// and the plain-HTTP console's do not replace each other (WEB-6); plain
    /// HTTP still answers only loopback without LAN control.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_console_works_over_https() {
        use tower::ServiceExt;
        let engine = Engine::start(seedpipe_engine::EngineConfig::default()).await;
        let auth: Arc<dyn Authenticator> = Arc::new(crate::TokenAuth::new("AURJ-78DD"));
        let options = WebUiOptions {
            token_required: true,
            http_port: Some(7373),
            ..WebUiOptions::default()
        };
        let console = with_web_ui(Router::new(), engine.clone(), auth, options)
            .await
            .unwrap_or_default()
            .layer(Extension(LoopbackPeer(false)));
        let https = console
            .clone()
            .layer(Extension(crate::playlist::Scheme("https")));
        let http = console.layer(Extension(crate::playlist::Scheme("http")));
        let send = |app: Router, method: Method, uri: &str, origin: Option<&str>, body: &str| {
            let mut request = axum::http::Request::builder()
                .method(method)
                .uri(uri)
                .header(header::HOST, "192.168.0.9:8443")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
            if let Some(origin) = origin {
                request = request.header(header::ORIGIN, origin);
            }
            let request = request
                .body(axum::body::Body::from(body.to_owned()))
                .unwrap_or_default();
            async move {
                match app.oneshot(request).await {
                    Ok(response) => response,
                    Err(never) => match never {},
                }
            }
        };
        assert_eq!(
            send(https.clone(), Method::GET, "/ui", None, "")
                .await
                .status(),
            StatusCode::OK
        );
        assert_eq!(
            send(http.clone(), Method::GET, "/ui", None, "")
                .await
                .status(),
            StatusCode::FORBIDDEN
        );
        let plain_origin = send(
            https.clone(),
            Method::POST,
            "/ui/session",
            Some("http://192.168.0.9:8443"),
            "token=AURJ-78DD",
        )
        .await;
        assert_eq!(plain_origin.status(), StatusCode::FORBIDDEN);
        let signed_in = send(
            https.clone(),
            Method::POST,
            "/ui/session",
            Some("https://192.168.0.9:8443"),
            "token=AURJ-78DD",
        )
        .await;
        assert_eq!(signed_in.status(), StatusCode::SEE_OTHER);
        let cookie = signed_in.headers()[header::SET_COOKIE]
            .to_str()
            .unwrap_or_default()
            .to_owned();
        assert!(
            cookie.starts_with("__Secure-seedpipe_ui=") && cookie.ends_with("; Secure"),
            "{cookie}"
        );
        let value = cookie.split(';').next().unwrap_or_default().to_owned();
        // Plain HTTP neither reads nor overwrites the HTTPS session cookie: a
        // browser signed in to both consoles on one host keeps both.
        let http_lan = with_web_ui(
            Router::new(),
            engine.clone(),
            Arc::new(crate::TokenAuth::new("AURJ-78DD")),
            WebUiOptions {
                token_required: true,
                lan: true,
                ..WebUiOptions::default()
            },
        )
        .await
        .unwrap_or_default()
        .layer(Extension(LoopbackPeer(false)))
        .layer(Extension(crate::playlist::Scheme("http")));
        let http_in = send(
            http_lan.clone(),
            Method::POST,
            "/ui/session",
            Some("http://192.168.0.9:8443"),
            "token=AURJ-78DD",
        )
        .await;
        let http_cookie = http_in.headers()[header::SET_COOKIE]
            .to_str()
            .unwrap_or_default()
            .to_owned();
        assert!(
            http_cookie.starts_with("seedpipe_ui=") && !http_cookie.contains("Secure"),
            "{http_cookie}"
        );
        let mut request = axum::http::Request::builder()
            .uri("/ui/settings")
            .header(header::HOST, "192.168.0.9:8443")
            .header(header::COOKIE, value.replacen("__Secure-", "", 1))
            .body(axum::body::Body::empty())
            .unwrap_or_default();
        request
            .extensions_mut()
            .insert(crate::playlist::Scheme("https"));
        let renamed = match https.clone().oneshot(request).await {
            Ok(response) => response,
            Err(never) => match never {},
        };
        assert_eq!(renamed.status(), StatusCode::SEE_OTHER);
        let mut request = axum::http::Request::builder()
            .method(Method::POST)
            .uri("/ui/sign-out")
            .header(header::HOST, "192.168.0.9:8443")
            .header(header::ORIGIN, "https://192.168.0.9:8443")
            .header(header::COOKIE, value.clone())
            .body(axum::body::Body::empty())
            .unwrap_or_default();
        request
            .extensions_mut()
            .insert(crate::playlist::Scheme("https"));
        let signed_out = match https.clone().oneshot(request).await {
            Ok(response) => response,
            Err(never) => match never {},
        };
        let cleared = signed_out.headers()[header::SET_COOKIE]
            .to_str()
            .unwrap_or_default();
        assert!(
            cleared.starts_with("__Secure-seedpipe_ui=;") && cleared.ends_with("; Secure"),
            "{cleared}"
        );
        let mut request = axum::http::Request::builder()
            .uri("/ui/settings")
            .header(header::HOST, "192.168.0.9:8443")
            .header(header::COOKIE, value)
            .body(axum::body::Body::empty())
            .unwrap_or_default();
        request
            .extensions_mut()
            .insert(crate::playlist::Scheme("https"));
        let page = match https.clone().oneshot(request).await {
            Ok(response) => response,
            Err(never) => match never {},
        };
        assert_eq!(page.status(), StatusCode::OK);
        // Links for other players default to the plain-HTTP listener, as
        // players often refuse the self-signed certificate.
        let body = axum::body::to_bytes(page.into_body(), 1 << 20)
            .await
            .unwrap_or_default();
        let body = String::from_utf8_lossy(&body);
        assert!(body.contains("Default: http://192.168.0.9:7373<"), "{body}");
        // Over TLS a DNS name works (the certificate vouches for it); over
        // plain HTTP it could be a rebound attacker's name.
        let named = |app: Router, scheme: &'static str| {
            let mut request = axum::http::Request::builder()
                .uri("/ui")
                .header(header::HOST, "nas.example.com:8443")
                .body(axum::body::Body::empty())
                .unwrap_or_default();
            request
                .extensions_mut()
                .insert(crate::playlist::Scheme(scheme));
            async move {
                match app.oneshot(request).await {
                    Ok(response) => response.status(),
                    Err(never) => match never {},
                }
            }
        };
        assert_eq!(named(https.clone(), "https").await, StatusCode::OK);
        assert_eq!(named(http_lan, "http").await, StatusCode::FORBIDDEN);
        engine.shutdown().await;
    }

    /// Assets are served gzipped to browsers (before sign-in too), inflated
    /// for clients without gzip, revalidated by ETag, and cached for good
    /// under the versioned URLs the pages use.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn assets_are_precompressed_and_versioned() {
        use tower::ServiceExt;
        let engine = Engine::start(seedpipe_engine::EngineConfig::default()).await;
        let store = Arc::new(seedpipe_engine::MemStore::default());
        let app = console(&engine, &store).await;
        let get = |uri: String, headers: Vec<(header::HeaderName, String)>| {
            let app = app.clone();
            async move {
                let mut request = axum::http::Request::builder()
                    .uri(uri)
                    .header(header::HOST, "192.168.0.9:7373");
                for (name, value) in headers {
                    request = request.header(name, value);
                }
                let request = request.body(axum::body::Body::empty()).unwrap_or_default();
                match app.oneshot(request).await {
                    Ok(response) => response,
                    Err(never) => match never {},
                }
            }
        };
        let login = send(&app, "/ui", None, false).await;
        let login = axum::body::to_bytes(login.into_body(), 1 << 20)
            .await
            .unwrap_or_default();
        let login = String::from_utf8_lossy(&login).into_owned();
        let css = asset_url("app.css");
        assert!(login.contains(&format!(r#"href="{css}""#)), "{login}");
        assert!(
            css.starts_with("/ui/assets/app.css?v=")
                && css.len() == "/ui/assets/app.css?v=".len() + 16
        );

        let gzip = || vec![(header::ACCEPT_ENCODING, "gzip, deflate, br".to_owned())];
        let response = get(css.clone(), gzip()).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::CONTENT_ENCODING], "gzip");
        assert_eq!(response.headers()[header::VARY], "accept-encoding");
        assert_eq!(
            response.headers()[header::CONTENT_TYPE],
            "text/css; charset=utf-8"
        );
        assert_eq!(
            response.headers()[header::CACHE_CONTROL],
            "public, max-age=31536000, immutable"
        );
        let etag = response.headers()[header::ETAG].clone();
        let body = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap_or_default();
        assert_eq!(&body[..2], [0x1f, 0x8b]);
        assert!(body.len() * 4 < include_str!("assets/app.css").len());

        // No version (or an old one): revalidated, and unchanged is a 304.
        let plain = get("/ui/assets/app.css?v=0".to_owned(), vec![]).await;
        assert_eq!(plain.headers()[header::CACHE_CONTROL], "no-cache");
        assert!(plain.headers().get(header::CONTENT_ENCODING).is_none());
        let body = axum::body::to_bytes(plain.into_body(), 1 << 20)
            .await
            .unwrap_or_default();
        assert_eq!(&body[..], include_str!("assets/app.css").as_bytes());
        let mut revalidate = gzip();
        revalidate.push((
            header::IF_NONE_MATCH,
            etag.to_str().unwrap_or_default().to_owned(),
        ));
        let unchanged = get("/ui/assets/app.css".to_owned(), revalidate).await;
        assert_eq!(unchanged.status(), StatusCode::NOT_MODIFIED);

        let script = get(asset_url("datastar.js"), gzip()).await;
        assert_eq!(
            script.headers()[header::CONTENT_TYPE],
            "text/javascript; charset=utf-8"
        );
        assert_eq!(
            get("/ui/assets/input.css".to_owned(), gzip())
                .await
                .status(),
            StatusCode::NOT_FOUND
        );
        engine.shutdown().await;
    }

    /// A signed-in cookie for [`console`]'s token, as a browser would send it.
    fn signed_in(store: &seedpipe_engine::MemStore) -> String {
        let secret = store
            .get_value(SESSION_KEY)
            .ok()
            .flatten()
            .unwrap_or_default();
        let binding = crate::TokenAuth::new("AURJ-78DD")
            .session_binding()
            .unwrap_or_default();
        let derived = hmac::sign(&hmac::Key::new(hmac::HMAC_SHA256, &secret), &binding);
        let key = hmac::Key::new(hmac::HMAC_SHA256, derived.as_ref());
        let now = crate::auth::unix_seconds().unwrap_or_default();
        let cookie = session_cookie(&key, "192.168.0.9:7373", now + SESSION_SECONDS, false);
        cookie.split(';').next().unwrap_or_default().to_owned()
    }

    async fn page_text(app: &Router, uri: &str, cookie: &str) -> String {
        let page = send(app, uri, Some(cookie), false).await;
        assert_eq!(page.status(), StatusCode::OK);
        let body = axum::body::to_bytes(page.into_body(), 1 << 20)
            .await
            .unwrap_or_default();
        String::from_utf8_lossy(&body).into_owned()
    }

    /// The API reference is the standalone `/api/docs` page (feature
    /// `api-docs`): the console links there and `/ui/api` redirects there.
    /// Without the feature neither the link nor `/ui/api` exists.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_api_reference_is_the_docs_page() {
        let store = Arc::new(seedpipe_engine::MemStore::default());
        let engine = Engine::start(seedpipe_engine::EngineConfig::default()).await;
        let app = console(&engine, &store).await;
        let cookie = signed_in(&store);
        let page = page_text(&app, "/ui/settings", &cookie).await;
        let moved = send(&app, "/ui/api", Some(&cookie), false).await;
        if cfg!(feature = "api-docs") {
            assert!(
                page.contains(r#"<li><a href="/api/docs">API reference</a></li>"#),
                "{page}"
            );
            assert_eq!(moved.status(), StatusCode::SEE_OTHER);
            assert_eq!(moved.headers()[header::LOCATION], "/api/docs");
        } else {
            assert!(!page.contains("/api/docs"), "{page}");
            assert_eq!(moved.status(), StatusCode::NOT_FOUND);
        }
        // Signed-in browsers still download the document here.
        let spec = send(&app, "/ui/api/openapi.yaml", Some(&cookie), false).await;
        assert_eq!(spec.status(), StatusCode::OK);
        assert_eq!(
            spec.headers()[header::CONTENT_TYPE],
            "application/yaml; charset=utf-8"
        );
        engine.shutdown().await;
    }

    /// Settings says when the peer port could not be bound (the engine listens
    /// on a free port instead, or runs outbound-only), and that sign-ins
    /// outlive a restart with daemon state.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn settings_show_an_unbound_peer_port_and_lasting_sign_ins() {
        let store = Arc::new(seedpipe_engine::MemStore::default());
        let engine = Engine::start(seedpipe_engine::EngineConfig::default()).await;
        let app = console(&engine, &store).await;
        let page = page_text(&app, "/ui/settings", &signed_in(&store)).await;
        assert!(!page.contains("engine-not-listening"), "the port is bound");
        assert!(!page.contains("engine-port-fallback"), "the port is bound");
        assert!(page.contains("Sign-ins survive restarts"), "{page}");
        engine.shutdown().await;

        let taken = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let port = taken.local_addr().map(|a| a.port()).unwrap_or_default();
        let engine = Engine::start(seedpipe_engine::EngineConfig {
            listen: taken.local_addr().ok(),
            dht: false,
            upnp: false,
            ..seedpipe_engine::EngineConfig::default()
        })
        .await;
        assert!(engine.listen_error().is_some());
        let fallback = engine.peer_port();
        assert!(fallback != 0 && fallback != port);
        let app = console(&engine, &store).await;
        let page = page_text(&app, "/ui/settings", &signed_in(&store)).await;
        assert!(!page.contains("engine-not-listening"), "{page}");
        assert!(page.contains("engine-port-fallback"), "{page}");
        assert!(
            page.contains(&format!("BitTorrent port {port} could not be bound")),
            "{page}"
        );
        assert!(
            page.contains(&format!("listens on port {fallback} until it restarts")),
            "{page}"
        );
        assert!(page.contains(&format!("Running: {fallback}")), "{page}");
        engine.shutdown().await;

        // TEST-NET-1 is not on this host: no port binds at all.
        let unbound = std::net::SocketAddr::from(([192, 0, 2, 1], port));
        let engine = Engine::start(seedpipe_engine::EngineConfig {
            listen: Some(unbound),
            dht: false,
            upnp: false,
            ..seedpipe_engine::EngineConfig::default()
        })
        .await;
        assert_eq!(engine.peer_port(), 0);
        let app = console(&engine, &store).await;
        let page = page_text(&app, "/ui/settings", &signed_in(&store)).await;
        assert!(page.contains("engine-not-listening"), "{page}");
        assert!(
            page.contains(&format!("BitTorrent port {port} could not be bound")),
            "{page}"
        );
        assert!(page.contains("Running: not listening"), "{page}");
        assert!(
            page.contains("announcing port 0)."),
            "no DHT to mention: {page}"
        );
        assert!(
            page.contains("Choose another port, or 0 for a free one"),
            "the port is not locked: {page}"
        );
        engine.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn copy_links_and_stop_buffering() {
        use tower::ServiceExt;
        let engine = Engine::start(seedpipe_engine::EngineConfig::default()).await;
        // A one-file torrent: 1 MiB in four 256 KiB pieces.
        let mut torrent =
            b"d4:infod6:lengthi1048576e4:name5:a.mkv12:piece lengthi262144e6:pieces80:".to_vec();
        torrent.extend_from_slice(&[7; 80]);
        torrent.extend_from_slice(b"ee");
        let meta = seedpipe_engine::Meta::from_torrent(&torrent).expect("valid torrent");
        let torrent = engine
            .add(meta, seedpipe_engine::AddOptions::default())
            .expect("added");
        let hash = torrent.info_hash().as_string();
        let auth: Arc<dyn Authenticator> = Arc::new(crate::TokenAuth::new("k"));
        let app = with_web_ui(Router::new(), engine.clone(), auth, WebUiOptions::default())
            .await
            .unwrap_or_default()
            .layer(Extension(LoopbackPeer(true)));
        let call = |method: Method, uri: String| {
            let app = app.clone();
            async move {
                let request = axum::http::Request::builder()
                    .method(method)
                    .uri(uri)
                    .header(header::HOST, "127.0.0.1:7373")
                    .header(header::ORIGIN, "http://127.0.0.1:7373")
                    .header("datastar-request", "true")
                    .body(axum::body::Body::empty())
                    .unwrap_or_default();
                let response = match app.oneshot(request).await {
                    Ok(response) => response,
                    Err(never) => match never {},
                };
                let status = response.status();
                let kind = response
                    .headers()
                    .get(header::CONTENT_TYPE)
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or_default()
                    .to_owned();
                let body = axum::body::to_bytes(response.into_body(), 1 << 16)
                    .await
                    .unwrap_or_default();
                (status, kind, String::from_utf8_lossy(&body).into_owned())
            }
        };

        // A file's stream link and the torrent's playlist, as plain text.
        let (status, kind, link) =
            call(Method::GET, format!("/ui/torrents/{hash}/link?file=0")).await;
        assert_eq!(status, StatusCode::OK);
        assert!(kind.starts_with("text/plain"), "{kind}");
        assert!(
            link.starts_with("http://127.0.0.1:7373/") && link.contains('?'),
            "{link}"
        );
        let (_, _, playlist) = call(Method::GET, format!("/ui/torrents/{hash}/link")).await;
        assert!(
            playlist.starts_with(&format!("http://127.0.0.1:7373/playlist/{hash}.m3u?")),
            "{playlist}"
        );
        let (status, _, _) = call(Method::GET, format!("/ui/torrents/{hash}/link?file=9")).await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        // Stop ends a buffering session and returns the panel without it.
        torrent
            .prebuffer(seedpipe_types::FileIdx(0), 0, 5.0)
            .expect("buffering");
        assert!(torrent.prebuffer_peek(seedpipe_types::FileIdx(0)).is_some());
        let (status, _, body) = call(
            Method::DELETE,
            format!("/ui/torrents/{hash}/prebuffer?file=0"),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(torrent.prebuffer_peek(seedpipe_types::FileIdx(0)).is_none());
        assert!(body.contains("data-streams-idle"), "{body}");
        engine.shutdown().await;
    }

    /// Remove all removes the torrents the page listed and no others; one
    /// already gone does not stop it, and a bad hash removes nothing.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn remove_all_removes_only_the_listed_torrents() {
        use tower::ServiceExt;
        let engine = Engine::start(seedpipe_engine::EngineConfig::default()).await;
        let mut hashes = Vec::new();
        for n in 1..=3_u8 {
            let mut torrent =
                b"d4:infod6:lengthi1048576e4:name5:a.mkv12:piece lengthi262144e6:pieces80:"
                    .to_vec();
            torrent.extend_from_slice(&[n; 80]);
            torrent.extend_from_slice(b"ee");
            let meta = seedpipe_engine::Meta::from_torrent(&torrent).expect("valid torrent");
            let added = engine
                .add(meta, seedpipe_engine::AddOptions::default())
                .expect("added");
            hashes.push(added.info_hash().as_string());
        }
        let auth: Arc<dyn Authenticator> = Arc::new(crate::NoAuth);
        let app = with_web_ui(Router::new(), engine.clone(), auth, WebUiOptions::default())
            .await
            .unwrap_or_default()
            .layer(Extension(LoopbackPeer(true)));
        let remove = |torrents: Vec<&str>, origin: &'static str| {
            let app = app.clone();
            let body = serde_json::json!({ "torrents": torrents }).to_string();
            async move {
                let request = axum::http::Request::builder()
                    .method(Method::POST)
                    .uri("/ui/library/remove")
                    .header(header::HOST, "127.0.0.1:7373")
                    .header(header::ORIGIN, origin)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(axum::body::Body::from(body))
                    .unwrap_or_default();
                let response = match app.oneshot(request).await {
                    Ok(response) => response,
                    Err(never) => match never {},
                };
                let status = response.status();
                let body = axum::body::to_bytes(response.into_body(), 1 << 16)
                    .await
                    .unwrap_or_default();
                (status, String::from_utf8_lossy(&body).into_owned())
            }
        };
        const HERE: &str = "http://127.0.0.1:7373";
        let (status, _) = remove(vec![&hashes[0], "nonsense"], HERE).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let (status, _) = remove(vec![&hashes[0]], "http://evil.example").await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(engine.entries().len(), 3);

        let gone = "0000000000000000000000000000000000000000";
        let (status, body) = remove(vec![&hashes[0], gone, &hashes[1]], HERE).await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("Torrents removed."), "{body}");
        assert!(body.contains(r#""_dialogOpen":false"#), "{body}");
        let left: Vec<String> = engine
            .entries()
            .iter()
            .map(|entry| entry.info_hash().as_string())
            .collect();
        assert_eq!(left, [hashes[2].clone()]);
        engine.shutdown().await;
    }

    /// Words a localized page keeps in Latin letters: names, units and commands.
    const KEPT_LATIN: [&str; 29] = [
        "seedpipe.example.net",
        "app.example.net",
        "http://",
        "seedpipe serve",
        "seedpipe pair",
        "seedpipe",
        "Seedpipe",
        "magnet:?xt=urn:btih:",
        ".torrent",
        "https://",
        "BitTorrent",
        "--token",
        "Ctrl",
        "GiB",
        "MiB",
        "KiB",
        "DHT",
        "UPnP",
        "NAT-PMP",
        "PCP",
        "VLC",
        "M3U",
        ".m3u",
        "HTTP",
        "API",
        "loopback",
        "XXXX-XXXX",
        "TCP",
        "custom",
    ];

    /// Across all catalogs only names, units and commands may stay in English. The
    /// pages are fetched in English and run through the translator, which
    /// notes what it could not translate; one page is fetched in Russian to
    /// check that the console translates what it sends.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn localized_pages_leave_no_english() {
        use futures::StreamExt;
        use tower::ServiceExt;
        let engine = Engine::start(seedpipe_engine::EngineConfig::default()).await;
        let add = |name: &str| {
            let mut torrent = format!(
                "d4:infod6:lengthi1048576e4:name{}:{name}12:piece lengthi262144e6:pieces80:",
                name.len()
            )
            .into_bytes();
            torrent.extend_from_slice(&[name.len() as u8; 80]);
            torrent.extend_from_slice(b"ee");
            let meta = seedpipe_engine::Meta::from_torrent(&torrent).expect("valid torrent");
            engine
                .add(meta, seedpipe_engine::AddOptions::default())
                .expect("added")
        };
        let mkv = add("Big Buck Bunny.mkv");
        let mp4 = add("clip.mp4");
        let (mkv_hash, mp4_hash) = (mkv.info_hash().as_string(), mp4.info_hash().as_string());
        // A temporary torrent: its marker and Keep.
        let mut once =
            b"d4:infod6:lengthi1048576e4:name8:once.mp412:piece lengthi262144e6:pieces80:".to_vec();
        once.extend_from_slice(&[9; 80]);
        once.extend_from_slice(b"ee");
        let once = seedpipe_engine::Meta::from_torrent(&once).expect("valid torrent");
        let once = engine
            .add(
                once,
                seedpipe_engine::AddOptions {
                    temporary: true,
                    ..seedpipe_engine::AddOptions::default()
                },
            )
            .expect("added")
            .info_hash()
            .as_string();
        // Two episodes: Play all and the player's next file.
        let mut show = b"d4:infod5:filesld6:lengthi1048576e4:pathl6:E1.mp4eed6:lengthi1048576e4:pathl6:E2.mp4eee4:name4:show12:piece lengthi262144e6:pieces160:".to_vec();
        show.extend_from_slice(&[3; 160]);
        show.extend_from_slice(b"ee");
        let show = seedpipe_engine::Meta::from_torrent(&show).expect("valid torrent");
        let show = engine
            .add(show, seedpipe_engine::AddOptions::default())
            .expect("added")
            .info_hash()
            .as_string();
        mkv.prebuffer(seedpipe_types::FileIdx(0), 0, 5.0)
            .expect("buffering");
        let auth: Arc<dyn Authenticator> = Arc::new(crate::TokenAuth::new("k"));
        let network = crate::NetworkAccess::new(Arc::new(seedpipe_engine::MemStore::default()));
        // A newer release is out: the library's notice and the About row say so.
        let update = crate::update::UpdateCheck::new(true);
        update.record("999.0.0");
        let options = WebUiOptions {
            update: Some(update),
            network_access: Some(Arc::downgrade(&network)),
            ..WebUiOptions::default()
        };
        let app = with_web_ui(Router::new(), engine.clone(), auth, options)
            .await
            .unwrap_or_default()
            .layer(Extension(LoopbackPeer(true)));
        let call = |method: Method, uri: String, lang: &'static str| {
            let app = app.clone();
            async move {
                let request = axum::http::Request::builder()
                    .method(method)
                    .uri(uri)
                    .header(header::HOST, "127.0.0.1:7373")
                    .header(header::ORIGIN, "http://127.0.0.1:7373")
                    .header(header::ACCEPT_LANGUAGE, lang)
                    .header("datastar-request", "true")
                    .body(axum::body::Body::empty())
                    .unwrap_or_default();
                let response = match app.oneshot(request).await {
                    Ok(response) => response,
                    Err(never) => match never {},
                };
                // Update streams do not end: take what they send at once.
                let mut body = String::new();
                let mut frames = response.into_body().into_data_stream();
                while let Ok(Some(Ok(frame))) =
                    tokio::time::timeout(Duration::from_millis(1500), frames.next()).await
                {
                    body.push_str(&String::from_utf8_lossy(&frame));
                }
                // An event's elements are its `data: elements` lines.
                if body.contains("data: elements ") {
                    body = body
                        .lines()
                        .filter_map(|line| line.strip_prefix("data: elements "))
                        .collect::<Vec<_>>()
                        .join("\n");
                }
                body
            }
        };
        let pages = [
            (Method::GET, "/ui".to_owned()),
            (Method::GET, "/ui/settings".to_owned()),
            (Method::GET, "/ui/events".to_owned()),
            (Method::GET, format!("/ui/torrents/{mkv_hash}")),
            (Method::GET, format!("/ui/torrents/{mkv_hash}/watch?file=0")),
            (Method::GET, format!("/ui/torrents/{mp4_hash}/watch?file=0")),
            (Method::GET, format!("/ui/torrents/{mkv_hash}/files")),
            (Method::GET, format!("/ui/torrents/{show}")),
            (Method::GET, format!("/ui/torrents/{show}/files")),
            (
                Method::GET,
                format!("/ui/torrents/{show}/watch?file=0&all=1"),
            ),
            (Method::GET, format!("/ui/torrents/{mkv_hash}/edit")),
            (Method::GET, format!("/ui/torrents/{mkv_hash}/remove")),
            (Method::GET, "/ui/library/remove?count=1".to_owned()),
            (Method::GET, "/ui/library/remove?count=12".to_owned()),
            (Method::GET, format!("/ui/torrents/{mkv_hash}/magnet")),
            (
                Method::GET,
                format!("/ui/torrents/{mkv_hash}/prebuffer?file=0"),
            ),
            (
                Method::POST,
                format!("/ui/torrents/{mp4_hash}/playback?file=0"),
            ),
            (Method::POST, format!("/ui/torrents/{mp4_hash}/playback")),
            (
                Method::GET,
                "/ui/torrents/0000000000000000000000000000000000000000".to_owned(),
            ),
            (Method::GET, format!("/ui/torrents/{once}")),
            (Method::POST, format!("/ui/torrents/{once}/keep")),
        ];
        let mut missed = Vec::new();
        for (method, uri) in pages {
            let html = call(method, uri.clone(), "en").await;
            assert!(html.len() > 80, "{uri}: {html}");
            for text in crate::i18n::untranslated(&html, &KEPT_LATIN) {
                missed.push(format!("{uri}: {text}"));
            }
        }
        // The sign-in page of a console with a token.
        let store = Arc::new(seedpipe_engine::MemStore::default());
        let signed = console(&engine, &store).await;
        let login = send(&signed, "/ui", None, false).await;
        let login = axum::body::to_bytes(login.into_body(), 1 << 20)
            .await
            .unwrap_or_default();
        for text in crate::i18n::untranslated(&String::from_utf8_lossy(&login), &KEPT_LATIN) {
            missed.push(format!("login: {text}"));
        }
        // An app on another device asks for access, which would open the
        // network: the question, allowing it, and an answer too late.
        let access = Arc::new(crate::AccessRequests::opening("AURJ-78DD", false, false));
        access.ask_from(std::net::IpAddr::from([192, 168, 0, 20]), "Lampa");
        let id = access.waiting()[0].id.clone();
        assert!(access.waiting()[0].opens_network);
        let auth: Arc<dyn Authenticator> = Arc::new(crate::TokenAuth::new("AURJ-78DD"));
        let options = WebUiOptions {
            token_required: true,
            store: Some(store.clone()),
            lan: true,
            access: Some(access),
            ..WebUiOptions::default()
        };
        let asked = with_web_ui(Router::new(), engine.clone(), auth, options)
            .await
            .unwrap_or_default()
            .layer(Extension(LoopbackPeer(false)));
        let cookie = signed_in(&store);
        for (method, uri) in [
            (Method::GET, "/ui".to_owned()),
            (Method::POST, format!("/ui/access/{id}/allow")),
            (Method::POST, "/ui/access/0000/deny".to_owned()),
        ] {
            let request = axum::http::Request::builder()
                .method(method)
                .uri(&uri)
                .header(header::HOST, "192.168.0.9:7373")
                .header(header::ORIGIN, "http://192.168.0.9:7373")
                .header(header::COOKIE, &cookie)
                .header("datastar-request", "true")
                .body(axum::body::Body::empty())
                .unwrap_or_default();
            let response = match asked.clone().oneshot(request).await {
                Ok(response) => response,
                Err(never) => match never {},
            };
            let body = axum::body::to_bytes(response.into_body(), 1 << 20)
                .await
                .unwrap_or_default();
            let mut html = String::from_utf8_lossy(&body).into_owned();
            if html.contains("data: elements ") {
                html = html
                    .lines()
                    .filter_map(|line| line.strip_prefix("data: elements "))
                    .collect::<Vec<_>>()
                    .join("\n");
            }
            let expected = match uri.as_str() {
                "/ui" => "This also turns on Control from network",
                "/ui/access/0000/deny" => "This request has expired or was already answered.",
                _ => "Access allowed. Control from network is on now.",
            };
            assert!(html.contains(expected), "{uri}: {html}");
            for text in crate::i18n::untranslated(&html, &KEPT_LATIN) {
                missed.push(format!("{uri}: {text}"));
            }
        }
        assert!(
            missed.is_empty(),
            "English left on translated pages:\n{}",
            missed.join("\n")
        );
        // The build is named in the console's footer, never to a visitor who
        // has not signed in.
        let login = String::from_utf8_lossy(&login);
        assert!(
            !login.contains("<footer") && !login.contains(seedpipe_types::build::VERSION),
            "{login}"
        );

        let russian = call(Method::GET, "/ui".to_owned(), "ru-RU,ru;q=0.9").await;
        assert!(russian.contains(r#"<html lang="ru">"#), "{russian}");
        assert!(
            russian.contains("Библиотека") && russian.contains(">English</a>"),
            "{russian}"
        );
        assert!(
            russian.contains("Big Buck Bunny.mkv"),
            "names stay: {russian}"
        );
        let english = call(Method::GET, "/ui".to_owned(), "de, en;q=0.5").await;
        assert!(
            english.contains(">Library<") && english.contains(">Русский</a>"),
            "{english}"
        );
        let footer = format!(
            r#"<footer class="mx-auto max-w-6xl px-4 py-6 text-xs text-base-content/70 sm:px-6"><span translate="no">seedpipe {}</span></footer>"#,
            seedpipe_types::build::describe()
        );
        assert!(english.contains(&footer), "{english}");
        let settings = call(Method::GET, "/ui/settings".to_owned(), "en").await;
        assert!(settings.contains(">About</h2>"), "{settings}");
        let version = format!(
            r#"<dd><span class="font-mono" translate="no">{}</span></dd>"#,
            seedpipe_types::build::VERSION
        );
        assert!(settings.contains(&version), "{settings}");
        assert!(settings.contains(r#"<a class="link" href="https://github.com/lieranderl/seedpipe/blob/main/LICENSE" rel="noopener" translate="no">Apache-2.0</a>"#), "{settings}");
        assert!(
            settings.contains(">Updates</dt>") && settings.contains("999.0.0</span> is available."),
            "{settings}"
        );
        let library = call(Method::GET, "/ui".to_owned(), "en").await;
        assert!(
            library.contains(r#"<div id="update-notice" role="status""#),
            "{library}"
        );
        engine.shutdown().await;
    }

    /// The library page tells a signed-in viewer that a newer release is out,
    /// but only when the check is on and found one, and never on sign-in.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_library_notes_a_newer_release() {
        let engine = Engine::start(seedpipe_engine::EngineConfig::default()).await;
        let library = |update: Option<crate::update::UpdateCheck>, token: bool| {
            let engine = engine.clone();
            async move {
                let auth: Arc<dyn Authenticator> = Arc::new(crate::TokenAuth::new("AURJ-78DD"));
                let options = WebUiOptions {
                    token_required: token,
                    update,
                    ..WebUiOptions::default()
                };
                let app = with_web_ui(Router::new(), engine, auth, options)
                    .await
                    .unwrap_or_default()
                    .layer(Extension(LoopbackPeer(true)));
                let request = axum::http::Request::builder()
                    .uri("/ui")
                    .header(header::HOST, "127.0.0.1:7373")
                    .body(axum::body::Body::empty())
                    .unwrap_or_default();
                let page = match tower::ServiceExt::oneshot(app, request).await {
                    Ok(page) => page,
                    Err(never) => match never {},
                };
                assert_eq!(page.status(), StatusCode::OK);
                let page = axum::body::to_bytes(page.into_body(), 1 << 20)
                    .await
                    .unwrap_or_default();
                String::from_utf8_lossy(&page).into_owned()
            }
        };
        let newer = || {
            let check = crate::update::UpdateCheck::new(true);
            check.record("999.0.0");
            check
        };
        let html = library(Some(newer()), false).await;
        let notice = r#"<div id="update-notice" role="status" class="alert alert-info alert-soft hidden" data-version="999.0.0" data-class:hidden="localStorage.getItem('seedpipe-update-dismissed') === el.dataset.version">
  <div><p><span>seedpipe <span class="font-mono" translate="no">999.0.0</span> is out.</span> <a class="link" href="https://github.com/lieranderl/seedpipe/releases/tag/v999.0.0" target="_blank" rel="noopener noreferrer">What's new</a></p>"#;
        assert!(html.contains(notice), "{html}");
        assert!(html.contains(">Dismiss</button>"), "{html}");

        // No update: the check has not found one, found none newer, or is off.
        assert!(!library(None, false).await.contains("update-notice"));
        assert!(
            !library(Some(crate::update::UpdateCheck::new(true)), false)
                .await
                .contains("update-notice")
        );
        let older = crate::update::UpdateCheck::new(true);
        older.record("0.0.1");
        assert!(!library(Some(older), false).await.contains("update-notice"));
        let off = newer();
        off.set_enabled(false);
        assert!(!library(Some(off), false).await.contains("update-notice"));
        // The sign-in page never shows it.
        let login = library(Some(newer()), true).await;
        assert!(
            login.contains("Sign in")
                && !login.contains("update-notice")
                && !login.contains("999.0.0"),
            "{login}"
        );
        engine.shutdown().await;
    }

    /// `/ui/lang` switches the language with a cookie and goes back to the
    /// console page it was clicked on, never anywhere else; it needs no sign-in.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_language_link_switches_and_returns() {
        use tower::ServiceExt;
        let store = Arc::new(seedpipe_engine::MemStore::default());
        let engine = Engine::start(seedpipe_engine::EngineConfig::default()).await;
        let app = console(&engine, &store).await;
        let switch = |uri: String, referer: &'static str, cookie: Option<&'static str>| {
            let app = app.clone();
            async move {
                let mut request = axum::http::Request::builder()
                    .uri(uri)
                    .header(header::HOST, "192.168.0.9:7373")
                    .header(header::REFERER, referer);
                if let Some(cookie) = cookie {
                    request = request.header(header::COOKIE, cookie);
                }
                let response = match app
                    .oneshot(request.body(axum::body::Body::empty()).unwrap_or_default())
                    .await
                {
                    Ok(response) => response,
                    Err(never) => match never {},
                };
                let header = |name| {
                    response
                        .headers()
                        .get(name)
                        .and_then(|value| value.to_str().ok())
                        .unwrap_or_default()
                        .to_owned()
                };
                (
                    response.status(),
                    header(header::LOCATION),
                    header(header::SET_COOKIE),
                )
            }
        };
        let (status, location, cookie) = switch(
            "/ui/lang".to_owned(),
            "http://192.168.0.9:7373/ui/settings?x=1",
            None,
        )
        .await;
        assert_eq!(status, StatusCode::SEE_OTHER);
        assert_eq!(location, "/ui/settings?x=1");
        assert!(
            cookie.starts_with("seedpipe_lang=ru;") && cookie.contains("Path=/ui"),
            "{cookie}"
        );
        let (_, _, cookie) = switch(
            "/ui/lang".to_owned(),
            "http://192.168.0.9:7373/ui",
            Some("seedpipe_lang=ru"),
        )
        .await;
        assert!(cookie.starts_with("seedpipe_lang=en;"), "{cookie}");
        let (_, location, _) = switch(
            "/ui/lang".to_owned(),
            "https://evil.example/elsewhere",
            None,
        )
        .await;
        assert_eq!(location, "/ui");
        for &lang in crate::Lang::ALL {
            let uri = format!("/ui/lang?lang={}", lang.code());
            let (status, location, cookie) =
                switch(uri, "http://tv/ui/settings", Some("seedpipe_lang=ru")).await;
            assert_eq!(status, StatusCode::SEE_OTHER);
            assert_eq!(location, "/ui/settings");
            assert!(cookie.starts_with(&format!("seedpipe_lang={};", lang.code())));
        }
        let (status, _, cookie) = switch("/ui/lang?lang=zz".to_owned(), "http://tv/ui", None).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(cookie.is_empty());
        // The sign-in page is in the cookie's language.
        let login = send(&app, "/ui", Some("seedpipe_lang=ru"), false).await;
        let login = axum::body::to_bytes(login.into_body(), 1 << 20)
            .await
            .unwrap_or_default();
        let login = String::from_utf8_lossy(&login);
        assert!(login.contains("Вход в seedpipe") && login.contains(">Язык</summary>"));
        for &lang in crate::Lang::ALL {
            assert!(login.contains(&format!(
                r#"href="/ui/lang?lang={}" lang="{}">{}</a>"#,
                lang.code(),
                lang.code(),
                lang.name()
            )));
        }
        engine.shutdown().await;
    }

    /// Every update stream starts with the library, also on a daemon where
    /// nothing has changed since the console started: a stream that waited for
    /// the idle sampler's next sample got none (it sends only changes), so a
    /// new sort chosen on the page never showed.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_new_stream_gets_the_library_while_nothing_changes() {
        use tower::ServiceExt;
        let engine = Engine::start(seedpipe_engine::EngineConfig::default()).await;
        let auth: Arc<dyn Authenticator> = Arc::new(crate::TokenAuth::new("k"));
        let app = with_web_ui(Router::new(), engine.clone(), auth, WebUiOptions::default())
            .await
            .unwrap_or_default()
            .layer(Extension(LoopbackPeer(true)));
        // One after another, as the sort menu swaps them.
        for sort in ["name", "size", "newest"] {
            let request = axum::http::Request::builder()
                .uri(format!(
                    "/ui/events?datastar=%7B%22sort%22%3A%22{sort}%22%7D"
                ))
                .header(header::HOST, "127.0.0.1:7373")
                .header("datastar-request", "true")
                .body(axum::body::Body::empty())
                .unwrap_or_default();
            let response = match app.clone().oneshot(request).await {
                Ok(response) => response,
                Err(never) => match never {},
            };
            let mut body = response.into_body().into_data_stream();
            let mut events = String::new();
            let read = tokio::time::timeout(Duration::from_secs(5), async {
                while !events.contains("No torrents yet") {
                    let Some(Ok(chunk)) = body.next().await else {
                        break;
                    };
                    events.push_str(&String::from_utf8_lossy(&chunk));
                }
            });
            assert!(
                read.await.is_ok() && events.contains(r#"id="library""#),
                "{sort}: {events}"
            );
        }
        engine.shutdown().await;
    }

    /// The library page sorts as asked (also without JavaScript, by a plain
    /// form), runs its controls through one click handler and console.js, and
    /// dismissing a Continue watching item changes the strip in place instead
    /// of opening the file list (WEB-14).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_library_sorts_and_dismisses_in_place() {
        use tower::ServiceExt;
        let store: Arc<dyn MetaStore> = Arc::new(seedpipe_engine::MemStore::default());
        let engine =
            Engine::start_with_store(seedpipe_engine::EngineConfig::default(), store).await;
        let mut hashes = Vec::new();
        for (name, len) in [("b.mkv", 1_u64 << 20), ("a.mkv", 2 << 20)] {
            let mut torrent = format!(
                "d4:infod6:lengthi{len}e4:name5:{name}12:piece lengthi262144e6:pieces{}:",
                len / 262_144 * 20
            )
            .into_bytes();
            torrent.extend(std::iter::repeat_n(7_u8, (len / 262_144 * 20) as usize));
            torrent.extend_from_slice(b"ee");
            // Through the store, so a resume mark can be kept.
            let (torrent, _) = engine
                .add_link_with_details(
                    &seedpipe_engine::Link::Torrent(torrent),
                    seedpipe_engine::AddOptions::default(),
                    seedpipe_engine::TorrentDetails::default(),
                )
                .await
                .expect("added");
            hashes.push(torrent.info_hash().as_string());
        }
        let auth: Arc<dyn Authenticator> = Arc::new(crate::TokenAuth::new("k"));
        let app = with_web_ui(Router::new(), engine.clone(), auth, WebUiOptions::default())
            .await
            .unwrap_or_default()
            .layer(Extension(LoopbackPeer(true)));
        let call = |method: Method, uri: String| {
            let app = app.clone();
            async move {
                let request = axum::http::Request::builder()
                    .method(method)
                    .uri(uri)
                    .header(header::HOST, "127.0.0.1:7373")
                    .header(header::ORIGIN, "http://127.0.0.1:7373")
                    .body(axum::body::Body::empty())
                    .unwrap_or_default();
                let response = match app.oneshot(request).await {
                    Ok(response) => response,
                    Err(never) => match never {},
                };
                let body = axum::body::to_bytes(response.into_body(), 1 << 20)
                    .await
                    .unwrap_or_default();
                String::from_utf8_lossy(&body).into_owned()
            }
        };
        let at = |page: &str, hash: &str| {
            page.find(&format!(r#"<li id="torrent-{hash}""#))
                .unwrap_or(usize::MAX)
        };
        let (b, a) = (&hashes[0], &hashes[1]);
        let by_name = call(Method::GET, "/ui?sort=name".into()).await;
        assert!(at(&by_name, a) < at(&by_name, b), "a.mkv first");
        assert!(by_name.contains(r#"<option value="name" selected>Name</option>"#));
        assert!(
            by_name.contains(r#"<form class="flex items-center gap-2" action="/ui" method="get">"#)
        );
        let by_size = call(Method::GET, "/ui?sort=size".into()).await;
        assert!(at(&by_size, a) < at(&by_size, b), "the larger first");
        // Choosing a sort on the page swaps its update stream for one in the
        // new order (the `sort` signal, sent in the `datastar` parameter, and
        // the select's change handler restarts EVENTS), which redraws the list with
        // its first event, also on a library where nothing changes. Each new
        // stream ends the one before; the second finds itself the only viewer
        // and used to wait for a change.
        // (Both were added in the same second, so newest has no expected order.)
        for (sort, first) in [
            ("name", Some(a)),
            ("size", Some(a)),
            ("newest", None),
            ("name", Some(a)),
        ] {
            let request = axum::http::Request::builder()
                .uri(format!(
                    "/ui/events?datastar=%7B%22sort%22%3A%22{sort}%22%7D"
                ))
                .header(header::HOST, "127.0.0.1:7373")
                .header("datastar-request", "true")
                .body(axum::body::Body::empty())
                .unwrap_or_default();
            let response = match app.clone().oneshot(request).await {
                Ok(response) => response,
                Err(never) => match never {},
            };
            let mut body = response.into_body().into_data_stream();
            let mut events = String::new();
            let read = tokio::time::timeout(Duration::from_secs(5), async {
                while !events.contains(r#"id="library-list""#) {
                    let Some(Ok(chunk)) = body.next().await else {
                        break;
                    };
                    events.push_str(&String::from_utf8_lossy(&chunk));
                }
            });
            assert!(
                read.await.is_ok(),
                "no library in the {sort} stream: {events}"
            );
            if let Some(first) = first {
                let other = if first == a { b } else { a };
                assert!(at(&events, first) < at(&events, other), "{sort}: {events}");
            }
        }
        let newest = call(Method::GET, "/ui".into()).await;
        // One click handler for the page, and the script it calls.
        assert_eq!(
            newest
                .matches("data-on:click=\"const a = seedpipe.act(evt);")
                .count(),
            1
        );
        assert!(
            newest.contains(&asset_url("console.js"))
                && newest.contains(&asset_url("posters.js"))
                && newest.contains(r#"<template id="card-menu">"#)
        );
        assert!(newest.contains(r##"<symbol id="i-play""##) && newest.contains(r##"<a class="btn btn-sm absolute left-4 -top-16 z-60 bg-base-100 focus:top-2" href="#main">"##));

        let hash = engine
            .entries()
            .iter()
            .map(seedpipe_engine::Entry::info_hash)
            .find(|h| h.as_string() == *a);
        engine
            .set_resume_time(hash.expect("added"), 0, 600_000, Some(2_400_000))
            .await
            .expect("resume saved");
        assert!(
            call(Method::GET, "/ui".into())
                .await
                .contains(r#"data-act="dismiss" data-file="0""#)
        );
        let dismissed = call(
            Method::POST,
            format!("/ui/torrents/{a}/resume?file=0&from=continue"),
        )
        .await;
        assert!(
            dismissed.contains(r#"<section id="continue-watching" hidden></section>"#),
            "{dismissed}"
        );
        assert!(
            dismissed.contains("Removed from Continue watching.")
                && !dismissed.contains("_dialogOpen"),
            "{dismissed}"
        );
        let in_dialog = call(Method::POST, format!("/ui/torrents/{a}/resume?file=0")).await;
        assert!(
            in_dialog.contains("dialog-content") && in_dialog.contains("_dialogOpen"),
            "{in_dialog}"
        );
        engine.shutdown().await;
    }

    /// A torrent's page lists its files with signed stream links and, for
    /// what a browser plays, a Watch link; the player page streams it from
    /// the same origin (which the console's CSP admits) with its WebVTT
    /// subtitles as tracks. Both are plain HTML.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn detail_and_watch_pages_play_in_the_browser() {
        use tower::ServiceExt;
        let engine = Engine::start(seedpipe_engine::EngineConfig::default()).await;
        // Two files: a.mp4 (1 MiB) and a.en.srt (2 KiB).
        let mut torrent = b"d4:infod5:filesld6:lengthi1048576e4:pathl5:a.mp4eed6:lengthi2048e4:pathl8:a.en.srteee4:name4:pack12:piece lengthi262144e6:pieces100:".to_vec();
        torrent.extend_from_slice(&[7; 100]);
        torrent.extend_from_slice(b"ee");
        let meta = seedpipe_engine::Meta::from_torrent(&torrent).expect("valid torrent");
        let torrent = engine
            .add(meta, seedpipe_engine::AddOptions::default())
            .expect("added");
        let hash = torrent.info_hash().as_string();
        let auth: Arc<dyn Authenticator> = Arc::new(crate::TokenAuth::new("k"));
        let app = with_web_ui(Router::new(), engine.clone(), auth, WebUiOptions::default())
            .await
            .unwrap_or_default()
            .layer(Extension(LoopbackPeer(true)));
        let get = |uri: String| {
            let app = app.clone();
            async move {
                let request = axum::http::Request::builder()
                    .uri(uri)
                    .header(header::HOST, "127.0.0.1:7373")
                    .body(axum::body::Body::empty())
                    .unwrap_or_default();
                let response = match app.oneshot(request).await {
                    Ok(response) => response,
                    Err(never) => match never {},
                };
                let status = response.status();
                let csp = response
                    .headers()
                    .get(header::CONTENT_SECURITY_POLICY)
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or_default()
                    .to_owned();
                let body = axum::body::to_bytes(response.into_body(), 1 << 20)
                    .await
                    .unwrap_or_default();
                (status, csp, String::from_utf8_lossy(&body).into_owned())
            }
        };
        let (status, csp, page) = get(format!("/ui/torrents/{hash}")).await;
        assert_eq!(status, StatusCode::OK);
        assert!(csp.contains("media-src 'self'"), "{csp}");
        assert!(page.contains("<title>pack · seedpipe</title>"));
        assert!(page.contains("1.0 MiB in 2 files"), "{page}");
        assert!(page.contains(&format!(r#"href="/ui/torrents/{hash}/watch?file=0" aria-label="Watch in browser: a.mp4">Watch in browser</a>"#)), "{page}");
        assert_eq!(
            page.matches("Watch in browser</a>").count(),
            1,
            "not for the subtitle file"
        );
        assert!(
            page.contains(&format!(
                r#"href="http://127.0.0.1:7373/stream/{hash}/0/a.mp4?"#
            )),
            "{page}"
        );
        assert!(
            page.contains(&format!(
                r#"href="http://127.0.0.1:7373/stream/{hash}/1.vtt?"#
            )),
            "{page}"
        );
        assert!(
            page.contains("Saved in the library") || page.contains("connected"),
            "the state in words"
        );
        assert!(
            page.contains(&format!("magnet:?xt=urn:btih:{hash}")) && !page.contains("data-on:")
        );

        let (status, _, player) =
            get(format!("/ui/torrents/{hash}/watch?file=0&start_ms=61000")).await;
        assert_eq!(status, StatusCode::OK);
        assert!(player.contains(&format!(r#"<video class="w-full max-h-[75vh] rounded-box bg-black" controls preload="none" src="/stream/{hash}/0/a.mp4?"#)), "{player}");
        // Only the library page loads console.js; every console page loads Datastar.
        assert!(
            !player.contains(&asset_url("console.js"))
                && player.contains(&asset_url("datastar.js")),
            "{player}"
        );
        assert!(player.contains("#t=61\" playsinline>"), "{player}");
        assert!(
            player.contains(&format!(
                r#"<track kind="subtitles" src="/stream/{hash}/1.vtt?"#
            )) && player.contains(r#"srclang="en""#),
            "{player}"
        );
        assert!(player.contains("<title>a.mp4 · seedpipe</title>"));
        // The console's file list links the player too.
        let (_, _, list) = get(format!("/ui/torrents/{hash}/files")).await;
        assert_eq!(
            list.matches(&format!(r#"href="/ui/torrents/{hash}/watch?file=0""#))
                .count(),
            1,
            "{list}"
        );
        // Not a file a browser plays, or not a file: a page that says so.
        assert_eq!(
            get(format!("/ui/torrents/{hash}/watch?file=1")).await.0,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            get(format!("/ui/torrents/{hash}/watch?file=7")).await.0,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            get(format!("/ui/torrents/{}", "0".repeat(40))).await.0,
            StatusCode::NOT_FOUND
        );
        engine.shutdown().await;
    }

    /// A temporary torrent (added from Lampa without keeping) is marked on its
    /// card and its page, and Keep, from the card's menu or the page's form,
    /// keeps it: the marker goes.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn temporary_torrents_are_marked_and_kept() {
        use tower::ServiceExt;
        let engine = Engine::start(seedpipe_engine::EngineConfig::default()).await;
        let add = |name: &str| {
            let mut torrent = format!(
                "d4:infod6:lengthi1048576e4:name{}:{name}12:piece lengthi262144e6:pieces80:",
                name.len()
            )
            .into_bytes();
            torrent.extend_from_slice(&[name.len() as u8; 80]);
            torrent.extend_from_slice(b"ee");
            let meta = seedpipe_engine::Meta::from_torrent(&torrent).expect("valid torrent");
            engine
                .add(
                    meta,
                    seedpipe_engine::AddOptions {
                        temporary: true,
                        ..seedpipe_engine::AddOptions::default()
                    },
                )
                .expect("added")
        };
        let menu = add("menu.mkv");
        let form = add("form.mp4");
        assert!(menu.is_temporary() && form.is_temporary());
        let (menu_hash, form_hash) = (menu.info_hash().as_string(), form.info_hash().as_string());
        let auth: Arc<dyn Authenticator> = Arc::new(crate::TokenAuth::new("k"));
        let app = with_web_ui(Router::new(), engine.clone(), auth, WebUiOptions::default())
            .await
            .unwrap_or_default()
            .layer(Extension(LoopbackPeer(true)));
        let call = |method: Method, uri: String, datastar: bool| {
            let app = app.clone();
            async move {
                let mut request = axum::http::Request::builder()
                    .method(method)
                    .uri(uri)
                    .header(header::HOST, "127.0.0.1:7373")
                    .header(header::ORIGIN, "http://127.0.0.1:7373");
                if datastar {
                    request = request.header("datastar-request", "true");
                }
                let request = request.body(axum::body::Body::empty()).unwrap_or_default();
                let response = match app.oneshot(request).await {
                    Ok(response) => response,
                    Err(never) => match never {},
                };
                let status = response.status();
                let location = response
                    .headers()
                    .get(header::LOCATION)
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or_default()
                    .to_owned();
                let body = axum::body::to_bytes(response.into_body(), 1 << 20)
                    .await
                    .unwrap_or_default();
                (
                    status,
                    location,
                    String::from_utf8_lossy(&body).into_owned(),
                )
            }
        };
        let marker = views::TEMPORARY.replace('·', "&middot;");
        let marked = |page: &str| page.contains(views::TEMPORARY) || page.contains(&marker);

        // The library: both cards marked, and they carry what shows Keep in their menu.
        let (status, _, library) = call(Method::GET, "/ui".into(), false).await;
        assert_eq!(status, StatusCode::OK);
        for hash in [&menu_hash, &form_hash] {
            let card = library
                .split("<li id=\"torrent-")
                .find(|card| card.starts_with(hash.as_str()))
                .unwrap_or_else(|| panic!("no card for {hash}: {library}"));
            assert!(card.contains(" data-temporary "), "{card}");
            assert!(marked(card), "{card}");
        }
        assert!(library.contains(
            r#"<li data-menu="keep"><button type="button" data-act="keep">Keep</button></li>"#
        ));

        // Keep from the menu: a Datastar request, answered in the page's message.
        let (status, _, events) =
            call(Method::POST, format!("/ui/torrents/{menu_hash}/keep"), true).await;
        assert_eq!(status, StatusCode::OK);
        assert!(events.contains(actions::KEPT), "{events}");
        assert!(!menu.is_temporary());
        // Kept already: saying so again is no error.
        let (status, _, again) =
            call(Method::POST, format!("/ui/torrents/{menu_hash}/keep"), true).await;
        assert_eq!(status, StatusCode::OK);
        assert!(again.contains(actions::KEPT), "{again}");

        // The torrent's page: the marker and a Keep form, which comes back to the page.
        let (_, _, page) = call(Method::GET, format!("/ui/torrents/{form_hash}"), false).await;
        assert!(marked(&page), "{page}");
        let keep_form = format!(r#"<form method="post" action="/ui/torrents/{form_hash}/keep">"#);
        assert!(page.contains(&keep_form), "{page}");
        let (status, location, _) = call(
            Method::POST,
            format!("/ui/torrents/{form_hash}/keep"),
            false,
        )
        .await;
        assert!(status.is_redirection(), "{status}");
        assert_eq!(location, format!("/ui/torrents/{form_hash}"));
        assert!(!form.is_temporary());
        let (_, _, page) = call(Method::GET, format!("/ui/torrents/{form_hash}"), false).await;
        assert!(!marked(&page) && !page.contains(&keep_form), "{page}");

        // Kept cards lose the marker.
        let (_, _, library) = call(Method::GET, "/ui".into(), false).await;
        assert!(
            !library.contains(" data-temporary ") && !marked(&library),
            "{library}"
        );

        // Unknown torrents are refused.
        let unknown = "0".repeat(40);
        let (status, _, _) =
            call(Method::POST, format!("/ui/torrents/{unknown}/keep"), false).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        engine.shutdown().await;
    }

    /// Two episodes the browser plays: Play all on the torrent's page and in
    /// the file list starts with the next one to watch, and each player page
    /// links the episode after it, the last none.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn play_all_plays_the_episodes_in_order() {
        use tower::ServiceExt;
        let store: Arc<dyn MetaStore> = Arc::new(seedpipe_engine::MemStore::default());
        let engine =
            Engine::start_with_store(seedpipe_engine::EngineConfig::default(), store).await;
        // E10.mp4, E2.mp4 and a subtitle, 1 MiB each: E2 (file 1) plays first.
        let mut torrent = b"d4:infod5:filesld6:lengthi1048576e4:pathl7:E10.mp4eed6:lengthi1048576e4:pathl6:E2.mp4eed6:lengthi1048576e4:pathl6:E2.srteee4:name4:show12:piece lengthi262144e6:pieces240:".to_vec();
        torrent.extend_from_slice(&[9; 240]);
        torrent.extend_from_slice(b"ee");
        // Through the store, so a resume mark can be kept.
        let (torrent, _) = engine
            .add_link_with_details(
                &seedpipe_engine::Link::Torrent(torrent),
                seedpipe_engine::AddOptions::default(),
                seedpipe_engine::TorrentDetails::default(),
            )
            .await
            .expect("added");
        let hash = torrent.info_hash().as_string();
        let auth: Arc<dyn Authenticator> = Arc::new(crate::TokenAuth::new("k"));
        let app = with_web_ui(Router::new(), engine.clone(), auth, WebUiOptions::default())
            .await
            .unwrap_or_default()
            .layer(Extension(LoopbackPeer(true)));
        let get = |uri: String| {
            let app = app.clone();
            async move {
                let request = axum::http::Request::builder()
                    .uri(uri)
                    .header(header::HOST, "127.0.0.1:7373")
                    .body(axum::body::Body::empty())
                    .unwrap_or_default();
                let response = match app.oneshot(request).await {
                    Ok(response) => response,
                    Err(never) => match never {},
                };
                let status = response.status();
                let body = axum::body::to_bytes(response.into_body(), 1 << 20)
                    .await
                    .unwrap_or_default();
                (status, String::from_utf8_lossy(&body).into_owned())
            }
        };
        let play_all =
            |file: u32| format!(r#"href="/ui/torrents/{hash}/watch?file={file}&amp;all=1">"#);
        let (_, page) = get(format!("/ui/torrents/{hash}")).await;
        assert!(
            page.contains(&play_all(1)) && page.contains("Play all</a>"),
            "{page}"
        );
        let (_, list) = get(format!("/ui/torrents/{hash}/files")).await;
        assert!(list.contains(&play_all(1)), "{list}");
        // E2 watched: Play all starts with E10.
        engine
            .set_resume_time(torrent.info_hash(), 1, 990_000, Some(1_000_000))
            .await
            .expect("marked");
        let (_, page) = get(format!("/ui/torrents/{hash}")).await;
        assert!(page.contains(&play_all(0)), "{page}");

        let (status, player) = get(format!("/ui/torrents/{hash}/watch?file=1&all=1")).await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            player.contains(&format!(
                r#" data-next="/ui/torrents/{hash}/watch?file=0&amp;all=1">"#
            )) && player.contains(&format!(
                r#"<p>Next: <a class="underline" href="/ui/torrents/{hash}/watch?file=0&amp;all=1" translate="no">E10.mp4</a></p>"#
            )),
            "{player}"
        );
        // Watched, so it starts over rather than at the end; and it plays on
        // arrival.
        assert!(player.contains(r#"data-start-ms="0""#), "{player}");
        assert!(player.contains(" data-play-all "), "{player}");
        let (status, last) = get(format!("/ui/torrents/{hash}/watch?file=0&all=1")).await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            last.contains(" data-play-all>")
                && !last.contains("data-next=")
                && !last.contains("Next:"),
            "{last}"
        );
        // Without all=1, one file only.
        let (_, single) = get(format!("/ui/torrents/{hash}/watch?file=1")).await;
        assert!(
            !single.contains("data-next=") && !single.contains("data-play-all"),
            "{single}"
        );
        engine.shutdown().await;
    }

    /// Without a token, a playback origin saved in the console's settings is a
    /// name tokenless playback answers to, so the console's own links work.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn tokenless_links_under_a_saved_origin_play() {
        use tower::ServiceExt;
        let engine = Engine::start(seedpipe_engine::EngineConfig {
            dht: false,
            upnp: false,
            listen: None,
            ..Default::default()
        })
        .await;
        let mut torrent =
            b"d4:infod6:lengthi1048576e4:name5:a.mkv12:piece lengthi262144e6:pieces80:".to_vec();
        torrent.extend_from_slice(&[7; 80]);
        torrent.extend_from_slice(b"ee");
        let meta = seedpipe_engine::Meta::from_torrent(&torrent).expect("valid torrent");
        let hash = meta.info_hash.as_string();
        engine
            .add(meta, seedpipe_engine::AddOptions::default())
            .expect("added");
        let hosts = crate::PlaybackHosts::new([]);
        let options = WebUiOptions {
            playback_hosts: Some(hosts.clone()),
            ..WebUiOptions::default()
        };
        let auth: Arc<dyn Authenticator> = Arc::new(crate::NoAuth);
        let app = with_web_ui(crate::router(engine.clone()), engine.clone(), auth, options)
            .await
            .unwrap_or_default();
        let app = crate::with_playback_hosts(app, hosts).layer(Extension(LoopbackPeer(true)));
        let call = |method: Method, uri: String, host: &'static str, form: Option<&'static str>| {
            let app = app.clone();
            async move {
                let mut request = axum::http::Request::builder()
                    .method(method)
                    .uri(uri)
                    .header(header::HOST, host);
                if let Some(form) = form {
                    request = request
                        .header(header::ORIGIN, format!("http://{host}"))
                        .header("datastar-request", "true")
                        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
                    let request = request
                        .body(axum::body::Body::from(form))
                        .unwrap_or_default();
                    return app.oneshot(request).await;
                }
                app.oneshot(request.body(axum::body::Body::empty()).unwrap_or_default())
                    .await
            }
        };
        let text = |response: Result<Response, std::convert::Infallible>| async move {
            let response = match response {
                Ok(response) => response,
                Err(never) => match never {},
            };
            let status = response.status();
            let body = axum::body::to_bytes(response.into_body(), 1 << 16)
                .await
                .unwrap_or_default();
            (status, String::from_utf8_lossy(&body).into_owned())
        };
        let stream = format!("/stream/{hash}/0");
        let (status, _) =
            text(call(Method::HEAD, stream.clone(), "media.example.org:7373", None).await).await;
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "a public name is refused at first"
        );
        let (status, body) = text(
            call(
                Method::POST,
                "/ui/settings".into(),
                "127.0.0.1:7373",
                Some("origin=http%3A%2F%2FMedia.Example.org%3A7373&ttl_minutes=240"),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains("Playback settings saved."), "{body}");
        let (_, link) = text(
            call(
                Method::GET,
                format!("/ui/torrents/{hash}/link?file=0"),
                "127.0.0.1:7373",
                None,
            )
            .await,
        )
        .await;
        assert!(
            link.starts_with("http://media.example.org:7373/stream/"),
            "{link}"
        );
        let path = link
            .trim_start_matches("http://media.example.org:7373")
            .trim()
            .to_owned();
        let (status, body) =
            text(call(Method::HEAD, path, "media.example.org:7373", None).await).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        engine.shutdown().await;
    }

    /// Reopening a file from "Now streaming" keeps its buffering session where
    /// it is and the link's resume time; Play from the files list starts over.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn reopening_keeps_the_resume_start() {
        use seedpipe_engine::{MetaStore, Resume, TorrentRecord};
        use seedpipe_types::FileIdx;
        use tower::ServiceExt;
        // A one-file torrent: 1 MiB in four 256 KiB pieces.
        let mut bytes =
            b"d4:infod6:lengthi1048576e4:name5:a.mkv12:piece lengthi262144e6:pieces80:".to_vec();
        bytes.extend_from_slice(&[7; 80]);
        bytes.extend_from_slice(b"ee");
        let meta = seedpipe_engine::Meta::from_torrent(&bytes).expect("valid torrent");
        let mut record = TorrentRecord::from_meta(&meta, 1);
        // Stopped at 30:00 of 1:30:00, a third of the way in.
        record.resume = vec![Resume {
            file: 0,
            at: 2,
            position_ms: Some(1_800_000),
            duration_ms: Some(5_400_000),
            ..Resume::default()
        }];
        let store = Arc::new(seedpipe_engine::MemStore::default());
        store.save_meta(&record, &meta.info_bytes).expect("saved");
        let engine = Engine::start_with_store(
            seedpipe_engine::EngineConfig {
                dht: false,
                upnp: false,
                listen: None,
                ..Default::default()
            },
            store.clone(),
        )
        .await;
        assert_eq!(engine.restore().await.ok(), Some(1));
        let torrent = engine.torrent(&meta.info_hash).await.expect("loaded");
        let hash = meta.info_hash.as_string();
        let auth: Arc<dyn Authenticator> = Arc::new(crate::TokenAuth::new("k"));
        let app = with_web_ui(Router::new(), engine.clone(), auth, WebUiOptions::default())
            .await
            .unwrap_or_default()
            .layer(Extension(LoopbackPeer(true)));
        let open = |query: &str| {
            let app = app.clone();
            let uri = format!("/ui/torrents/{hash}/playback?{query}");
            async move {
                let request = axum::http::Request::builder()
                    .method(Method::POST)
                    .uri(uri)
                    .header(header::HOST, "127.0.0.1:7373")
                    .header(header::ORIGIN, "http://127.0.0.1:7373")
                    .header("datastar-request", "true")
                    .body(axum::body::Body::empty())
                    .unwrap_or_default();
                let response = match app.oneshot(request).await {
                    Ok(response) => response,
                    Err(never) => match never {},
                };
                // The whole stream: buffering starts in its last event.
                let body = axum::body::to_bytes(response.into_body(), 1 << 20)
                    .await
                    .unwrap_or_default();
                String::from_utf8_lossy(&body).into_owned()
            }
        };
        let third = 1_048_576 / 3;
        let start = || torrent.prebuffer_peek(FileIdx(0)).map(|p| p.start);

        // Resume from the card, then reopen from the panel: same start and time.
        let resumed = open("file=0&start_ms=1800000").await;
        assert!(resumed.contains("#t=1800"), "{resumed}");
        assert_eq!(start(), Some(third));
        let reopened = open("file=0&reopen=true").await;
        assert!(reopened.contains("#t=1800"), "{reopened}");
        assert_eq!(start(), Some(third));

        // A session started at the top stays there, with no resume time.
        let over = open("file=0").await;
        assert!(!over.contains("#t="), "{over}");
        assert_eq!(start(), Some(0));
        let reopened = open("file=0&reopen=true").await;
        assert!(!reopened.contains("#t="), "{reopened}");
        assert_eq!(start(), Some(0));

        // Without a session (a player reads, or it ended): the saved mark.
        torrent.cancel_prebuffer(FileIdx(0));
        let reopened = open("file=0&reopen=true").await;
        assert!(reopened.contains("#t=1800"), "{reopened}");
        assert_eq!(start(), Some(third));
        engine.shutdown().await;
    }

    #[test]
    fn lan_requires_a_token() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build();
        let Ok(runtime) = runtime else { return };
        runtime.block_on(async {
            let engine = Engine::start(seedpipe_engine::EngineConfig::default()).await;
            let auth: Arc<dyn Authenticator> = Arc::new(crate::TokenAuth::new("k"));
            let options = WebUiOptions {
                token_required: false,
                playback_origin: None,
                store: None,
                lan: true,
                ..WebUiOptions::default()
            };
            assert!(
                with_web_ui(Router::new(), engine.clone(), auth, options)
                    .await
                    .is_err()
            );
            engine.shutdown().await;
        });
    }

    #[test]
    fn lan_accepts_ip_literals_but_not_names() {
        for lan in [false, true] {
            assert!(host("127.0.0.1:7373", lan));
            assert!(host("localhost:7373", lan));
            assert!(!host("evil.example:7373", lan));
        }
        assert!(!host("192.168.1.50:7373", false));
        assert!(host("192.168.1.50:7373", true));
        assert!(host("[fd00::1]:7373", true));
        assert!(!host("192.168.1.50.nip.io:7373", true));
    }

    #[test]
    fn lan_accepts_only_its_own_mdns_name() {
        assert!(named_host("nas.local:7373", "nas.local"));
        assert!(named_host("NAS.Local.:7373", "nas.local"));
        // Another `.local` name may come from a unicast DNS server.
        assert!(!named_host("living-room.local", "nas.local"));
        assert!(!named_host("nas.local.evil.example:7373", "nas.local"));
        // Without a name of its own (the TV), IP literals only.
        assert!(!host("nas.local:7373", true));
        assert!(!host("nas.local:7373", false));
    }
}
