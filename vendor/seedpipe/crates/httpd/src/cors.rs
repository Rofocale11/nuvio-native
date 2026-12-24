//! Opt-in CORS for the API and playback (API-7): web pages on the listed
//! origins may call the API and read media (hls.js, `<track>`, Cast
//! receivers). Off unless origins are configured; never for the console.
//!
//! Credentials stay headers (a token, or a signed playback URL): no cookie
//! is honoured cross-origin, so `Access-Control-Allow-Credentials` is never
//! sent. Without a token, a listed origin also passes the cross-site guard
//! on state-changing requests: listing an origin trusts every page on it to
//! manage this server.
//!
//! `*` admits every origin, `null` included (web apps such as Lampa run from
//! hosts, `file:` pages and TV app wrappers whose origin the user cannot
//! know). It is for servers that require a token: the token, sent in a
//! header, is then what admits a page, and `*` never relaxes the cross-site
//! guard. Hosts refuse `*` without a token.

use std::sync::Arc;

use axum::{
    Router,
    extract::Request,
    http::{HeaderValue, Method, StatusCode, header},
    middleware::Next,
    response::{IntoResponse, Response},
};

const ALLOW_METHODS: &str = "GET, HEAD, POST, PUT, PATCH, DELETE";
const ALLOW_HEADERS: &str = "Authorization, X-Seedpipe-Token, Content-Type, Range, If-Range";
const EXPOSE_HEADERS: &str = "Content-Range, Content-Length, Accept-Ranges, ETag, Location, Retry-After, X-Next-Cursor, X-Total-Count, X-Stream-Id";
/// How long a browser may cache a preflight answer, in seconds.
const MAX_AGE: &str = "600";

/// The `--cors-origin` value that admits every origin.
pub const ANY_ORIGIN: &str = "*";

/// Origins whose pages may call the API, as `scheme://host[:port]`, or every
/// origin ([`ANY_ORIGIN`]).
#[derive(Clone, Debug, Default)]
pub struct CorsOrigins {
    listed: Arc<[String]>,
    any: bool,
}

impl CorsOrigins {
    /// Origins as given on the command line or in the config file; each is
    /// checked with [`parse_cors_origin`].
    pub fn new(origins: impl IntoIterator<Item = String>) -> Result<Self, String> {
        let mut any = false;
        let mut listed = Vec::new();
        for origin in origins {
            match parse_cors_origin(&origin)? {
                origin if origin == ANY_ORIGIN => any = true,
                origin => listed.push(origin),
            }
        }
        Ok(Self {
            listed: listed.into(),
            any,
        })
    }

    /// Every origin: for a host whose API always requires a token (the TV).
    pub fn any() -> Self {
        Self {
            listed: Arc::new([]),
            any: true,
        }
    }

    pub fn is_empty(&self) -> bool {
        !self.any && self.listed.is_empty()
    }

    /// Whether every origin is admitted, which a host allows only with a token.
    pub fn admits_any(&self) -> bool {
        self.any
    }

    /// Whether `origin` was listed by name: only those pass the cross-site
    /// guard of a server without a token.
    fn lists(&self, origin: &str) -> bool {
        self.listed.iter().any(|allowed| allowed == origin)
    }

    /// Whether `origin` may call `path`. Pairing is the console's own,
    /// same-origin: `*` does not let any page burn a live code (NEW-SEC-2).
    fn allows(&self, origin: &str, path: &str) -> bool {
        self.lists(origin) || (self.any && !path.starts_with("/api/v1/pairing/"))
    }
}

/// An HTTP(S) origin with no path, query, credentials or fragment, in its
/// serialized form (`https://player.example`, default ports dropped), or
/// [`ANY_ORIGIN`].
pub fn parse_cors_origin(input: &str) -> Result<String, String> {
    if input.trim() == ANY_ORIGIN {
        return Ok(ANY_ORIGIN.to_owned());
    }
    parse_origin(input, "a CORS origin")
}

/// [`parse_cors_origin`] for `--public-origin`, with an error that names it.
pub fn parse_public_origin(input: &str) -> Result<String, String> {
    parse_origin(input, "a public origin")
}

fn parse_origin(input: &str, what: &str) -> Result<String, String> {
    let error = || format!("{input}: {what} is an http(s)://host[:port] with nothing after it");
    let url = url::Url::parse(input.trim()).map_err(|_| error())?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.path() != "/"
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(error());
    }
    Ok(url.origin().ascii_serialization())
}

/// Set on a request whose `Origin` is listed: the cross-site guard lets it
/// through.
#[derive(Clone, Copy)]
pub(crate) struct AllowedOrigin;

/// Whether CORS applies to `path`: the API and playback, not the console.
fn covered(path: &str) -> bool {
    (path.starts_with("/api/v1/") && !crate::network_access::is_configuration_path(path))
        || path == "/stream"
        || path.starts_with("/stream/")
        || path.starts_with("/playlist/")
        || path.starts_with("/hls/")
        || path == "/metrics"
}

pub(crate) fn with_live_cors(
    router: Router,
    origins: tokio::sync::watch::Receiver<CorsOrigins>,
) -> Router {
    router.layer(axum::middleware::from_fn(
        move |req: Request, next: Next| {
            let origins = origins.borrow().clone();
            async move { cors(&origins, req, next).await }
        },
    ))
}

/// Answer preflights and mark responses for listed origins on `router`.
pub fn with_cors(router: Router, origins: CorsOrigins) -> Router {
    if origins.is_empty() {
        return router;
    }
    router.layer(axum::middleware::from_fn(
        move |req: Request, next: Next| {
            let origins = origins.clone();
            async move { cors(&origins, req, next).await }
        },
    ))
}

pub(crate) async fn cors(origins: &CorsOrigins, mut req: Request, next: Next) -> Response {
    let origin = req
        .headers()
        .get(header::ORIGIN)
        .filter(|_| covered(req.uri().path()))
        .and_then(|origin| origin.to_str().ok())
        .filter(|origin| origins.allows(origin, req.uri().path()))
        .and_then(|origin| Some((HeaderValue::from_str(origin).ok()?, origins.lists(origin))));
    let Some((origin, listed)) = origin else {
        return next.run(req).await;
    };
    if req.method() == Method::OPTIONS
        && req
            .headers()
            .contains_key(header::ACCESS_CONTROL_REQUEST_METHOD)
    {
        let mut response = StatusCode::NO_CONTENT.into_response();
        let headers = response.headers_mut();
        headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, origin);
        headers.insert(
            header::ACCESS_CONTROL_ALLOW_METHODS,
            HeaderValue::from_static(ALLOW_METHODS),
        );
        headers.insert(
            header::ACCESS_CONTROL_ALLOW_HEADERS,
            HeaderValue::from_static(ALLOW_HEADERS),
        );
        headers.insert(
            header::ACCESS_CONTROL_MAX_AGE,
            HeaderValue::from_static(MAX_AGE),
        );
        // Chromium's Private Network Access preflight, for a page on a public
        // origin calling this server on a LAN or loopback address.
        if req
            .headers()
            .get("access-control-request-private-network")
            .is_some_and(|value| value == "true")
        {
            headers.insert(
                "access-control-allow-private-network",
                HeaderValue::from_static("true"),
            );
        }
        headers.insert(header::VARY, HeaderValue::from_static("Origin"));
        return response;
    }
    if listed {
        req.extensions_mut().insert(AllowedOrigin);
    }
    let mut response = next.run(req).await;
    let headers = response.headers_mut();
    headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, origin);
    headers.insert(
        header::ACCESS_CONTROL_EXPOSE_HEADERS,
        HeaderValue::from_static(EXPOSE_HEADERS),
    );
    headers.append(header::VARY, HeaderValue::from_static("Origin"));
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn origins_are_normalized_and_checked() {
        assert_eq!(
            parse_cors_origin("HTTPS://Player.Example:443").as_deref(),
            Ok("https://player.example")
        );
        assert_eq!(
            parse_cors_origin("http://192.168.1.5:8080/").as_deref(),
            Ok("http://192.168.1.5:8080")
        );
        for bad in [
            "player.example",
            "ftp://player.example",
            "https://player.example/app",
            "https://user@player.example",
            "https://player.example?x=1",
            "null",
            "**",
        ] {
            assert!(parse_cors_origin(bad).is_err(), "{bad}");
        }
        assert_eq!(parse_cors_origin(" * ").as_deref(), Ok(ANY_ORIGIN));
        let any = CorsOrigins::new(["*".to_owned(), "https://a.example".to_owned()]).unwrap();
        assert!(any.admits_any() && any.allows("null", "/api/v1/play"));
        assert!(any.allows("https://b.example", "/stream/x"));
        let redeem = "/api/v1/pairing/redeem";
        assert!(
            !any.allows("https://b.example", redeem),
            "`*` never covers pairing"
        );
        assert!(
            any.allows("https://a.example", redeem),
            "a listed origin does"
        );
        assert!(any.lists("https://a.example") && !any.lists("https://b.example"));
        let listed = CorsOrigins::new(["https://a.example".to_owned()]).unwrap();
        assert!(!listed.admits_any() && !listed.allows("null", "/api/v1/play"));
        assert!(covered("/api/v1/torrents") && covered("/stream/a/0"));
        assert!(covered("/hls/a/1/b/index.m3u8") && !covered("/ui/hls/a/index.m3u8"));
        assert!(!covered("/ui") && !covered("/healthz") && !covered("/streamer"));
    }
}
