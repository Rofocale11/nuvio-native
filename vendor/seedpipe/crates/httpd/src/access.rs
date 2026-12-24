//! Access requests (DESIGN §11, "Access requests"): an app such as Lampa on a
//! TV asks for the management token, and whoever already manages the server
//! allows it with one press, so nobody types a token with a remote control.
//!
//! The app gets a secret to collect the answer with and a two-digit number to
//! show; the prompt shows the same number, so a request made by somebody else
//! at that moment is not allowed by mistake. Asking needs no credential and
//! gives nothing by itself: the token leaves only after a signed-in console,
//! the TV app or the CLI allows that request, and only to the holder of its
//! secret. Requests live in memory for [`ACCESS_REQUEST_TTL`], a few at a time.
//!
//! On the TV ([`AccessRequests::opening`]) allowing also turns on what the app
//! needs to use the token: web apps (CORS) and, for an app on another device,
//! control from the network. Elsewhere those stay the operator's options.

use std::{
    net::{IpAddr, SocketAddr},
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use axum::{
    Json, Router,
    extract::{ConnectInfo, DefaultBodyLimit, Extension, Path, Request, State},
    http::{HeaderMap, StatusCode, header, request::Parts},
    middleware::Next,
    response::{IntoResponse, Response},
    routing::{delete, get, post},
};
use serde::{Deserialize, Serialize};

use crate::{
    Authenticator, CorsOrigins,
    auth::{
        LOCAL_CONTROL_ONLY, LocalControl, LoginThrottle, loopback_peer, remote_on_local_control,
    },
    problem::Problem,
};

/// How long a request waits for an answer, and an answer for its app.
pub const ACCESS_REQUEST_TTL: Duration = Duration::from_secs(300);
/// How long a denied app must wait before it may ask again.
const DENIED_WAIT: Duration = Duration::from_secs(30);
/// How long a device waits to ask again while its last request is unanswered,
/// so that asking over and over does not bring up question after question.
const ASK_AGAIN_WAIT: Duration = Duration::from_secs(10);
/// Requests kept at once from other devices, and as many from this one, so
/// that the network cannot keep an app here from asking; and those of one device.
const MAX_REQUESTS: usize = 8;
const MAX_PER_CLIENT: usize = 2;
/// Longest app name and origin shown, in characters.
const MAX_NAME: usize = 40;
const MAX_ORIGIN: usize = 120;
/// More than any request body here needs.
const MAX_BODY: usize = 1024;

const ASK: &str = "/api/v1/access/ask";
const CLAIM: &str = "/api/v1/access/claim";

/// The requests waiting for an answer, and the token an allowed one gets.
pub struct AccessRequests {
    token: String,
    /// Allowing a request turns on what the app needs ([`Self::opening`]).
    opens: bool,
    web_apps: AtomicBool,
    lan_control: AtomicBool,
    entries: Mutex<Vec<Entry>>,
}

struct Entry {
    id: String,
    secret: String,
    code: u8,
    name: String,
    origin: Option<String>,
    /// The peer's address, and its key (an IPv6 peer's /64).
    address: Option<IpAddr>,
    client: IpAddr,
    local: bool,
    answer: Answer,
    asked: Instant,
    expires: Instant,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Answer {
    Pending,
    Allowed,
    Denied,
}

/// Who asks, as the server sees it.
struct Asker {
    address: Option<IpAddr>,
    client: IpAddr,
    /// On this machine, so its token works without control from the network.
    local: bool,
    origin: Option<String>,
}

/// What an app gets back for asking.
#[derive(Debug, Serialize)]
struct Asked {
    secret: String,
    code: String,
    expires_in_secs: u64,
}

/// A request waiting for an answer, for the prompt. The secret is the app's
/// alone and never listed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct AccessRequest {
    pub id: String,
    /// What the app calls itself; not verified.
    pub name: String,
    /// The two digits the app shows.
    pub code: String,
    /// The web page's origin as its browser reports it; `null` for an app
    /// that is no web page or whose page has none.
    pub origin: Option<String>,
    pub address: Option<String>,
    /// The app runs on the server's own device.
    pub local: bool,
    /// Allowing it lets every device on the network that has the token
    /// manage the server, which is off now.
    pub opens_network: bool,
    pub expires_in_secs: u64,
}

impl AccessRequests {
    /// Allowed requests get `token`; what other origins and devices may do is
    /// left as the host configured it.
    pub fn new(token: impl Into<String>) -> Self {
        Self {
            token: token.into(),
            opens: false,
            web_apps: AtomicBool::new(false),
            lan_control: AtomicBool::new(false),
            entries: Mutex::default(),
        }
    }

    /// For a host whose surfaces open as requests are allowed (the TV), with
    /// what is on now. Mount them with [`with_opening_surfaces`].
    pub fn opening(token: impl Into<String>, web_apps: bool, lan_control: bool) -> Self {
        Self {
            opens: true,
            web_apps: AtomicBool::new(web_apps),
            lan_control: AtomicBool::new(lan_control),
            ..Self::new(token)
        }
    }

    /// Whether web apps of any origin may call the API now.
    pub fn web_apps(&self) -> bool {
        self.web_apps.load(Ordering::Acquire)
    }

    /// Whether other devices may manage the server over plain HTTP now.
    pub fn lan_control(&self) -> bool {
        self.lan_control.load(Ordering::Acquire)
    }

    /// The live entries; expired ones are dropped first.
    fn live(&self, now: Instant) -> MutexGuard<'_, Vec<Entry>> {
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        entries.retain(|entry| entry.expires > now);
        entries
    }

    fn ask(&self, asker: Asker, name: &str, now: Instant) -> Result<Asked, Problem> {
        let mut entries = self.live(now);
        let same = |entry: &Entry| entry.client == asker.client && entry.origin == asker.origin;
        // Another device cannot lift a refusal by naming another origin, which
        // only a browser reports truthfully.
        if entries.iter().any(|entry| {
            entry.answer == Answer::Denied
                && entry.client == asker.client
                && (!asker.local || entry.origin == asker.origin)
        }) {
            return Err(DENIED);
        }
        if entries.iter().any(|entry| {
            // Scoped as a refusal is: an app on this machine never waits for another one.
            entry.answer == Answer::Pending
                && entry.client == asker.client
                && (!asker.local || entry.origin == asker.origin)
                && now < entry.asked + ASK_AGAIN_WAIT
        }) {
            return Err(ASKED);
        }
        // Asking again replaces the app's last request, whatever became of it.
        entries.retain(|entry| !same(entry));
        while entries.iter().filter(|e| e.client == asker.client).count() >= MAX_PER_CLIENT {
            let Some(oldest) = entries.iter().position(|e| e.client == asker.client) else {
                break;
            };
            entries.remove(oldest);
        }
        if entries.iter().filter(|e| e.local == asker.local).count() >= MAX_REQUESTS {
            return Err(TOO_MANY);
        }
        let random = crate::random_secret().ok_or(NO_RANDOM)?;
        let public = crate::random_secret().ok_or(NO_RANDOM)?;
        // Two digits no other live request shows.
        let code = (0..90)
            .map(|step| 10 + (public[31] % 90 + step) % 90)
            .find(|code| entries.iter().all(|entry| entry.code != *code))
            .ok_or(TOO_MANY)?;
        let entry = Entry {
            id: hex::encode(&public[..8]),
            secret: hex::encode(random),
            code,
            name: shown(name, MAX_NAME).unwrap_or_else(|| "App".to_owned()),
            origin: asker.origin,
            address: asker.address,
            client: asker.client,
            local: asker.local,
            answer: Answer::Pending,
            asked: now,
            expires: now + ACCESS_REQUEST_TTL,
        };
        let asked = Asked {
            secret: entry.secret.clone(),
            code: code.to_string(),
            expires_in_secs: ACCESS_REQUEST_TTL.as_secs(),
        };
        entries.push(entry);
        Ok(asked)
    }

    /// A request from an app on another device at `address`, for tests elsewhere.
    #[cfg(all(test, feature = "web-ui"))]
    pub(crate) fn ask_from(&self, address: IpAddr, name: &str) {
        let asker = Asker {
            address: Some(address),
            client: address,
            local: false,
            origin: None,
        };
        assert!(self.ask(asker, name, Instant::now()).is_ok());
    }

    /// The answer to the request `secret` belongs to, or `None` when there is
    /// no such request (any more). An allowed one may be read again until it
    /// expires, so an answer lost on the way is not lost for good.
    fn answer(&self, secret: &str, now: Instant) -> Option<Answer> {
        // Constant time in the secret's content.
        let matches = |own: &str| {
            own.len() == secret.len()
                && own
                    .bytes()
                    .zip(secret.bytes())
                    .fold(0u8, |acc, (a, b)| acc | (a ^ b))
                    == 0
        };
        self.live(now)
            .iter()
            .find(|entry| matches(&entry.secret))
            .map(|entry| entry.answer)
    }

    /// The requests waiting for an answer, oldest first.
    pub fn waiting(&self) -> Vec<AccessRequest> {
        self.waiting_at(Instant::now())
    }

    fn waiting_at(&self, now: Instant) -> Vec<AccessRequest> {
        self.live(now)
            .iter()
            .filter(|entry| entry.answer == Answer::Pending)
            .map(|entry| AccessRequest {
                id: entry.id.clone(),
                name: entry.name.clone(),
                code: entry.code.to_string(),
                origin: entry.origin.clone(),
                address: entry.address.map(|address| address.to_string()),
                local: entry.local,
                opens_network: self.opens && !entry.local && !self.lan_control(),
                expires_in_secs: entry.expires.duration_since(now).as_secs(),
            })
            .collect()
    }

    /// Give the app of request `id` the token; `false` when it no longer waits.
    pub fn allow(&self, id: &str) -> bool {
        self.settle(id, Answer::Allowed, Instant::now())
    }

    /// Refuse request `id`; `false` when it no longer waits.
    pub fn deny(&self, id: &str) -> bool {
        self.settle(id, Answer::Denied, Instant::now())
    }

    fn settle(&self, id: &str, answer: Answer, now: Instant) -> bool {
        let mut entries = self.live(now);
        let Some(entry) = entries
            .iter_mut()
            .find(|entry| entry.id == id && entry.answer == Answer::Pending)
        else {
            return false;
        };
        entry.answer = answer;
        entry.expires = now
            + match answer {
                Answer::Denied => DENIED_WAIT,
                _ => ACCESS_REQUEST_TTL,
            };
        // Before the app can read the answer, so its first call gets through.
        if answer == Answer::Allowed && self.opens {
            self.web_apps.store(true, Ordering::Release);
            if !entry.local {
                self.lan_control.store(true, Ordering::Release);
            }
        }
        true
    }
}

/// `text` for a prompt: no control or direction-changing characters, single
/// spaces, at most `max` characters; `None` when nothing is left.
fn shown(text: &str, max: usize) -> Option<String> {
    let hidden = |c: char| {
        c.is_control()
            || matches!(c, '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{feff}' | '\u{61c}')
    };
    let clean: String = text
        .chars()
        .map(|c| if hidden(c) { ' ' } else { c })
        .collect();
    let words: Vec<&str> = clean.split_whitespace().collect();
    let kept: String = words.join(" ").chars().take(max).collect();
    (!kept.is_empty()).then_some(kept)
}

const DENIED: Problem = Problem::new(
    StatusCode::TOO_MANY_REQUESTS,
    "access-denied",
    "access was denied; wait before asking again",
)
.with_retry_after("30");
const ASKED: Problem = Problem::new(
    StatusCode::TOO_MANY_REQUESTS,
    "access-request-waiting",
    "the last access request from this device still waits for an answer; wait a few seconds before asking again",
)
.with_retry_after("10");
const TOO_MANY: Problem = Problem::new(
    StatusCode::TOO_MANY_REQUESTS,
    "too-many-access-requests",
    "too many apps are asking for access; answer them or wait a few minutes",
)
.with_retry_after("60");
const NO_RANDOM: Problem = Problem::new(
    StatusCode::SERVICE_UNAVAILABLE,
    "no-random-source",
    "the server could not make an access request",
);
const GONE: Problem = Problem::new(
    StatusCode::NOT_FOUND,
    "access-request-not-found",
    "this access request has expired or was already answered; ask again",
);
/// As [`GONE`], for whoever answers a request rather than the app that made it.
const SETTLED: Problem = Problem::new(
    StatusCode::NOT_FOUND,
    "access-request-not-found",
    "this request has expired or was already answered",
);
const INVALID: Problem = Problem::new(
    StatusCode::BAD_REQUEST,
    "invalid-access-request",
    "send a small JSON object as the API reference describes",
);

/// Mount the access requests: asking and collecting the answer need no
/// credential, but where only this machine manages the server other devices
/// are refused, unless allowing opens it to them; the list and the answers
/// are management, behind `auth`.
pub fn with_access_requests(
    router: Router,
    auth: Arc<dyn Authenticator>,
    access: Arc<AccessRequests>,
) -> Router {
    let open = Router::new()
        .route("/api/v1/access/ask", post(ask))
        .route("/api/v1/access/claim", post(claim))
        .layer(DefaultBodyLimit::max(MAX_BODY));
    let management = crate::protect(
        Router::new()
            .route("/api/v1/access/requests", get(list))
            .route("/api/v1/access/requests/{id}", delete(deny))
            .route("/api/v1/access/requests/{id}/allow", post(allow)),
        auth,
    );
    router.merge(open.merge(management).with_state(access))
}

/// Keep `router`'s management to this machine and its answers from web pages
/// of other origins until `access` opens them ([`AccessRequests::opening`]).
/// Asking is open to every origin from the start: it is how an app gets in.
pub fn with_opening_surfaces(router: Router, access: Arc<AccessRequests>) -> Router {
    let any = CorsOrigins::any();
    router.layer(axum::middleware::from_fn(
        move |mut req: Request, next: Next| {
            let access = access.clone();
            let any = any.clone();
            async move {
                if !access.lan_control() {
                    req.extensions_mut().insert(LocalControl);
                }
                if access.web_apps() || matches!(req.uri().path(), ASK | CLAIM) {
                    crate::cors::cors(&any, req, next).await
                } else {
                    next.run(req).await
                }
            }
        },
    ))
}

#[derive(Deserialize)]
struct AskBody {
    #[serde(default)]
    name: String,
}

#[derive(Deserialize)]
struct ClaimBody {
    secret: String,
}

fn no_store(status: StatusCode, body: impl Serialize) -> Response {
    (status, [(header::CACHE_CONTROL, "no-store")], Json(body)).into_response()
}

/// Whether `parts` comes from another device that could not use the token.
fn out_of_reach(access: &AccessRequests, parts: &Parts) -> bool {
    remote_on_local_control(parts) && !access.opens
}

/// A web page's `Origin` as its browser names it; none for `null` (an app
/// wrapper or a file) or no browser.
fn page_origin(headers: &HeaderMap) -> Option<String> {
    let origin = headers.get(header::ORIGIN)?.to_str().ok()?;
    (origin != "null")
        .then(|| shown(origin, MAX_ORIGIN))
        .flatten()
}

// `Json` as the last argument insists on a JSON content type, which a page of
// another origin cannot send without a preflight.
async fn ask(
    State(access): State<Arc<AccessRequests>>,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    parts: Parts,
    body: Result<Json<AskBody>, axum::extract::rejection::JsonRejection>,
) -> Response {
    if out_of_reach(&access, &parts) {
        return LOCAL_CONTROL_ONLY.into_response();
    }
    let Ok(Json(body)) = body else {
        return INVALID.into_response();
    };
    let peer = peer.map(|Extension(ConnectInfo(address))| address);
    let asker = Asker {
        address: peer.map(|peer| peer.ip().to_canonical()),
        client: LoginThrottle::client(peer),
        local: loopback_peer(&parts),
        origin: page_origin(&parts.headers),
    };
    match access.ask(asker, &body.name, Instant::now()) {
        Ok(asked) => no_store(StatusCode::CREATED, asked),
        Err(problem) => problem.into_response(),
    }
}

async fn claim(
    State(access): State<Arc<AccessRequests>>,
    parts: Parts,
    body: Result<Json<ClaimBody>, axum::extract::rejection::JsonRejection>,
) -> Response {
    if out_of_reach(&access, &parts) {
        return LOCAL_CONTROL_ONLY.into_response();
    }
    let Ok(Json(body)) = body else {
        return INVALID.into_response();
    };
    let answer = match access.answer(&body.secret, Instant::now()) {
        Some(Answer::Pending) => serde_json::json!({ "status": "pending" }),
        Some(Answer::Denied) => serde_json::json!({ "status": "denied" }),
        Some(Answer::Allowed) => {
            serde_json::json!({ "status": "allowed", "token": access.token })
        }
        None => return GONE.into_response(),
    };
    no_store(StatusCode::OK, answer)
}

async fn list(State(access): State<Arc<AccessRequests>>) -> Response {
    no_store(StatusCode::OK, access.waiting())
}

fn settled(found: bool) -> Response {
    if found {
        StatusCode::NO_CONTENT.into_response()
    } else {
        SETTLED.into_response()
    }
}

async fn allow(State(access): State<Arc<AccessRequests>>, Path(id): Path<String>) -> Response {
    settled(access.allow(&id))
}

async fn deny(State(access): State<Arc<AccessRequests>>, Path(id): Path<String>) -> Response {
    settled(access.deny(&id))
}

#[cfg(test)]
mod tests {
    use axum::{body::Body, http::Method};
    use tower::ServiceExt;

    use super::*;
    use crate::auth::LoopbackPeer;

    fn asker(last: u8, origin: Option<&str>) -> Asker {
        let ip = IpAddr::from([192, 168, 1, last]);
        Asker {
            address: Some(ip),
            client: ip,
            local: last == 1,
            origin: origin.map(str::to_owned),
        }
    }

    fn asked(access: &AccessRequests, asker: Asker, now: Instant) -> Asked {
        match access.ask(asker, "Lampa", now) {
            Ok(asked) => asked,
            Err(problem) => panic!("refused: {problem:?}"),
        }
    }

    #[test]
    fn an_answer_reaches_only_the_app_that_asked() {
        let access = AccessRequests::new("t");
        let now = Instant::now();
        let one = asked(&access, asker(20, None), now);
        let two = asked(&access, asker(21, None), now);
        assert_ne!(one.secret, two.secret);
        assert_ne!(one.code, two.code);
        assert_eq!(one.code.len(), 2);
        assert_eq!(access.answer(&one.secret, now), Some(Answer::Pending));
        let waiting = access.waiting_at(now);
        assert_eq!(waiting.len(), 2);
        assert_eq!(waiting[0].code, one.code);
        assert_ne!(waiting[0].id, one.secret);
        assert!(access.settle(&waiting[0].id, Answer::Allowed, now));
        assert_eq!(access.answer(&one.secret, now), Some(Answer::Allowed));
        assert_eq!(access.answer(&two.secret, now), Some(Answer::Pending));
        assert_eq!(access.answer("", now), None);
        assert_eq!(access.answer(&waiting[0].id, now), None);
        // Answered once: a second press changes nothing.
        assert!(!access.settle(&waiting[0].id, Answer::Denied, now));
        assert_eq!(access.waiting_at(now).len(), 1);
    }

    #[test]
    fn requests_expire_and_a_refusal_holds_for_a_while() {
        let access = AccessRequests::new("t");
        let now = Instant::now();
        let first = asked(&access, asker(20, None), now);
        let late = now + ACCESS_REQUEST_TTL;
        assert_eq!(access.answer(&first.secret, late), None);
        assert!(access.waiting_at(late).is_empty());
        let again = asked(&access, asker(20, None), late);
        let id = access.waiting_at(late)[0].id.clone();
        assert!(access.settle(&id, Answer::Denied, late));
        assert_eq!(access.answer(&again.secret, late), Some(Answer::Denied));
        assert_eq!(access.ask(asker(20, None), "x", late).unwrap_err(), DENIED);
        // Another origin from the same device is the same device.
        assert_eq!(
            access
                .ask(asker(20, Some("http://b")), "x", late)
                .unwrap_err(),
            DENIED
        );
        asked(&access, asker(21, None), late);
        asked(&access, asker(20, None), late + DENIED_WAIT);
    }

    #[test]
    fn one_device_cannot_fill_the_list() {
        let access = AccessRequests::new("t");
        let now = Instant::now();
        let first = asked(&access, asker(20, None), now);
        let mut at = now + ASK_AGAIN_WAIT;
        let replaced = asked(&access, asker(20, None), at);
        assert_eq!(access.answer(&first.secret, at), None, "replaced");
        assert_eq!(access.waiting_at(at).len(), 1);
        for page in 0..20 {
            at += ASK_AGAIN_WAIT;
            asked(&access, asker(20, Some(&format!("http://{page}"))), at);
        }
        assert_eq!(access.waiting_at(at).len(), MAX_PER_CLIENT);
        assert_eq!(access.answer(&replaced.secret, at), None);
        for last in 30..36 {
            asked(&access, asker(last, None), at);
        }
        assert_eq!(access.ask(asker(40, None), "x", at).unwrap_err(), TOO_MANY);
        // The network cannot shut out an app on this machine.
        asked(&access, asker(1, None), at);
    }

    /// Asking again and again brings up one question every few seconds at
    /// most, whatever origin the device names; the request it has stays.
    #[test]
    fn asking_again_waits_while_the_last_request_is_unanswered() {
        let access = AccessRequests::new("t");
        let now = Instant::now();
        let first = asked(&access, asker(20, None), now);
        let soon = now + ASK_AGAIN_WAIT / 2;
        for origin in [None, Some("http://b")] {
            assert_eq!(access.ask(asker(20, origin), "x", soon).unwrap_err(), ASKED);
        }
        assert_eq!(access.answer(&first.secret, soon), Some(Answer::Pending));
        assert_eq!(access.waiting_at(soon).len(), 1);
        // Other devices ask as before.
        asked(&access, asker(21, None), soon);
        // An answered request holds no one back.
        let id = access.waiting_at(soon)[0].id.clone();
        assert!(access.settle(&id, Answer::Allowed, soon));
        let again = asked(&access, asker(20, None), soon);
        assert_eq!(access.answer(&first.secret, soon), None, "replaced");
        let later = soon + ASK_AGAIN_WAIT;
        let last = asked(&access, asker(20, None), later);
        assert_eq!(access.answer(&again.secret, later), None, "replaced");
        assert_eq!(access.answer(&last.secret, later), Some(Answer::Pending));
        // On this machine every app shares the address: only the same one waits.
        asked(&access, asker(1, Some("http://a")), later);
        let other = asked(&access, asker(1, Some("http://b")), later);
        assert_eq!(
            access
                .ask(asker(1, Some("http://b")), "x", later)
                .unwrap_err(),
            ASKED
        );
        assert_eq!(access.answer(&other.secret, later), Some(Answer::Pending));
    }

    #[test]
    fn names_are_shown_without_tricks() {
        assert_eq!(
            shown("  Lam\u{202e}pa\n TV ", 40).as_deref(),
            Some("Lam pa TV")
        );
        assert_eq!(shown("\u{200b}\t", 40), None);
        assert_eq!(
            shown(&"я".repeat(99), 40).map(|s| s.chars().count()),
            Some(40)
        );
    }

    #[test]
    fn allowing_opens_only_what_the_app_needs() {
        let now = Instant::now();
        let allow_from = |access: &AccessRequests, last| {
            asked(access, asker(last, None), now);
            let request = access.waiting_at(now).remove(0);
            assert!(access.settle(&request.id, Answer::Allowed, now));
            (
                request.opens_network,
                access.web_apps(),
                access.lan_control(),
            )
        };
        let tv = AccessRequests::opening("t", false, false);
        assert_eq!(allow_from(&tv, 1), (false, true, false), "this device");
        assert_eq!(allow_from(&tv, 20), (true, true, true), "another device");
        assert_eq!(allow_from(&tv, 21), (false, true, true), "already on");
        let daemon = AccessRequests::new("t");
        assert_eq!(allow_from(&daemon, 20), (false, false, false));
    }

    /// A request over the router, from this device or another one.
    async fn call(
        app: &Router,
        local: bool,
        method: Method,
        path: &str,
        headers: &[(&str, &str)],
        body: &str,
    ) -> (StatusCode, HeaderMap, serde_json::Value) {
        let peer = SocketAddr::from((
            if local {
                [127, 0, 0, 1]
            } else {
                [192, 168, 1, 20]
            },
            9,
        ));
        let mut request = Request::builder()
            .method(method)
            .uri(path)
            .header("host", "192.168.1.5:7373")
            .header("content-type", "application/json")
            .extension(ConnectInfo(peer))
            .extension(LoopbackPeer(local));
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let request = request
            .body(Body::from(body.to_owned()))
            .unwrap_or_default();
        let response = match app.clone().oneshot(request).await {
            Ok(response) => response,
            Err(never) => match never {},
        };
        let (parts, body) = response.into_parts();
        let bytes = axum::body::to_bytes(body, 1 << 16)
            .await
            .unwrap_or_default();
        (
            parts.status,
            parts.headers,
            serde_json::from_slice(&bytes).unwrap_or_default(),
        )
    }

    fn app(access: &Arc<AccessRequests>) -> Router {
        let auth: Arc<dyn Authenticator> = Arc::new(crate::TokenAuth::new("t"));
        let api = crate::protect(
            Router::new().route("/api/v1/torrents", get(|| async { "[]" })),
            auth.clone(),
        );
        with_access_requests(api, auth, access.clone())
    }

    const PAGE: (&str, &str) = ("origin", "http://lampa.example");
    const BEARER: (&str, &str) = ("authorization", "Bearer t");

    /// The TV: a page on another device, with everything off, asks, is
    /// allowed and then uses the API with the token it collected.
    #[tokio::test]
    async fn an_app_on_another_device_gets_in_with_one_press() {
        let access = Arc::new(AccessRequests::opening("t", false, false));
        let app = with_opening_surfaces(app(&access), access.clone());
        let allowed = |headers: &HeaderMap| headers.get("access-control-allow-origin").cloned();
        let (status, headers, _) = call(
            &app,
            false,
            Method::GET,
            "/api/v1/torrents",
            &[PAGE, BEARER],
            "",
        )
        .await;
        assert_eq!((status, allowed(&headers)), (StatusCode::FORBIDDEN, None));
        // The preflight a browser sends first.
        let preflight = [
            PAGE,
            ("access-control-request-method", "POST"),
            ("access-control-request-headers", "content-type"),
        ];
        let (status, headers, _) = call(&app, false, Method::OPTIONS, ASK, &preflight, "").await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert!(allowed(&headers).is_some());

        let (status, headers, asked) = call(
            &app,
            false,
            Method::POST,
            ASK,
            &[PAGE],
            r#"{"name":"Lampa"}"#,
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{asked}");
        assert!(allowed(&headers).is_some());
        let claim = serde_json::json!({ "secret": asked["secret"] }).to_string();
        let (_, _, answer) = call(&app, false, Method::POST, CLAIM, &[PAGE], &claim).await;
        assert_eq!(answer, serde_json::json!({ "status": "pending" }));

        // The list and the answer are management: not for the app itself.
        let list = "/api/v1/access/requests";
        assert_eq!(
            call(&app, false, Method::GET, list, &[BEARER], "").await.0,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            call(&app, true, Method::GET, list, &[], "").await.0,
            StatusCode::UNAUTHORIZED
        );
        let (status, _, waiting) = call(&app, true, Method::GET, list, &[BEARER], "").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(waiting[0]["origin"], "http://lampa.example");
        assert_eq!(waiting[0]["address"], "192.168.1.20");
        assert_eq!(waiting[0]["code"], asked["code"]);
        assert_eq!(waiting[0]["opens_network"], true);
        assert!(waiting[0].get("secret").is_none());
        let allow = format!(
            "{list}/{}/allow",
            waiting[0]["id"].as_str().unwrap_or_default()
        );
        assert_eq!(
            call(&app, true, Method::POST, &allow, &[], "").await.0,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            call(&app, true, Method::POST, &allow, &[BEARER], "")
                .await
                .0,
            StatusCode::NO_CONTENT
        );
        assert_eq!(
            call(&app, true, Method::POST, &allow, &[BEARER], "")
                .await
                .0,
            StatusCode::NOT_FOUND
        );
        let (_, _, answer) = call(&app, false, Method::POST, CLAIM, &[PAGE], &claim).await;
        assert_eq!(
            answer,
            serde_json::json!({ "status": "allowed", "token": "t" })
        );
        let (status, headers, _) = call(
            &app,
            false,
            Method::GET,
            "/api/v1/torrents",
            &[PAGE, BEARER],
            "",
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(allowed(&headers).is_some());
        // Open to the network still means with the token.
        assert_eq!(
            call(&app, false, Method::GET, "/api/v1/torrents", &[PAGE], "")
                .await
                .0,
            StatusCode::UNAUTHORIZED
        );
    }

    #[tokio::test]
    async fn a_daemon_without_lan_control_refuses_other_devices() {
        let access = Arc::new(AccessRequests::new("t"));
        let app = crate::local_control(app(&access));
        let (status, _, body) = call(&app, false, Method::POST, ASK, &[], "{}").await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(body["type"], "urn:seedpipe:problem:local-control-only");
        assert_eq!(
            call(&app, true, Method::POST, ASK, &[], "{}").await.0,
            StatusCode::CREATED
        );
        assert_eq!(access.waiting()[0].name, "App");
        for (body, expected) in [
            ("", StatusCode::BAD_REQUEST),
            (r#"{"secret":"x"}"#, StatusCode::NOT_FOUND),
        ] {
            assert_eq!(
                call(&app, true, Method::POST, CLAIM, &[], body).await.0,
                expected
            );
        }
        let long = format!(r#"{{"name":"{}"}}"#, "x".repeat(MAX_BODY));
        assert_eq!(
            call(&app, true, Method::POST, ASK, &[], &long).await.0,
            StatusCode::BAD_REQUEST
        );
    }
}
