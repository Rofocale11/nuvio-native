//! Header credentials for control and signed, expiring URLs for playback.

use std::{
    collections::HashMap,
    net::{IpAddr, Ipv6Addr, SocketAddr},
    sync::Arc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use axum::{
    extract::{Request, State},
    http::{HeaderMap, HeaderValue, Method, StatusCode, header, request::Parts},
    middleware::Next,
    response::{IntoResponse, Response},
};
use ring::{hmac, rand::SystemRandom};
use seedpipe_types::FileIdx;
use seedpipe_wire::Id20;

/// Default signed playback link lifetime: four hours, as in the console and the
/// TV. Every Range request (each seek or reconnect) re-checks the credential, so
/// the lifetime bounds the whole viewing session, not just the first request.
pub const DEFAULT_PLAYBACK_TTL_SECS: u64 = 14400;
pub const MAX_PLAYBACK_TTL_SECS: u64 = 43200;

/// Decides whether a request may proceed. Implementations live in modules
/// (accounts, ...); the core ships [`NoAuth`] and [`TokenAuth`].
pub trait Authenticator: Send + Sync + 'static {
    fn allow(&self, req: &Parts) -> bool;

    /// Whether requests without any credential are allowed. Management routes
    /// then guard against browsers themselves: any page the user visits can send
    /// them requests (cross-site forms, DNS rebinding).
    fn open(&self) -> bool {
        false
    }

    fn validate_playback(&self, _req: &Parts, _credential: &str) -> bool {
        false
    }

    /// A value that changes whenever the credential does (never the credential
    /// itself). The web console mixes it into its session key so that changing
    /// the token signs every browser out, while a restart with the same token
    /// keeps sessions.
    fn session_binding(&self) -> Option<[u8; 32]> {
        None
    }

    /// Query string for a torrent playlist or one file, when supported.
    fn playback_query(
        &self,
        _hash: Id20,
        _file: Option<FileIdx>,
        _ttl_secs: u64,
    ) -> Result<Option<String>, &'static str> {
        Err("playback links are unavailable for this authentication mode")
    }

    /// One limit on token guesses per client, shared by every surface that
    /// checks this credential over the LAN (console sign-in, remote `/metrics`),
    /// so adding a surface does not raise the guess rate. `None`: no shared limit
    /// (the console then keeps its own, and remote `/metrics` stays closed).
    #[doc(hidden)]
    fn guess_throttle(&self) -> Option<&LoginThrottle> {
        None
    }
}

/// 32 random bytes from the OS (a playback secret to store), if available.
pub fn random_secret() -> Option<[u8; 32]> {
    use ring::rand::SecureRandom;
    let mut b = [0u8; 32];
    SystemRandom::new().fill(&mut b).ok()?;
    Some(b)
}

/// Everyone is allowed.
pub struct NoAuth;

impl Authenticator for NoAuth {
    fn allow(&self, _: &Parts) -> bool {
        true
    }

    fn open(&self) -> bool {
        true
    }

    fn playback_query(
        &self,
        _: Id20,
        _: Option<FileIdx>,
        _: u64,
    ) -> Result<Option<String>, &'static str> {
        Ok(None)
    }
}

/// A shared header token and a separate, per-server signing key for playback.
pub struct TokenAuth {
    token: Vec<u8>,
    playback_key: Option<hmac::Key>,
    guesses: LoginThrottle,
}

impl TokenAuth {
    /// An empty token admits nobody.
    pub fn new(token: impl Into<String>) -> Self {
        Self {
            token: token.into().into_bytes(),
            playback_key: hmac::Key::generate(hmac::HMAC_SHA256, &SystemRandom::new()).ok(),
            guesses: LoginThrottle::default(),
        }
    }

    /// Like [`TokenAuth::new`], with the playback signing key derived from a stored
    /// `secret` and the token: playback links survive restarts, and changing the
    /// token still invalidates every link issued under the old one.
    pub fn with_playback_secret(token: impl Into<String>, secret: &[u8]) -> Self {
        let token = token.into().into_bytes();
        let root = hmac::Key::new(hmac::HMAC_SHA256, secret);
        let mut ctx = hmac::Context::with_key(&root);
        ctx.update(b"seedpipe playback v1\0");
        ctx.update(&token);
        let derived = ctx.sign();
        Self {
            token,
            playback_key: Some(hmac::Key::new(hmac::HMAC_SHA256, derived.as_ref())),
            guesses: LoginThrottle::default(),
        }
    }

    fn matches(&self, given: &[u8]) -> bool {
        // Constant time in the token's content (length is not secret).
        !self.token.is_empty()
            && given.len() == self.token.len()
            && given
                .iter()
                .zip(&self.token)
                .fold(0u8, |acc, (a, b)| acc | (a ^ b))
                == 0
    }
}

impl Authenticator for TokenAuth {
    fn guess_throttle(&self) -> Option<&LoginThrottle> {
        Some(&self.guesses)
    }

    fn session_binding(&self) -> Option<[u8; 32]> {
        let digest = ring::digest::digest(
            &ring::digest::SHA256,
            &[b"seedpipe web-ui session v1\0".as_slice(), &self.token].concat(),
        );
        digest.as_ref().try_into().ok()
    }

    fn allow(&self, req: &Parts) -> bool {
        let headers = &req.headers;
        // The scheme name is case-insensitive (RFC 7235 §2.1).
        if let Some(v) = headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            && let Some((scheme, t)) = v.trim().split_once([' ', '\t'])
            && scheme.eq_ignore_ascii_case("bearer")
            && self.matches(t.trim().as_bytes())
        {
            return true;
        }
        headers
            .get("x-seedpipe-token")
            .is_some_and(|header| self.matches(header.as_bytes()))
    }

    fn playback_query(
        &self,
        hash: Id20,
        file: Option<FileIdx>,
        ttl_secs: u64,
    ) -> Result<Option<String>, &'static str> {
        if !(1..=MAX_PLAYBACK_TTL_SECS).contains(&ttl_secs) {
            return Err("playback link lifetime is out of range");
        }
        let key = self
            .playback_key
            .as_ref()
            .filter(|_| !self.token.is_empty())
            .ok_or("playback signing key is unavailable")?;
        let expires = unix_seconds().ok_or("server clock is unavailable")? + ttl_secs;
        let scope = file.map_or_else(|| "all".to_owned(), |file| file.0.to_string());
        let payload = signed_data(hash, &scope, expires);
        let tag = hmac::sign(key, payload.as_bytes());
        Ok(Some(format!(
            "playback={expires}.{scope}.{}",
            hex::encode(tag.as_ref())
        )))
    }

    fn validate_playback(&self, req: &Parts, credential: &str) -> bool {
        let Some(key) = self
            .playback_key
            .as_ref()
            .filter(|_| !self.token.is_empty())
        else {
            return false;
        };
        let Some((hash, file)) = playback_target(req) else {
            return false;
        };
        let mut fields = credential.splitn(3, '.');
        let (Some(expires), Some(scope), Some(tag)) = (fields.next(), fields.next(), fields.next())
        else {
            return false;
        };
        let Ok(expires) = expires.parse::<u64>() else {
            return false;
        };
        if unix_seconds().is_none_or(|now| expires <= now)
            || (scope != "all" && file.is_none_or(|file| scope.parse::<u32>() != Ok(file.0)))
        {
            return false;
        }
        let mut signature = [0u8; 32];
        hex::decode_to_slice(tag, &mut signature).is_ok()
            && hmac::verify(
                key,
                signed_data(hash, scope, expires).as_bytes(),
                &signature,
            )
            .is_ok()
    }
}

pub(crate) fn unix_seconds() -> Option<u64> {
    Some(SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_secs())
}

fn signed_data(hash: Id20, scope: &str, expires: u64) -> String {
    format!(
        "seedpipe-playback-v1\n{}\n{scope}\n{expires}",
        hash.as_string()
    )
}

fn playback_target(req: &Parts) -> Option<(Id20, Option<FileIdx>)> {
    if !matches!(req.method, Method::GET | Method::HEAD) {
        return None;
    }
    let path = req.uri.path();
    if let Some(stream) = path.strip_prefix("/stream/") {
        let mut segments = stream.split('/');
        let hash = segments.next()?.parse().ok()?;
        // A subtitle's WebVTT (`{file}.vtt`) is the file's own.
        let file = segments.next()?;
        let file = FileIdx(file.strip_suffix(".vtt").unwrap_or(file).parse().ok()?);
        return Some((hash, Some(file)));
    }
    let playlist = path.strip_prefix("/playlist/")?;
    let hash = playlist
        .strip_suffix(".m3u")
        .or_else(|| playlist.strip_suffix(".m3u8"))
        .unwrap_or(playlist);
    Some((hash.parse().ok()?, None))
}

pub(crate) const LOCAL_CONTROL_ONLY: crate::problem::Problem = crate::problem::Problem::new(
    StatusCode::FORBIDDEN,
    "local-control-only",
    "use a loopback connection or authenticated HTTPS for management",
);

pub(crate) async fn require(
    State(auth): State<Arc<dyn Authenticator>>,
    req: Request,
    next: Next,
) -> Response {
    let (parts, body) = req.into_parts();
    if remote_on_local_control(&parts) {
        if let Some(scrape) = remote_scrape(&auth, &parts) {
            return match scrape {
                Ok(()) => next.run(Request::from_parts(parts, body)).await,
                Err(response) => response,
            };
        }
        return LOCAL_CONTROL_ONLY.into_response();
    }
    if auth.open()
        && let Some(problem) = browser_attack(&parts)
    {
        return problem.into_response();
    }
    match check_credential(&auth, &parts, &parts) {
        Ok(()) => next.run(Request::from_parts(parts, body)).await,
        Err(response) => response,
    }
}

/// Check the credential in `verify` for the request `parts`. A header credential
/// from a peer that is not loopback (LAN control, remote HTTPS) is one token
/// guess: it goes through the per-client [`LoginThrottle`] the console sign-in
/// and remote `/metrics` share ([`Authenticator::guess_throttle`]), so the API is
/// no faster a way to guess the token. Loopback clients (the CLI, the TV app) and
/// requests without a credential header are not throttled, except a browser's
/// cross-site request (NEW-SEC-2): with `--cors-origin '*'` any page open on this
/// host could otherwise guess at full speed. Those are throttled per page
/// origin, so a hostile page cannot keep a web app that has the token waiting.
// The error is the reply itself, built only for a rejected request.
#[allow(clippy::result_large_err)]
fn check_credential(
    auth: &Arc<dyn Authenticator>,
    parts: &Parts,
    verify: &Parts,
) -> Result<(), Response> {
    let loopback = loopback_peer(parts);
    let page = loopback && cross_site(&parts.headers);
    let throttle = auth
        .guess_throttle()
        .filter(|_| !auth.open() && (!loopback || page) && has_credential(verify));
    let Some(throttle) = throttle else {
        return if auth.allow(verify) {
            Ok(())
        } else {
            Err(unauthorized())
        };
    };
    let client = if page {
        LoginThrottle::page(parts.headers.get(header::ORIGIN))
    } else {
        LoginThrottle::client(
            parts
                .extensions
                .get::<axum::extract::ConnectInfo<SocketAddr>>()
                .map(|info| info.0),
        )
    };
    match throttle.check(client, Instant::now(), || auth.allow(verify)) {
        Some(true) => Ok(()),
        Some(false) => Err(unauthorized()),
        None => Err(too_many_attempts()),
    }
}

/// The request came over loopback (as the listener saw the peer).
pub(crate) fn loopback_peer(parts: &Parts) -> bool {
    parts
        .extensions
        .get::<LoopbackPeer>()
        .is_some_and(|peer| peer.0)
}

/// Whether the request offers a header credential (a token guess when wrong).
fn has_credential(parts: &Parts) -> bool {
    parts.headers.contains_key(header::AUTHORIZATION)
        || parts.headers.contains_key("x-seedpipe-token")
}

fn too_many_attempts() -> Response {
    let mut response = crate::problem::Problem::new(
        StatusCode::TOO_MANY_REQUESTS,
        "too-many-attempts",
        "wait a second before trying another token",
    )
    .into_response();
    response
        .headers_mut()
        .insert(header::RETRY_AFTER, HeaderValue::from_static("1"));
    response
}

/// Why a management request to a router without credentials looks like it was
/// made by a web page against the user's will, if it does.
///
/// - DNS rebinding: a hostile name resolving to this machine makes its page
///   same-origin with us, so only `localhost` and IP-literal Host names (which
///   includes any listen address) are answered.
/// - Cross-site requests: forms and other CORS-simple requests need no
///   preflight, so a state-changing request whose `Origin` is another origin, or
///   whose `Sec-Fetch-Site` is not same-origin, is refused. Non-browser clients
///   (the CLI) send neither header.
fn browser_attack(parts: &Parts) -> Option<crate::problem::Problem> {
    let headers = &parts.headers;
    let host = headers.get(header::HOST).and_then(|v| v.to_str().ok());
    if let Some(host) = host
        && !local_host_name(host)
    {
        return Some(crate::problem::Problem::new(
            StatusCode::FORBIDDEN,
            "host-not-allowed",
            "without a token, the API answers only to localhost or an IP address; set a token to use a host name",
        ));
    }
    // An origin the operator listed for CORS is trusted like a same-origin page.
    if matches!(parts.method, Method::GET | Method::HEAD | Method::OPTIONS)
        || parts
            .extensions
            .get::<crate::cors::AllowedOrigin>()
            .is_some()
    {
        return None;
    }
    cross_site(headers).then_some(CROSS_SITE)
}

const CROSS_SITE: crate::problem::Problem = crate::problem::Problem::new(
    StatusCode::FORBIDDEN,
    "cross-site-request",
    "cross-site requests cannot change this server without a token",
);

/// Why a playback request may not add a torrent (`GET /stream` with
/// `temporary=true`), if it may not. [`require_playback`] admitted it, but an
/// add is management: a signed link does not cover it, nor does a remote peer
/// on a `local_control` router get one.
///
/// Without a token, a page open on this machine must not start downloads with
/// an image or a link. A GET names no `Origin` there, and browsers send
/// `Sec-Fetch-Site` only to addresses they trust (loopback, HTTPS), so only a
/// loopback Host is answered, and a browser that sends no such header is
/// refused. So is AppleCoreMedia, which loads a page's video for Safari and
/// names no page; apps that play through it need a token.
pub(crate) fn add_refusal(auth: &dyn Authenticator, parts: &Parts) -> Option<Response> {
    if remote_on_local_control(parts) {
        return Some(LOCAL_CONTROL_ONLY.into_response());
    }
    if parts.extensions.get::<PlaybackQuery>().is_some() {
        return Some(unauthorized());
    }
    if !auth.open() {
        return None;
    }
    let headers = &parts.headers;
    if let Some(host) = headers.get(header::HOST)
        && !host.to_str().is_ok_and(loopback_host_name)
    {
        return Some(
            crate::problem::Problem::new(
                StatusCode::FORBIDDEN,
                "host-not-allowed",
                "without a token, torrents are added only through localhost or a loopback address; set a token to use another",
            )
            .into_response(),
        );
    }
    if parts
        .extensions
        .get::<crate::cors::AllowedOrigin>()
        .is_some()
    {
        return None;
    }
    let browser = headers.get(header::USER_AGENT).is_some_and(|agent| {
        let agent = agent.as_bytes();
        agent.starts_with(b"Mozilla/") || agent.starts_with(b"AppleCoreMedia/")
    });
    (cross_site(headers) || browser && !headers.contains_key("sec-fetch-site"))
        .then(|| CROSS_SITE.into_response())
}

/// Whether a browser sent this request from a page on another origin: its
/// `Sec-Fetch-Site` is not same-origin, or its `Origin` is not the Host named.
/// Non-browser clients send neither header.
pub(crate) fn cross_site(headers: &HeaderMap) -> bool {
    let host = headers.get(header::HOST).and_then(|v| v.to_str().ok());
    headers
        .get("sec-fetch-site")
        .is_some_and(|v| !matches!(v.as_bytes(), b"same-origin" | b"none"))
        || headers.get(header::ORIGIN).is_some_and(|origin| {
            let authority = origin
                .to_str()
                .ok()
                .and_then(|o| o.split_once("://"))
                .map(|(_, authority)| authority);
            // "null" (sandboxed or file pages) and a missing Host never match.
            !authority
                .zip(host)
                .is_some_and(|(a, h)| a.eq_ignore_ascii_case(h))
        })
}

/// `localhost` or an IP literal (with an optional port).
fn local_host_name(host: &str) -> bool {
    localhost_or_ip(host, |_| true)
}

/// `localhost` or a loopback IP literal (with an optional port).
fn loopback_host_name(host: &str) -> bool {
    localhost_or_ip(host, |ip| ip.to_canonical().is_loopback())
}

fn localhost_or_ip(host: &str, ip_allowed: impl Fn(IpAddr) -> bool) -> bool {
    let Ok(authority) = host.parse::<axum::http::uri::Authority>() else {
        return false;
    };
    let name = authority.host();
    name.eq_ignore_ascii_case("localhost")
        || name
            .trim_start_matches('[')
            .trim_end_matches(']')
            .parse::<IpAddr>()
            .is_ok_and(ip_allowed)
}

/// A non-loopback peer on a router that takes management credentials only over
/// loopback (`local_control`).
pub(crate) fn remote_on_local_control(parts: &Parts) -> bool {
    parts.extensions.get::<LocalControl>().is_some() && !loopback_peer(parts)
}

/// `GET /metrics` from a non-loopback peer on a `local_control` router: allowed
/// with the management token in an `Authorization: Bearer` header (never a query
/// string or another header), so a LAN Prometheus can scrape the TV. That is the
/// console's admin token sent in cleartext on each scrape (documented in the
/// docs/http-api.md). Attempts share the console sign-in's per-client throttle
/// ([`Authenticator::guess_throttle`]), so the token cannot be guessed faster
/// through two surfaces. `None` for every other request, and for authenticators
/// without a shared throttle.
fn remote_scrape(auth: &Arc<dyn Authenticator>, parts: &Parts) -> Option<Result<(), Response>> {
    let authorization = parts.headers.get(header::AUTHORIZATION)?;
    if parts.method != Method::GET || parts.uri.path() != "/metrics" || auth.open() {
        return None;
    }
    auth.guess_throttle()?;
    // Only the Authorization header counts here.
    let mut probe = axum::http::Request::new(()).into_parts().0;
    probe.method = Method::GET;
    probe.uri = parts.uri.clone();
    probe
        .headers
        .insert(header::AUTHORIZATION, authorization.clone());
    Some(check_credential(auth, parts, &probe))
}

/// Each client address gets one sign-in attempt per this long (a rejected one
/// also waits this long to answer), so guessing a short token is limited to
/// about one try per second per device. Attempts that arrive sooner are refused
/// at once rather than queued, so they cannot pile up and hold connection slots.
pub(crate) const FAILED_LOGIN_DELAY: Duration = Duration::from_secs(1);
/// Most client addresses throttled at once: past this, clients without a
/// recent success share one attempt per [`FAILED_LOGIN_DELAY`] between them,
/// which keeps guessing slow and the map small.
pub(crate) const LOGIN_CLIENTS: usize = 64;
/// Clients that recently gave the right token, remembered so a flood of failing
/// addresses cannot lock them out (the oldest is forgotten first).
const TRUSTED_CLIENTS: usize = 16;

/// When each recent sign-in client may try again, keyed by address (an IPv6
/// client by its /64, since one host can pick any address in it).
///
/// A flood from more than [`LOGIN_CLIENTS`] failing addresses does not lock
/// everyone out: clients that recently gave the right token keep their own
/// per-client limit, and every other new client shares one attempt per
/// [`FAILED_LOGIN_DELAY`], so a newcomer with the right token still gets in
/// within a few seconds while the guess rate stays bounded. Clients behind one
/// NAT address (or one IPv6 /64) share a key, so one with a stale token can make
/// the others wait a second.
#[derive(Default)]
pub struct LoginThrottle(std::sync::Mutex<Throttled>);

#[derive(Default)]
pub(crate) struct Throttled {
    recent: HashMap<IpAddr, Instant>,
    trusted: Vec<(IpAddr, Instant)>,
    /// When the shared attempt for new clients past a full map is free again.
    overflow: Option<Instant>,
}

impl Throttled {
    /// Whether `client`, absent from `recent`, may try now. `Some(true)` takes
    /// the shared overflow attempt (its failure is not recorded per client).
    fn admit_new(&mut self, client: IpAddr, now: Instant) -> Option<bool> {
        if self.recent.len() >= LOGIN_CLIENTS {
            self.recent.retain(|_, until| *until > now);
        }
        if self.recent.len() < LOGIN_CLIENTS || self.trusted.iter().any(|t| t.0 == client) {
            return Some(false);
        }
        if self.overflow.is_some_and(|until| until > now) {
            return None;
        }
        self.overflow = Some(now + FAILED_LOGIN_DELAY);
        Some(true)
    }

    fn trust(&mut self, client: IpAddr, now: Instant) {
        self.recent.remove(&client);
        if let Some(entry) = self.trusted.iter_mut().find(|t| t.0 == client) {
            entry.1 = now;
        } else if self.trusted.len() < TRUSTED_CLIENTS {
            self.trusted.push((client, now));
        } else if let Some(oldest) = self.trusted.iter_mut().min_by_key(|t| t.1) {
            *oldest = (client, now);
        }
    }
}

impl LoginThrottle {
    /// Reserve an attempt for `client`, or `false` while its last one is recent
    /// (or too many clients are trying at once and the shared attempt is taken).
    #[cfg_attr(not(feature = "web-ui"), allow(dead_code))]
    pub(crate) fn try_begin(&self, client: IpAddr, now: Instant) -> bool {
        let Ok(mut throttled) = self.0.lock() else {
            return false;
        };
        match throttled.recent.get(&client) {
            Some(&until) if until > now => false,
            Some(_) => {
                throttled.recent.insert(client, now + FAILED_LOGIN_DELAY);
                true
            }
            None => match throttled.admit_new(client, now) {
                None => false,
                Some(true) => true,
                Some(false) => {
                    throttled.recent.insert(client, now + FAILED_LOGIN_DELAY);
                    true
                }
            },
        }
    }

    /// Check one credential for `client` with `verify`: `None` (and `verify` is
    /// not called) while the client's last failure is recent, or while too many
    /// clients are failing at once and the shared attempt is taken. A failure
    /// makes the client wait. The check runs under the lock, so a client's
    /// concurrent guesses get one answer per [`FAILED_LOGIN_DELAY`], while
    /// concurrent requests with the right token all pass (unlike
    /// [`LoginThrottle::try_begin`], nothing is reserved up front).
    pub(crate) fn check(
        &self,
        client: IpAddr,
        now: Instant,
        verify: impl FnOnce() -> bool,
    ) -> Option<bool> {
        let Ok(mut throttled) = self.0.lock() else {
            return None;
        };
        let overflow = match throttled.recent.get(&client) {
            Some(&until) if until > now => return None,
            Some(_) => false,
            None => throttled.admit_new(client, now)?,
        };
        if verify() {
            throttled.trust(client, now);
            Some(true)
        } else {
            if !overflow {
                throttled.recent.insert(client, now + FAILED_LOGIN_DELAY);
            }
            Some(false)
        }
    }

    /// A correct token: the client may sign in again at once (another tab).
    #[cfg_attr(not(feature = "web-ui"), allow(dead_code))]
    pub(crate) fn succeeded(&self, client: IpAddr) {
        if let Ok(mut throttled) = self.0.lock() {
            throttled.trust(client, Instant::now());
        }
    }

    /// The throttling key for a browser page on this host, by its `Origin`
    /// (which a page cannot set): a digest in the address space, which a
    /// loopback peer's own key (`127.0.0.1`, `::1`) never collides with.
    pub(crate) fn page(origin: Option<&HeaderValue>) -> IpAddr {
        let origin = origin.map_or(&b""[..], HeaderValue::as_bytes);
        let digest = ring::digest::digest(&ring::digest::SHA256, origin);
        let mut key = [0u8; 16];
        key.copy_from_slice(&digest.as_ref()[..16]);
        IpAddr::V6(Ipv6Addr::from(key))
    }

    /// The throttling key for a peer address.
    pub(crate) fn client(peer: Option<SocketAddr>) -> IpAddr {
        match peer.map(|peer| peer.ip().to_canonical()) {
            Some(IpAddr::V6(v6)) => {
                let mut octets = v6.octets();
                octets[8..].fill(0);
                IpAddr::V6(Ipv6Addr::from(octets))
            }
            Some(v4) => v4,
            // Without the peer address every client shares one key.
            None => IpAddr::V6(Ipv6Addr::UNSPECIFIED),
        }
    }
}

#[derive(Clone)]
pub(crate) struct LocalControl;

#[derive(Clone)]
pub(crate) struct LoopbackPeer(pub bool);

/// A query credential passed verification and is safe to forward into a playlist.
#[derive(Clone)]
pub(crate) struct PlaybackQuery(pub String);

/// Host names tokenless playback answers to besides IP addresses, `localhost`
/// and local-only names: the configured ones (a reverse proxy's or a dynamic
/// DNS name) and the host of the web console's playback origin, which the
/// console keeps current as its settings change. Clones share the console's
/// entry. Mounted with [`crate::with_playback_hosts`].
#[derive(Clone, Default)]
pub struct PlaybackHosts {
    configured: Arc<[String]>,
    console: Arc<std::sync::RwLock<Option<String>>>,
}

impl PlaybackHosts {
    pub fn new(hosts: impl IntoIterator<Item = String>) -> Self {
        let configured: Vec<String> = hosts
            .into_iter()
            .map(|host| normalize_host(&host))
            .filter(|host| !host.is_empty())
            .collect();
        Self {
            configured: configured.into(),
            console: Arc::default(),
        }
    }

    /// Also answer the host of `origin` (an `http(s)://host[:port]` origin), or
    /// stop answering the previous one with `None`.
    #[cfg_attr(not(feature = "web-ui"), allow(dead_code))]
    pub(crate) fn set_console_origin(&self, origin: Option<&str>) {
        let host = origin
            .and_then(|origin| url::Url::parse(origin).ok())
            .and_then(|url| url.host_str().map(normalize_host))
            .filter(|host| !host.is_empty());
        *self
            .console
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = host;
    }

    fn allows(&self, name: &str) -> bool {
        self.configured.iter().any(|host| host == name)
            || self
                .console
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .as_deref()
                == Some(name)
    }
}

fn normalize_host(host: &str) -> String {
    host.trim().trim_end_matches('.').to_ascii_lowercase()
}

/// Whether tokenless playback answers a request addressed to `host` (the Host
/// header). A rebinding attacker can present only a public DNS name it owns,
/// so IP literals, `localhost` and names only local resolution gives (a single
/// label; `.local`, `.lan`, `.home.arpa`, `.internal`, `.localhost`) are safe,
/// and so is any name the operator configured. The `/api/docs` page, also
/// served without a credential, answers the same names.
pub(crate) fn playback_host_allowed(host: &str, extra: Option<&PlaybackHosts>) -> bool {
    if local_host_name(host) {
        return true;
    }
    let Ok(authority) = host.parse::<axum::http::uri::Authority>() else {
        return false;
    };
    let name = authority.host().trim_end_matches('.').to_ascii_lowercase();
    !name.contains('.')
        || [".local", ".lan", ".home.arpa", ".internal", ".localhost"]
            .iter()
            .any(|suffix| name.ends_with(suffix))
        || extra.is_some_and(|hosts| hosts.allows(&name))
}

pub(crate) async fn require_playback(
    State(auth): State<Arc<dyn Authenticator>>,
    req: Request,
    next: Next,
) -> Response {
    let (mut parts, body) = req.into_parts();
    // Without a token, the Host name is all that tells a player from a page
    // that rebound its own name to this server.
    if auth.open()
        && let Some(host) = parts.headers.get(header::HOST)
        && !host
            .to_str()
            .is_ok_and(|host| playback_host_allowed(host, parts.extensions.get::<PlaybackHosts>()))
    {
        return crate::problem::Problem::new(
            StatusCode::FORBIDDEN,
            "host-not-allowed",
            "without a token, playback answers only to IP addresses, localhost, local names and names allowed with --allow-host",
        )
        .into_response();
    }
    if let Some(credential) = parts.uri.query().and_then(|query| {
        query.split('&').find_map(|part| {
            part.strip_prefix("playback=")
                .filter(|credential| auth.validate_playback(&parts, credential))
        })
    }) {
        parts
            .extensions
            .insert(PlaybackQuery(format!("playback={credential}")));
        let mut response = next.run(Request::from_parts(parts, body)).await;
        response
            .headers_mut()
            .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
        response.headers_mut().insert(
            header::REFERRER_POLICY,
            HeaderValue::from_static("no-referrer"),
        );
        return response;
    } else if remote_on_local_control(&parts) {
        // Remote peers on a loopback-control router get signed links only, so
        // the management token cannot be guessed here without the login throttle.
        return unauthorized();
    }
    // Elsewhere (LAN control, remote HTTPS) a remote header token is a guess.
    if let Err(response) = check_credential(&auth, &parts, &parts) {
        return response;
    }
    next.run(Request::from_parts(parts, body)).await
}

pub(crate) fn unauthorized() -> Response {
    let mut response = crate::problem::Problem::new(
        StatusCode::UNAUTHORIZED,
        "authentication-required",
        "a valid Seedpipe credential is required",
    )
    .into_response();
    response.headers_mut().insert(
        header::WWW_AUTHENTICATE,
        HeaderValue::from_static("Bearer realm=\"seedpipe\""),
    );
    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::Request as HttpRequest;

    fn parts(uri: &str, headers: &[(&str, &str)]) -> Parts {
        let mut b = HttpRequest::builder().uri(uri);
        for (k, v) in headers {
            b = b.header(*k, *v);
        }
        b.body(()).unwrap_or_default().into_parts().0
    }

    async fn playback_status(loopback: bool, token: &str) -> StatusCode {
        use tower::ServiceExt;
        let auth: Arc<dyn Authenticator> = Arc::new(TokenAuth::new("AURJ-78DD"));
        let app = axum::Router::new()
            .route("/stream", axum::routing::get(|| async { "ok" }))
            .route_layer(axum::middleware::from_fn_with_state(auth, require_playback))
            .layer(axum::Extension(LocalControl))
            .layer(axum::Extension(LoopbackPeer(loopback)));
        let request = HttpRequest::builder()
            .uri("/stream")
            .header("x-seedpipe-token", token)
            .body(axum::body::Body::empty())
            .unwrap_or_default();
        match app.oneshot(request).await {
            Ok(response) => response.status(),
            Err(never) => match never {},
        }
    }

    #[test]
    fn tokenless_playback_hosts() {
        let extra = PlaybackHosts::new(["Media.Example.org.".to_owned()]);
        let allowed = |host| playback_host_allowed(host, Some(&extra));
        for host in [
            "127.0.0.1:7373",
            "192.168.1.5:7373",
            "[fd00::1]:7373",
            "localhost:7373",
            "tvbox",
            "TVBox.local:7373",
            "nas.lan",
            "box.home.arpa.",
            "media.example.org:443",
            "MEDIA.example.org.",
        ] {
            assert!(allowed(host), "{host}");
        }
        for host in [
            "evil.example",
            "media.example.org.evil.example",
            "a b",
            "local.example.com",
        ] {
            assert!(!allowed(host), "{host}");
        }
        assert!(!playback_host_allowed("media.example.org", None));
        // The console's playback origin is answered too, as it changes.
        let console = extra.clone();
        assert!(!allowed("tv.example.net:7373"));
        console.set_console_origin(Some("http://TV.example.net:7373"));
        assert!(allowed("tv.example.net:7373"));
        console.set_console_origin(None);
        assert!(!allowed("tv.example.net:7373"));
        assert!(allowed("media.example.org"));
    }

    /// `GET /stream?temporary=true` adds a torrent, so it follows the rules of
    /// management, not of playback.
    #[test]
    fn adding_through_playback_is_management() {
        let refused = |auth: &dyn Authenticator, parts: &Parts| {
            add_refusal(auth, parts).map(|response| response.status().as_u16())
        };
        let token = TokenAuth::new("AURJ-78DD");
        let host = ("host", "127.0.0.1:7373");
        for headers in [
            &[][..],
            &[host],
            &[("host", "localhost")],
            &[("host", "[::1]:7373")],
            &[host, ("user-agent", "VLC/3.0.21 LibVLC/3.0.21")],
            // Typed into the address bar, or from seedpipe's own page.
            &[
                host,
                ("user-agent", "Mozilla/5.0"),
                ("sec-fetch-site", "none"),
            ],
            &[host, ("sec-fetch-site", "same-origin")],
        ] {
            assert_eq!(
                refused(&NoAuth, &parts("/stream", headers)),
                None,
                "{headers:?}"
            );
        }
        for headers in [
            &[host, ("sec-fetch-site", "cross-site")][..],
            &[host, ("sec-fetch-site", "same-site")],
            &[host, ("origin", "https://evil.example")],
            &[host, ("origin", "null")],
            &[host, ("user-agent", "Mozilla/5.0")],
            &[
                host,
                ("user-agent", "AppleCoreMedia/1.0.0.25A354 (Macintosh)"),
            ],
            // Browsers send no Sec-Fetch-Site to these.
            &[("host", "0.0.0.0:7373")],
            &[("host", "192.168.1.5:7373")],
            &[("host", "evil.example")],
        ] {
            let parts = parts("/stream", headers);
            assert_eq!(refused(&NoAuth, &parts), Some(403), "{headers:?}");
            // With a token the caller proved it holds it: no page does.
            assert_eq!(refused(&token, &parts), None, "{headers:?}");
        }
        let mut signed = parts("/stream", &[host]);
        signed
            .extensions
            .insert(PlaybackQuery("playback=a".to_owned()));
        assert_eq!(refused(&token, &signed), Some(401));
        assert_eq!(refused(&NoAuth, &signed), Some(401));
        let mut remote = parts("/stream", &[host]);
        remote.extensions.insert(LocalControl);
        remote.extensions.insert(LoopbackPeer(false));
        assert_eq!(refused(&token, &remote), Some(403));
        assert_eq!(refused(&NoAuth, &remote), Some(403));
        remote.extensions.insert(LoopbackPeer(true));
        assert_eq!(refused(&NoAuth, &remote), None);
        let mut listed = parts("/stream", &[host, ("origin", "https://app.example")]);
        listed.extensions.insert(crate::cors::AllowedOrigin);
        assert_eq!(refused(&NoAuth, &listed), None);
    }

    /// With `local_control`, a LAN peer cannot test management tokens on the
    /// playback routes, which have no login throttle.
    #[tokio::test]
    async fn remote_playback_ignores_header_tokens_on_local_control() {
        assert_eq!(playback_status(true, "AURJ-78DD").await, StatusCode::OK);
        assert_eq!(
            playback_status(true, "WRNG-0000").await,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            playback_status(false, "AURJ-78DD").await,
            StatusCode::UNAUTHORIZED
        );
    }

    async fn control_app() -> (seedpipe_engine::Engine, axum::Router) {
        let engine = seedpipe_engine::Engine::start(seedpipe_engine::EngineConfig {
            listen: None,
            dht: false,
            upnp: false,
            ..Default::default()
        })
        .await;
        let auth: Arc<dyn Authenticator> = Arc::new(TokenAuth::new("AURJ-78DD"));
        let app = crate::local_control(crate::router_with(engine.clone(), auth));
        (engine, app)
    }

    async fn scrape(
        loopback: bool,
        client: &str,
        uri: &str,
        headers: &[(&str, &str)],
    ) -> StatusCode {
        let (engine, app) = control_app().await;
        let status = scrape_on(app, loopback, client, uri, headers).await;
        engine.shutdown().await;
        status
    }

    async fn scrape_on(
        app: axum::Router,
        loopback: bool,
        client: &str,
        uri: &str,
        headers: &[(&str, &str)],
    ) -> StatusCode {
        use tower::ServiceExt;
        let peer: SocketAddr = client
            .parse()
            .unwrap_or_else(|_| SocketAddr::from(([0; 4], 0)));
        let app = app
            .layer(axum::Extension(LoopbackPeer(loopback)))
            .layer(axum::Extension(axum::extract::ConnectInfo(peer)));
        // `uri` may start with a method: "HEAD /metrics".
        let (method, uri) = uri.split_once(' ').unwrap_or(("GET", uri));
        let mut request = HttpRequest::builder().method(method).uri(uri);
        for (k, v) in headers {
            request = request.header(*k, *v);
        }
        let request = request.body(axum::body::Body::empty()).unwrap_or_default();
        match app.oneshot(request).await {
            Ok(response) => response.status(),
            Err(never) => match never {},
        }
    }

    /// On a `local_control` router (the TV) a LAN Prometheus may scrape
    /// `/metrics` with the token in an Authorization header; nothing else opens.
    #[tokio::test]
    async fn remote_metrics_scrape_needs_a_bearer_header() {
        let bearer = [("authorization", "Bearer AURJ-78DD")];
        let lan = "192.168.1.20:5000";
        assert_eq!(
            scrape(false, lan, "/metrics", &bearer).await,
            StatusCode::OK
        );
        assert_eq!(
            scrape(true, "127.0.0.1:1", "/metrics", &bearer).await,
            StatusCode::OK
        );
        assert_eq!(
            scrape(false, lan, "/metrics", &[]).await,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            scrape(false, lan, "/metrics", &[("x-seedpipe-token", "AURJ-78DD")]).await,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            scrape(false, lan, "/metrics?token=AURJ-78DD", &[]).await,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            scrape(false, lan, "/api/v1/status", &bearer).await,
            StatusCode::FORBIDDEN,
            "other management routes stay loopback-only"
        );
        assert_eq!(
            scrape(false, lan, "/api/v1/torrents", &bearer).await,
            StatusCode::FORBIDDEN
        );
        // Only exactly `GET /metrics`, so a later path or method change cannot
        // widen the exception unnoticed.
        // (Unrouted paths answer 404 before any credential is looked at.)
        for uri in ["HEAD /metrics", "POST /metrics", "/metrics/", "//metrics"] {
            let status = scrape(false, lan, uri, &bearer).await;
            assert!(
                matches!(status, StatusCode::FORBIDDEN | StatusCode::NOT_FOUND),
                "{uri}: {status}"
            );
        }
        // A query token never stands in for a wrong header.
        assert_eq!(
            scrape(
                false,
                lan,
                "/metrics?token=AURJ-78DD",
                &[("authorization", "Bearer WRNG-0000")]
            )
            .await,
            StatusCode::UNAUTHORIZED
        );
    }

    /// An open router on `local_control` never admits LAN peers, `/metrics`
    /// included (there is no token to check, so nothing to scrape with).
    #[tokio::test]
    async fn remote_metrics_scrape_stays_closed_without_a_token() {
        let engine = seedpipe_engine::Engine::start(seedpipe_engine::EngineConfig {
            listen: None,
            dht: false,
            upnp: false,
            ..Default::default()
        })
        .await;
        let app = crate::local_control(crate::router_with(engine.clone(), Arc::new(NoAuth)));
        let lan = "192.168.1.20:5000";
        for headers in [&[][..], &[("authorization", "Bearer anything")][..]] {
            assert_eq!(
                scrape_on(app.clone(), false, lan, "/metrics", headers).await,
                StatusCode::FORBIDDEN
            );
        }
        engine.shutdown().await;
    }

    /// Wrong tokens are throttled per client, with the throttle the console
    /// sign-in uses (one per credential, see `guess_throttle`).
    #[tokio::test]
    async fn remote_metrics_guesses_are_throttled() {
        let (engine, app) = control_app().await;
        let wrong = [("authorization", "Bearer WRNG-0000")];
        let right = [("authorization", "Bearer AURJ-78DD")];
        let (a, b) = ("10.0.0.5:1", "10.0.0.6:1");
        assert_eq!(
            scrape_on(app.clone(), false, a, "/metrics", &wrong).await,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            scrape_on(app.clone(), false, a, "/metrics", &right).await,
            StatusCode::TOO_MANY_REQUESTS
        );
        assert_eq!(
            scrape_on(app.clone(), false, b, "/metrics", &right).await,
            StatusCode::OK
        );
        assert_eq!(
            scrape_on(app, false, b, "/metrics", &right).await,
            StatusCode::OK
        );
        engine.shutdown().await;
    }

    /// A wrong scrape uses up the client's console sign-in attempt too.
    #[tokio::test]
    async fn remote_metrics_shares_the_sign_in_throttle() {
        let (engine, _) = control_app().await;
        let token = Arc::new(TokenAuth::new("AURJ-78DD"));
        let auth: Arc<dyn Authenticator> = token.clone();
        let app = crate::local_control(crate::router_with(engine.clone(), auth));
        let wrong = [("authorization", "Bearer WRNG-0000")];
        let client: SocketAddr = "10.0.0.7:1"
            .parse()
            .unwrap_or_else(|_| SocketAddr::from(([0; 4], 0)));
        assert_eq!(
            scrape_on(app, false, "10.0.0.7:1", "/metrics", &wrong).await,
            StatusCode::UNAUTHORIZED
        );
        let throttle = token.guess_throttle();
        assert!(
            throttle
                .is_some_and(|t| !t.try_begin(LoginThrottle::client(Some(client)), Instant::now()))
        );
        engine.shutdown().await;
    }

    /// Without `local_control` (LAN control on the TV or the daemon), the API
    /// answers LAN peers that send the token in a header; query tokens and
    /// missing credentials are refused.
    #[tokio::test]
    async fn lan_control_admits_header_tokens_only() {
        let engine = seedpipe_engine::Engine::start(seedpipe_engine::EngineConfig {
            listen: None,
            dht: false,
            upnp: false,
            ..Default::default()
        })
        .await;
        let auth: Arc<dyn Authenticator> = Arc::new(TokenAuth::new("AURJ-78DD"));
        let app = crate::router_with(engine.clone(), auth);
        let torrents = "/api/v1/torrents";
        let (a, b, c) = (
            "192.168.1.20:5000",
            "192.168.1.21:5000",
            "192.168.1.22:5000",
        );
        let bearer = [("authorization", "Bearer AURJ-78DD")];
        assert_eq!(
            scrape_on(app.clone(), false, a, torrents, &bearer).await,
            StatusCode::OK
        );
        // Correct tokens are never throttled, however close together.
        assert_eq!(
            scrape_on(app.clone(), false, a, torrents, &bearer).await,
            StatusCode::OK
        );
        assert_eq!(
            scrape_on(
                app.clone(),
                false,
                a,
                torrents,
                &[("x-seedpipe-token", "AURJ-78DD")]
            )
            .await,
            StatusCode::OK
        );
        assert_eq!(
            scrape_on(app.clone(), false, a, torrents, &[]).await,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            scrape_on(
                app.clone(),
                false,
                a,
                "/api/v1/torrents?token=AURJ-78DD",
                &[]
            )
            .await,
            StatusCode::UNAUTHORIZED
        );
        // Requests without a credential are not guesses: the client is not held up.
        assert_eq!(
            scrape_on(app.clone(), false, a, torrents, &bearer).await,
            StatusCode::OK
        );
        // A wrong token makes that client wait, even with the right one next.
        let wrong = [("authorization", "Bearer WRNG-0000")];
        assert_eq!(
            scrape_on(app.clone(), false, b, torrents, &wrong).await,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            scrape_on(app.clone(), false, b, torrents, &bearer).await,
            StatusCode::TOO_MANY_REQUESTS
        );
        assert_eq!(
            scrape_on(app.clone(), false, b, "/metrics", &bearer).await,
            StatusCode::TOO_MANY_REQUESTS,
            "one throttle for every route"
        );
        // Playback routes take header tokens too, under the same throttle.
        let stream = "/stream/0000000000000000000000000000000000000000/0";
        assert_eq!(
            scrape_on(app.clone(), false, b, stream, &bearer).await,
            StatusCode::TOO_MANY_REQUESTS
        );
        assert_eq!(
            scrape_on(app.clone(), false, c, stream, &wrong).await,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            scrape_on(app.clone(), false, c, torrents, &bearer).await,
            StatusCode::TOO_MANY_REQUESTS
        );
        // Loopback clients (the CLI, the TV app) are never throttled.
        let local = "127.0.0.1:1";
        assert_eq!(
            scrape_on(app.clone(), true, local, torrents, &wrong).await,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            scrape_on(app.clone(), true, local, torrents, &bearer).await,
            StatusCode::OK
        );
        engine.shutdown().await;
    }

    /// NEW-SEC-2: a web page on this host (a cross-site request over
    /// loopback, as `--cors-origin '*'` lets through) guesses at most once per
    /// delay, per page origin; another page with the token is not held up,
    /// and the CLI (no Origin) is never throttled.
    #[tokio::test]
    async fn cross_site_loopback_guesses_are_throttled_per_origin() {
        let (engine, _) = control_app().await;
        let auth: Arc<dyn Authenticator> = Arc::new(TokenAuth::new("AURJ-78DD"));
        let app = crate::router_with(engine.clone(), auth);
        let local = "127.0.0.1:1";
        let status = "/api/v1/status";
        let page = |origin, token| {
            [
                ("host", "127.0.0.1:7373"),
                ("origin", origin),
                ("x-seedpipe-token", token),
            ]
        };
        let evil = page("https://evil.example", "WRNG-0000");
        assert_eq!(
            scrape_on(app.clone(), true, local, status, &evil).await,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            scrape_on(app.clone(), true, local, status, &evil).await,
            StatusCode::TOO_MANY_REQUESTS
        );
        let lampa = page("http://lampa.mx", "AURJ-78DD");
        assert_eq!(
            scrape_on(app.clone(), true, local, status, &lampa).await,
            StatusCode::OK
        );
        let null = page("null", "WRNG-0000");
        assert_eq!(
            scrape_on(app.clone(), true, local, status, &null).await,
            StatusCode::UNAUTHORIZED
        );
        let cli = [("x-seedpipe-token", "WRNG-0000")];
        for _ in 0..2 {
            assert_eq!(
                scrape_on(app.clone(), true, local, status, &cli).await,
                StatusCode::UNAUTHORIZED
            );
        }
        engine.shutdown().await;
    }

    /// The API's guesses and the console sign-in share one per-client limit.
    #[tokio::test]
    async fn lan_control_guesses_share_the_sign_in_throttle() {
        let (engine, _) = control_app().await;
        let token = Arc::new(TokenAuth::new("AURJ-78DD"));
        let auth: Arc<dyn Authenticator> = token.clone();
        let app = crate::router_with(engine.clone(), auth);
        let client: SocketAddr = "10.0.0.8:1"
            .parse()
            .unwrap_or_else(|_| SocketAddr::from(([0; 4], 0)));
        assert_eq!(
            scrape_on(
                app,
                false,
                "10.0.0.8:1",
                "/api/v1/status",
                &[("x-seedpipe-token", "WRNG-0000")]
            )
            .await,
            StatusCode::UNAUTHORIZED
        );
        let throttle = token.guess_throttle();
        assert!(
            throttle
                .is_some_and(|t| !t.try_begin(LoginThrottle::client(Some(client)), Instant::now()))
        );
        engine.shutdown().await;
    }

    #[test]
    fn throttle_check_answers_once_per_delay() {
        let throttle = LoginThrottle::default();
        let client = LoginThrottle::client("10.1.1.1:1".parse().ok());
        let now = Instant::now();
        assert_eq!(throttle.check(client, now, || true), Some(true));
        assert_eq!(throttle.check(client, now, || true), Some(true));
        assert_eq!(throttle.check(client, now, || false), Some(false));
        let mut called = false;
        assert_eq!(
            throttle.check(client, now, || {
                called = true;
                true
            }),
            None
        );
        assert!(!called, "a waiting client's credential is not checked");
        assert_eq!(
            throttle.check(client, now + FAILED_LOGIN_DELAY, || true),
            Some(true)
        );
        // Past LOGIN_CLIENTS failing clients, a client that gave the right token
        // keeps its own limit, and new clients share one attempt per delay.
        let good = LoginThrottle::client("10.9.0.1:1".parse().ok());
        assert_eq!(throttle.check(good, now, || true), Some(true));
        let flood = |at: Instant| {
            for i in 0..LOGIN_CLIENTS {
                let other = LoginThrottle::client(Some(SocketAddr::from(([10, 2, 0, i as u8], 1))));
                let _ = throttle.check(other, at, || false);
            }
        };
        flood(now);
        assert_eq!(throttle.check(good, now, || true), Some(true));
        let guess = LoginThrottle::client("10.3.0.9:1".parse().ok());
        assert_eq!(
            throttle.check(guess, now, || false),
            Some(false),
            "the shared attempt"
        );
        let late = LoginThrottle::client("10.3.0.1:1".parse().ok());
        let mut called = false;
        assert_eq!(
            throttle.check(late, now, || {
                called = true;
                true
            }),
            None
        );
        assert!(!called);
        assert_eq!(
            throttle.check(guess, now, || false),
            None,
            "one shared attempt per delay"
        );
        // A second later the flood goes on, and the shared attempt goes to
        // whoever asks first: here the right token, which is then trusted.
        let next = now + FAILED_LOGIN_DELAY;
        flood(next);
        assert_eq!(throttle.check(late, next, || true), Some(true));
        assert_eq!(throttle.check(guess, next, || false), None);
        assert_eq!(throttle.check(late, next, || true), Some(true));
        assert_eq!(throttle.check(good, next, || true), Some(true));
        // The map stays bounded, since shared-attempt failures are not recorded.
        let recent = throttle
            .0
            .lock()
            .map(|t| t.recent.len())
            .unwrap_or(usize::MAX);
        assert!(recent <= LOGIN_CLIENTS, "{recent}");
    }

    #[test]
    fn trusted_clients_are_bounded_and_the_oldest_goes() {
        let throttle = LoginThrottle::default();
        let now = Instant::now();
        for i in 0..=TRUSTED_CLIENTS {
            let client = LoginThrottle::client(Some(SocketAddr::from(([10, 4, 0, i as u8], 1))));
            assert_eq!(
                throttle.check(client, now + FAILED_LOGIN_DELAY * i as u32, || true),
                Some(true)
            );
        }
        let trusted = throttle
            .0
            .lock()
            .map(|t| t.trusted.clone())
            .unwrap_or_default();
        assert_eq!(trusted.len(), TRUSTED_CLIENTS);
        assert!(
            !trusted
                .iter()
                .any(|t| t.0 == LoginThrottle::client("10.4.0.0:1".parse().ok()))
        );
    }

    #[test]
    fn token_sources() {
        let a = TokenAuth::new("s3cr3t+/");
        assert!(a.allow(&parts("/x", &[("authorization", "Bearer s3cr3t+/")])));
        assert!(a.allow(&parts("/x", &[("x-seedpipe-token", "s3cr3t+/")])));
        assert!(!a.allow(&parts("/x?a=1&token=s3cr3t%2B%2F", &[])));
        assert!(!a.allow(&parts("/x?token=s3cr3t", &[])));
        assert!(!a.allow(&parts("/x", &[("authorization", "Basic s3cr3t+/")])));
        assert!(!a.allow(&parts("/x", &[])));
        assert!(!a.allow(&parts("/x?token=%", &[])));
    }

    #[test]
    fn rejects_expired_playback() {
        let auth = TokenAuth::new("secret");
        let hash = Id20::new([1; 20]);
        let signed = signed_data(hash, "0", 1);
        let Some(key) = auth.playback_key.as_ref() else {
            panic!("no signing key")
        };
        let tag = hex::encode(hmac::sign(key, signed.as_bytes()).as_ref());
        assert!(!auth.validate_playback(
            &parts(&format!("/stream/{}/0", hash.as_string()), &[]),
            &format!("1.0.{tag}")
        ));
    }

    #[test]
    fn a_file_credential_covers_its_subtitle_webvtt_only() {
        let auth = TokenAuth::new("secret");
        let hash = Id20::new([2; 20]);
        let query = auth
            .playback_query(hash, Some(FileIdx(3)), 60)
            .unwrap()
            .unwrap();
        let credential = query.strip_prefix("playback=").unwrap();
        let at = |path: &str| {
            auth.validate_playback(
                &parts(&format!("/stream/{}/{path}", hash.as_string()), &[]),
                credential,
            )
        };
        assert!(at("3.vtt") && at("3/Movie.en.srt"));
        assert!(!at("4.vtt") && !at("3.vtt.vtt") && !at("x.vtt"));
    }
}
