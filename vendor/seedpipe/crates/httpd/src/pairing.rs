//! One-time pairing codes (DESIGN §11, "Pairing"): a device that holds the
//! management token issues a short code, and a phone redeems it once, within
//! a few minutes, for a console session or the token itself, so nobody types a
//! long token on a phone keyboard.
//!
//! A code is 8 Crockford base32 characters (40 bits) shown as `XXXX-XXXX`.
//! Only one is live at a time: issuing another replaces it. It is burnt by its
//! first successful use, by [`PAIRING_CODE_TTL`], or by [`MAX_FAILURES`] wrong
//! guesses in total; each client also gets one guess per second, so guessing
//! a live code is hopeless rather than slow.

use std::{
    net::{IpAddr, SocketAddr},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use axum::{
    Json, Router,
    extract::{ConnectInfo, Extension, State, rejection::JsonRejection},
    http::{StatusCode, header, request::Parts},
    response::{IntoResponse, Response},
    routing::post,
};
use serde::{Deserialize, Serialize};

use crate::{
    Authenticator,
    auth::{LoginThrottle, remote_on_local_control},
    problem::Problem,
};

/// How long a code stays redeemable.
pub const PAIRING_CODE_TTL: Duration = Duration::from_secs(300);
/// Wrong guesses, from all clients together, that burn the live code.
pub const MAX_FAILURES: u8 = 5;
const CODE_LEN: usize = 8;
/// Crockford's base32: no I, L, O or U, so a code read aloud or typed is
/// unambiguous ([`normalize`] maps the look-alikes).
const ALPHABET: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";

/// The live code and the token it stands for.
pub struct Pairing {
    token: String,
    /// The HTTPS listener's port and its self-signed certificate's SHA-256
    /// (hex), told to whoever holds a code so a client can pin it.
    pinned_https: Option<(u16, String)>,
    live: Mutex<Option<Live>>,
    throttle: LoginThrottle,
}

struct Live {
    code: [u8; CODE_LEN],
    expires: Instant,
    failures: u8,
}

/// A freshly issued code, for display.
#[derive(Debug, Serialize)]
pub struct IssuedCode {
    /// `XXXX-XXXX`.
    pub code: String,
    pub expires_in_secs: u64,
    /// The port of an HTTPS listener with a self-signed certificate.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub https_port: Option<u16>,
    /// That certificate's SHA-256 fingerprint, lowercase hex, to pin.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tls_fingerprint: Option<String>,
}

/// The outcome of one redemption attempt.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Redeemed {
    Accepted,
    /// Wrong, expired, already used or none issued: the caller cannot tell.
    Rejected,
    /// This client guessed less than a second ago.
    Throttled,
}

impl Pairing {
    /// Codes that redeem to `token` (the management token).
    pub fn new(token: impl Into<String>) -> Self {
        Self {
            token: token.into(),
            pinned_https: None,
            live: Mutex::new(None),
            throttle: LoginThrottle::default(),
        }
    }

    /// Name an HTTPS listener on `port` whose self-signed certificate has the
    /// SHA-256 `fingerprint` (hex) in every issued code.
    pub fn with_pinned_https(mut self, port: u16, fingerprint: String) -> Self {
        self.pinned_https = Some((port, fingerprint));
        self
    }

    /// Replace the live code with a new one; `None` without a random source.
    pub fn issue(&self) -> Option<IssuedCode> {
        self.issue_at(Instant::now())
    }

    fn issue_at(&self, now: Instant) -> Option<IssuedCode> {
        let code = random_symbols()?;
        *self.live.lock().unwrap_or_else(|e| e.into_inner()) = Some(Live {
            code,
            expires: now + PAIRING_CODE_TTL,
            failures: 0,
        });
        Some(IssuedCode {
            code: grouped(&code),
            expires_in_secs: PAIRING_CODE_TTL.as_secs(),
            https_port: self.pinned_https.as_ref().map(|(port, _)| *port),
            tls_fingerprint: self.pinned_https.as_ref().map(|(_, fp)| fp.clone()),
        })
    }

    /// The token a redeemed code stands for.
    pub(crate) fn token(&self) -> &str {
        &self.token
    }

    /// Redeem `given` for `peer` (its throttle key is the address, an IPv6
    /// client by its /64).
    pub(crate) fn redeem(&self, peer: Option<SocketAddr>, given: &str) -> Redeemed {
        self.redeem_at(LoginThrottle::client(peer), given, Instant::now())
    }

    fn redeem_at(&self, client: IpAddr, given: &str, now: Instant) -> Redeemed {
        let given = normalize(given);
        match self.throttle.check(client, now, || self.check(given, now)) {
            Some(true) => Redeemed::Accepted,
            Some(false) => Redeemed::Rejected,
            None => Redeemed::Throttled,
        }
    }

    /// Whether `given` is the live code; a match burns it, and so does the
    /// [`MAX_FAILURES`]th miss or expiry.
    fn check(&self, given: Option<[u8; CODE_LEN]>, now: Instant) -> bool {
        let mut live = self.live.lock().unwrap_or_else(|e| e.into_inner());
        let Some(current) = live.as_mut() else {
            return false;
        };
        if now >= current.expires {
            *live = None;
            return false;
        }
        // Constant time in the code's content.
        let matches = given.is_some_and(|given| {
            given
                .iter()
                .zip(&current.code)
                .fold(0u8, |acc, (a, b)| acc | (a ^ b))
                == 0
        });
        if matches {
            *live = None;
        } else {
            current.failures += 1;
            if current.failures >= MAX_FAILURES {
                *live = None;
            }
        }
        matches
    }
}

/// [`CODE_LEN`] random symbols of [`ALPHABET`]; `None` without a random source.
fn random_symbols() -> Option<[u8; CODE_LEN]> {
    let random = crate::random_secret()?;
    let mut code = [0u8; CODE_LEN];
    for (slot, byte) in code.iter_mut().zip(random) {
        *slot = ALPHABET[usize::from(byte & 31)];
    }
    Some(code)
}

/// `XXXX-XXXX`.
fn grouped(code: &[u8; CODE_LEN]) -> String {
    let text = String::from_utf8_lossy(code);
    format!("{}-{}", &text[..4], &text[4..])
}

/// A random `XXXX-XXXX` (40 bits, as a pairing code and the TV app's token),
/// to suggest as a management token; `None` without a random source. The
/// per-client sign-in throttle makes 40 bits enough for a token other devices
/// send directly, though not behind a reverse proxy, where every client is
/// loopback and unthrottled.
pub fn random_short_token() -> Option<String> {
    random_symbols().map(|code| grouped(&code))
}

/// A code as typed: case, dashes and spaces ignored, and Crockford's
/// look-alikes mapped (O to 0, I and L to 1). `None` unless it is 8 symbols.
fn normalize(given: &str) -> Option<[u8; CODE_LEN]> {
    let mut code = [0u8; CODE_LEN];
    let mut len = 0;
    for c in given.bytes() {
        let c = match c.to_ascii_uppercase() {
            b'-' | b' ' => continue,
            b'O' => b'0',
            b'I' | b'L' => b'1',
            c if ALPHABET.contains(&c) => c,
            _ => return None,
        };
        *code.get_mut(len)? = c;
        len += 1;
    }
    (len == CODE_LEN).then_some(code)
}

#[derive(Clone)]
struct PairingState {
    pairing: Arc<Pairing>,
}

#[derive(Deserialize)]
struct RedeemBody {
    code: String,
}

/// Mount `POST /api/v1/pairing` (issue a code; management, behind `auth`) and
/// `POST /api/v1/pairing/redeem` (exchange a code for the token; no
/// credential, but only where remote management is allowed: a `local_control`
/// listener refuses other devices, as for the rest of the API).
pub fn with_pairing_api(
    router: Router,
    auth: Arc<dyn Authenticator>,
    pairing: Arc<Pairing>,
) -> Router {
    let state = PairingState { pairing };
    let issue = crate::protect(Router::new().route("/api/v1/pairing", post(issue)), auth)
        .with_state(state.clone());
    let redeem = Router::new()
        .route("/api/v1/pairing/redeem", post(redeem))
        .with_state(state);
    router.merge(issue).merge(redeem)
}

async fn issue(State(state): State<PairingState>) -> Response {
    match state.pairing.issue() {
        Some(code) => (
            StatusCode::CREATED,
            [(header::CACHE_CONTROL, "no-store")],
            Json(code),
        )
            .into_response(),
        None => Problem::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "no-random-source",
            "the server could not generate a pairing code",
        )
        .into_response(),
    }
}

async fn redeem(
    State(state): State<PairingState>,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    parts: Parts,
    body: Result<Json<RedeemBody>, JsonRejection>,
) -> Response {
    if remote_on_local_control(&parts) {
        return Problem::new(
            StatusCode::FORBIDDEN,
            "local-control-only",
            "use a loopback connection or authenticated HTTPS for management",
        )
        .into_response();
    }
    let Ok(Json(body)) = body else {
        return Problem::new(
            StatusCode::BAD_REQUEST,
            "invalid-pairing-request",
            "send a JSON object with the pairing code as \"code\"",
        )
        .into_response();
    };
    let peer = peer.map(|Extension(ConnectInfo(addr))| addr);
    match state.pairing.redeem(peer, &body.code) {
        Redeemed::Accepted => (
            [(header::CACHE_CONTROL, "no-store")],
            Json(serde_json::json!({ "token": state.pairing.token() })),
        )
            .into_response(),
        Redeemed::Rejected => Problem::new(
            StatusCode::FORBIDDEN,
            "pairing-code-invalid",
            "the pairing code is wrong, used or expired; issue a new one",
        )
        .into_response(),
        Redeemed::Throttled => Problem::new(
            StatusCode::TOO_MANY_REQUESTS,
            "too-many-attempts",
            "wait a second before trying another code",
        )
        .with_retry_after("1")
        .into_response(),
    }
}

#[cfg(test)]
mod tests {
    use std::net::Ipv4Addr;

    use super::*;

    const A: IpAddr = IpAddr::V4(Ipv4Addr::new(192, 168, 1, 20));
    const B: IpAddr = IpAddr::V4(Ipv4Addr::new(192, 168, 1, 21));

    fn issued(pairing: &Pairing, now: Instant) -> String {
        pairing.issue_at(now).map(|c| c.code).unwrap_or_default()
    }

    #[test]
    fn codes_are_eight_crockford_symbols_in_two_groups() {
        let pairing = Pairing::new("t");
        let code = issued(&pairing, Instant::now());
        assert_eq!(code.len(), 9);
        assert_eq!(code.as_bytes()[4], b'-');
        assert!(
            code.bytes()
                .filter(|&c| c != b'-')
                .all(|c| ALPHABET.contains(&c))
        );
    }

    #[test]
    fn suggested_tokens_have_the_pairing_code_shape() {
        let token = random_short_token().expect("random source");
        assert_eq!(token.len(), 9);
        assert_eq!(token.as_bytes()[4], b'-');
        assert!(
            token
                .bytes()
                .filter(|&c| c != b'-')
                .all(|c| ALPHABET.contains(&c))
        );
        assert_ne!(token, random_short_token().expect("random source"));
    }

    #[test]
    fn typed_codes_ignore_case_dashes_and_look_alikes() {
        assert_eq!(normalize("abcd-efgh"), normalize("ABCDEFGH"));
        assert_eq!(normalize("o0il-1234"), normalize("0011 1234"));
        assert_eq!(normalize("ABCDEFG"), None);
        assert_eq!(normalize("ABCDEFGHJ"), None);
        assert_eq!(normalize("ABCDEFGU"), None);
    }

    #[test]
    fn codes_name_a_pinned_https_listener_when_there_is_one() {
        let pinned = Pairing::new("t").with_pinned_https(8443, "ab".repeat(32));
        let issued = pinned
            .issue()
            .map(|c| serde_json::to_value(c).unwrap_or_default());
        let issued = issued.unwrap_or_default();
        assert_eq!(issued["https_port"], 8443);
        assert_eq!(issued["tls_fingerprint"], "ab".repeat(32));
        let bare = Pairing::new("t")
            .issue()
            .map(|c| serde_json::to_value(c).unwrap_or_default());
        assert!(bare.is_some_and(|v| v.get("https_port").is_none()));
    }

    #[test]
    fn a_code_works_once() {
        let pairing = Pairing::new("t");
        let now = Instant::now();
        let code = issued(&pairing, now);
        assert_eq!(
            pairing.redeem_at(A, &code.to_lowercase(), now),
            Redeemed::Accepted
        );
        let later = now + Duration::from_secs(2);
        assert_eq!(pairing.redeem_at(A, &code, later), Redeemed::Rejected);
    }

    #[test]
    fn a_code_expires() {
        let pairing = Pairing::new("t");
        let now = Instant::now();
        let code = issued(&pairing, now);
        let late = now + PAIRING_CODE_TTL;
        assert_eq!(pairing.redeem_at(A, &code, late), Redeemed::Rejected);
    }

    #[test]
    fn a_new_code_replaces_the_old_one() {
        let pairing = Pairing::new("t");
        let now = Instant::now();
        let old = issued(&pairing, now);
        let new = issued(&pairing, now);
        if old != new {
            assert_eq!(pairing.redeem_at(A, &old, now), Redeemed::Rejected);
        }
        let later = now + Duration::from_secs(2);
        assert_eq!(pairing.redeem_at(A, &new, later), Redeemed::Accepted);
    }

    async fn call(
        app: &Router,
        method: &str,
        uri: &str,
        headers: &[(&str, &str)],
        body: &str,
    ) -> (StatusCode, String) {
        use tower::ServiceExt;
        let mut request = axum::http::Request::builder().method(method).uri(uri);
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let request = request
            .header(header::CONTENT_TYPE, "application/json")
            .body(axum::body::Body::from(body.to_owned()))
            .unwrap_or_default();
        let response = match app.clone().oneshot(request).await {
            Ok(response) => response,
            Err(never) => match never {},
        };
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap_or_default();
        (status, String::from_utf8_lossy(&body).into_owned())
    }

    #[tokio::test]
    async fn the_api_issues_with_the_token_and_redeems_once_for_it() {
        let auth: Arc<dyn Authenticator> = Arc::new(crate::TokenAuth::new("s3cret"));
        let app = with_pairing_api(Router::new(), auth, Arc::new(Pairing::new("s3cret")))
            .layer(Extension(crate::auth::LoopbackPeer(true)));
        let (status, _) = call(&app, "POST", "/api/v1/pairing", &[], "").await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let bearer = [("authorization", "Bearer s3cret")];
        let (status, body) = call(&app, "POST", "/api/v1/pairing", &bearer, "").await;
        assert_eq!(status, StatusCode::CREATED);
        let issued: serde_json::Value = serde_json::from_str(&body).unwrap_or_default();
        assert_eq!(issued["expires_in_secs"], 300);
        let code = issued["code"].as_str().unwrap_or_default();
        let redeem = serde_json::json!({ "code": code }).to_string();
        let (status, body) = call(&app, "POST", "/api/v1/pairing/redeem", &[], &redeem).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, r#"{"token":"s3cret"}"#);
        tokio::time::sleep(Duration::from_millis(1100)).await;
        let (status, body) = call(&app, "POST", "/api/v1/pairing/redeem", &[], &redeem).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert!(body.contains("pairing-code-invalid"));
        let (status, _) = call(&app, "POST", "/api/v1/pairing/redeem", &[], "{}").await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    /// Where the API takes management from loopback only, other devices cannot
    /// redeem a code for the token either.
    #[tokio::test]
    async fn redeeming_follows_local_control() {
        let auth: Arc<dyn Authenticator> = Arc::new(crate::TokenAuth::new("s3cret"));
        let pairing = Arc::new(Pairing::new("s3cret"));
        let app = crate::local_control(with_pairing_api(Router::new(), auth, pairing.clone()))
            .layer(Extension(crate::auth::LoopbackPeer(false)));
        let code = pairing.issue().map(|c| c.code).unwrap_or_default();
        let redeem = serde_json::json!({ "code": code }).to_string();
        let (status, body) = call(&app, "POST", "/api/v1/pairing/redeem", &[], &redeem).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert!(body.contains("local-control-only"));
    }

    #[test]
    fn guesses_are_throttled_per_client_and_burn_the_code() {
        let pairing = Pairing::new("t");
        let now = Instant::now();
        let code = issued(&pairing, now);
        let wrong = if code.starts_with('0') {
            "1111-1111"
        } else {
            "0000-0000"
        };
        assert_eq!(pairing.redeem_at(A, wrong, now), Redeemed::Rejected);
        assert_eq!(pairing.redeem_at(A, &code, now), Redeemed::Throttled);
        // Other clients guess on their own clock, but share the code's budget.
        let mut at = now;
        for _ in 1..MAX_FAILURES {
            at += Duration::from_secs(2);
            assert_eq!(pairing.redeem_at(B, wrong, at), Redeemed::Rejected);
        }
        at += Duration::from_secs(2);
        assert_eq!(pairing.redeem_at(A, &code, at), Redeemed::Rejected, "burnt");
    }
}
