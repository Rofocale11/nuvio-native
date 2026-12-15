//! `GET /api/docs`: the API reference with a Try-it form per operation,
//! rendered from `docs/openapi.yaml` at build time (`build.rs`, `render.rs`)
//! and served as stored (gzipped), with its stylesheet and script.
//!
//! The page holds nothing but the public API description, so it needs no
//! token. It is admitted like the API, though: a non-loopback peer on a
//! loopback-control listener is refused, and so is a Host name a DNS
//! rebinding attacker could own (as for tokenless playback). Its script calls
//! only this origin, with the token the user typed as a Bearer header and no
//! cookies (DESIGN §11).

#[cfg(test)]
mod render;

use axum::{
    Router,
    extract::{Path, RawQuery, Request},
    http::{HeaderMap, HeaderValue, Method, StatusCode, header, uri::Authority},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::get,
};

use crate::precompressed::{APP_CSS, DATASTAR_JS, DOCS_HTML, ICON_SVG, Precompressed, TRY_JS};

/// Certificate hostname for an embedded HTTPS listener, updated on rotation.
#[derive(Clone)]
pub(crate) struct HttpsDocsHost(pub tokio::sync::watch::Receiver<String>);

impl HttpsDocsHost {
    fn allows(&self, host: &str) -> bool {
        host.parse::<Authority>().is_ok_and(|authority| {
            authority
                .host()
                .trim_end_matches('.')
                .eq_ignore_ascii_case(self.0.borrow().trim_end_matches('.'))
        })
    }
}

/// The page's policy: its own scripts, stylesheet and fetches only;
/// `unsafe-eval` for Datastar's attribute expressions, as on the console.
pub(crate) const CSP: &str = "default-src 'none'; script-src 'self' 'unsafe-eval'; style-src 'self'; connect-src 'self'; img-src 'self' data:; base-uri 'none'; form-action 'none'; frame-ancestors 'none'";

/// The page and its two assets, admitted as described in the module docs.
pub(crate) fn routes() -> Router {
    Router::new()
        .route("/api/docs", get(page))
        .route("/api/docs/{asset}", get(asset))
        .route_layer(middleware::from_fn(admit))
        .route_layer(middleware::map_response(secure_headers))
}

async fn page(method: Method, headers: HeaderMap) -> Response {
    DOCS_HTML.respond(&method, &headers, false, "no-cache")
}

async fn asset(
    Path(name): Path<String>,
    RawQuery(query): RawQuery,
    method: Method,
    headers: HeaderMap,
) -> Response {
    let asset: &Precompressed = match name.as_str() {
        // The console's stylesheet, Datastar and icon (one copy in the binary).
        "app.css" => &APP_CSS,
        "datastar.js" => &DATASTAR_JS,
        "try.js" => &TRY_JS,
        "icon.svg" => &ICON_SVG,
        _ => return StatusCode::NOT_FOUND.into_response(),
    };
    let versioned = query
        .as_deref()
        .and_then(|query| query.strip_prefix("v="))
        .is_some_and(|version| version == asset.tag);
    asset.respond(&method, &headers, versioned, "no-cache")
}

/// The API's listener rules: loopback-only control refuses other peers, and
/// only local, explicitly allowed, or configured HTTPS hostnames are answered.
async fn admit(req: Request, next: Next) -> Response {
    let (parts, body) = req.into_parts();
    if crate::auth::remote_on_local_control(&parts) {
        return refuse(
            "403 local-control-only: the API and its docs answer other devices only with LAN control or over HTTPS\n",
        );
    }
    if let Some(host) = parts.headers.get(header::HOST)
        && !host.to_str().is_ok_and(|host| {
            crate::auth::playback_host_allowed(host, parts.extensions.get::<crate::PlaybackHosts>())
                || parts
                    .extensions
                    .get::<HttpsDocsHost>()
                    .is_some_and(|configured| configured.allows(host))
        })
    {
        return refuse(
            "403 host-not-allowed: use a local name, an IP address, the configured HTTPS hostname, or a name allowed with --allow-host\n",
        );
    }
    next.run(Request::from_parts(parts, body)).await
}

fn refuse(message: &'static str) -> Response {
    (
        StatusCode::FORBIDDEN,
        [(header::CACHE_CONTROL, "no-store")],
        message,
    )
        .into_response()
}

async fn secure_headers(mut response: Response) -> Response {
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(CSP),
    );
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    response
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use axum::{body::Body, http::Request as HttpRequest};
    use serde_json::Value;
    use tower::ServiceExt;

    use super::*;
    use crate::{
        Authenticator, TokenAuth,
        auth::{LocalControl, LoopbackPeer},
    };

    fn spec() -> Value {
        match yaml_serde::from_str(crate::OPENAPI) {
            Ok(spec) => spec,
            Err(error) => panic!("openapi.yaml does not parse: {error}"),
        }
    }

    fn versioned(asset: &Precompressed, file: &str) -> String {
        format!("/api/docs/{file}?v={}", asset.tag)
    }

    /// The stored page is what rendering the bundled document gives now,
    /// with one Try-it form per operation the spec documents.
    #[test]
    fn the_build_rendered_one_form_per_operation() {
        let spec = spec();
        let page = DOCS_HTML.text();
        let css = versioned(&APP_CSS, "app.css");
        let datastar = versioned(&DATASTAR_JS, "datastar.js");
        let js = versioned(&TRY_JS, "try.js");
        let icon = versioned(&ICON_SVG, "icon.svg");
        let urls = render::Urls {
            css: &css,
            datastar: &datastar,
            icon: &icon,
            js: &js,
        };
        assert_eq!(page, render::render(&spec, &urls));
        let operations = render::operation_count(&spec);
        assert!(operations > 40, "{operations} operations");
        assert_eq!(page.matches("<form data-try ").count(), operations);
        for (path, resource) in spec["paths"].as_object().into_iter().flatten() {
            for method in render::METHODS
                .iter()
                .filter(|m| resource.get(**m).is_some())
            {
                let form = format!(
                    r#"data-method="{}" data-path="{}""#,
                    method.to_ascii_uppercase(),
                    path.replace('{', "&#123;")
                );
                assert!(page.contains(&form), "no form for {method} {path}");
            }
        }
        // No inline script or style: the policy allows neither.
        assert!(
            !page.contains("<script>") && !page.contains("style="),
            "inline code"
        );
        assert!(page.contains(&format!(r#"<script src="{js}" defer>"#)));
        assert!(page.contains(&format!(r#"<script type="module" src="{datastar}">"#)));
        assert!(page.contains(&format!(r#"<link rel="stylesheet" href="{css}">"#)));
        assert!(page.contains(r#"href="/api/v1/openapi.yaml""#));
        // The API contract's version (info.version) and the product's are told apart.
        let versions = format!(
            "API v1 · seedpipe {} · OpenAPI 3.",
            env!("CARGO_PKG_VERSION")
        );
        assert!(page.contains(&versions), "{versions}");
        // Spec text is escaped: path templates cannot form markup or placeholders.
        let path = r#">/<wbr>stream/<wbr><span class="text-primary">&#123;ih}</span>/<wbr><span class="text-primary">&#123;file}</span></code>"#;
        assert!(page.contains(path), "path template markup");
        assert!(!page.contains("{{"), "a placeholder was left");
        // fetch drops Accept-Encoding: described, no field; If-None-Match is one.
        assert!(!page.contains(r#"name="Accept-Encoding""#));
        assert!(
            page.contains(r#"break-all">Accept-Encoding</code>"#),
            "Accept-Encoding label"
        );
        assert!(page.contains(r#"badge-xs">set by the browser</span>"#));
        assert!(page.contains(r#"name="If-None-Match" data-in="header""#));
        assert!(
            render::browser_sets("Sec-Fetch-Mode") && render::browser_sets("proxy-authorization")
        );
        assert!(!render::browser_sets("Range") && !render::browser_sets("Authorization"));
    }

    /// Operations are grouped by tag, in the spec's tag order, each group a
    /// section of the page with a side link per operation.
    #[test]
    fn operations_are_grouped_by_tag_with_side_links() {
        let spec = spec();
        let page = DOCS_HTML.text();
        let mut last = 0;
        for tag in spec["tags"].as_array().into_iter().flatten() {
            let name = tag["name"].as_str().unwrap_or_default();
            let heading = format!(">{name}</h2>");
            let at = page
                .find(&heading)
                .unwrap_or_else(|| panic!("no section for {name}"));
            assert!(at > last, "{name} is out of the spec's tag order");
            last = at;
        }
        for resource in spec["paths"]
            .as_object()
            .into_iter()
            .flatten()
            .map(|(_, r)| r)
        {
            for method in render::METHODS
                .iter()
                .filter(|m| resource.get(**m).is_some())
            {
                let id = resource[*method]["operationId"]
                    .as_str()
                    .unwrap_or_default();
                assert!(
                    page.contains(&format!(r#"<li data-op="{id}" data-g="#)),
                    "no side link for {id}"
                );
                assert!(
                    page.contains(&format!(r##" href="#{id}" title="##)),
                    "no side link for {id}"
                );
                assert!(
                    page.contains(&format!(r#"<details id="{id}" class="collapse"#)),
                    "no section for {id}"
                );
                assert!(
                    page.contains(&format!(r#"data-m="{method}" data-q="#)),
                    "no method for {id}"
                );
            }
        }
        let spec = serde_json::json!({
            "tags": [{"name": "Watch progress", "description": "Marks"}],
            "paths": {
                "/a": {"get": {"operationId": "a", "tags": ["Watch progress"]}},
                "/b": {"get": {"operationId": "b"}},
                "/c": {"get": {"operationId": "c", "tags": ["Watch-Progress"]}}
            }
        });
        let urls = render::Urls {
            css: "c",
            datastar: "d",
            icon: "i",
            js: "j",
        };
        let page = render::render(&spec, &urls);
        assert!(page.contains(r#"id="tag-watch-progress""#) && page.contains(">Marks</p>"));
        // Colliding names get their own ids; untagged operations come last.
        let second = page.find(r#"id="tag-watch-progress-2""#);
        assert!(second.is_some(), "colliding slugs");
        assert!(second < page.find(r#"id="tag-other""#), "Other is not last");
    }

    #[test]
    fn json_bodies_start_from_the_example_or_a_skeleton() {
        let spec = serde_json::json!({
            "components": {"schemas": {
                "Add": {"type": "object", "required": ["link"], "properties": {
                    "link": {"type": "string"},
                    "seconds": {"type": "integer", "default": 10},
                    "note": {"type": ["string", "null"]},
                    "tags": {"type": "array", "examples": [["a"]]}
                }}
            }}
        });
        let media = serde_json::json!({"schema": {"$ref": "#/components/schemas/Add"}});
        let body: Value =
            serde_json::from_str(&render::body_example(&spec, &media)).unwrap_or_default();
        assert_eq!(
            body,
            serde_json::json!({"link": "", "seconds": 10, "tags": ["a"]})
        );
        let media = serde_json::json!({"example": {"code": "X"}, "schema": {"$ref": "#/components/schemas/Add"}});
        assert_eq!(
            render::body_example(&spec, &media),
            "{\n  \"code\": \"X\"\n}"
        );
        let media = serde_json::json!({"examples": {"one": {"value": [1]}}});
        assert_eq!(render::body_example(&spec, &media), "[\n  1\n]");
    }

    #[test]
    fn script_is_small_and_the_token_stays_in_the_tab() {
        assert!(TRY_JS.gz.len() <= 4 * 1024, "over 4 KB gzipped");
        let script = TRY_JS.text();
        assert!(script.contains("credentials: 'omit'"));
        // The page keeps the token in sessionStorage (Datastar attributes), never localStorage.
        let page = DOCS_HTML.text();
        assert!(!script.contains("localStorage.") && !page.contains("localStorage."));
        assert!(page.contains("sessionStorage.setItem('seedpipe-api-token'"));
    }

    async fn get(app: Router, uri: &str, headers: &[(&str, &str)]) -> Response {
        let mut request = HttpRequest::builder().uri(uri);
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let request = request.body(Body::empty()).unwrap_or_default();
        match app.oneshot(request).await {
            Ok(response) => response,
            Err(never) => match never {},
        }
    }

    async fn status(app: &Router, uri: &str, headers: &[(&str, &str)]) -> StatusCode {
        get(app.clone(), uri, headers).await.status()
    }

    async fn engine() -> seedpipe_engine::Engine {
        seedpipe_engine::Engine::start(seedpipe_engine::EngineConfig {
            listen: None,
            dht: false,
            upnp: false,
            ..Default::default()
        })
        .await
    }

    fn token_router(engine: &seedpipe_engine::Engine) -> Router {
        let auth: Arc<dyn Authenticator> = Arc::new(TokenAuth::new("AURJ-78DD"));
        crate::router_with(engine.clone(), auth)
    }

    /// Served without a token (the spec itself still wants one), gzipped
    /// with an ETag, under the page's policy and headers.
    #[tokio::test]
    async fn the_page_needs_no_token_and_carries_its_policy() {
        let engine = engine().await;
        let app = token_router(&engine);
        let host = [("host", "127.0.0.1:7373")];
        let gzip = [("host", "127.0.0.1:7373"), ("accept-encoding", "gzip")];
        let page = get(app.clone(), "/api/docs", &gzip).await;
        assert_eq!(page.status(), StatusCode::OK);
        let headers = page.headers();
        assert_eq!(headers[header::CONTENT_TYPE], "text/html; charset=utf-8");
        assert_eq!(headers[header::CONTENT_ENCODING], "gzip");
        assert_eq!(headers[header::CONTENT_SECURITY_POLICY], CSP);
        assert_eq!(headers[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
        assert_eq!(headers[header::REFERRER_POLICY], "no-referrer");
        assert_eq!(headers[header::CACHE_CONTROL], "no-cache");
        assert!(headers.get(header::SET_COOKIE).is_none());
        // The page is plain HTML to a client without gzip.
        let plain = get(app.clone(), "/api/docs", &host).await;
        let body = axum::body::to_bytes(plain.into_body(), 1 << 20)
            .await
            .unwrap_or_default();
        assert!(body.starts_with(b"<!doctype html>"));
        assert_eq!(
            status(&app, "/api/v1/openapi.yaml", &host).await,
            StatusCode::UNAUTHORIZED
        );
        // Read-only: other methods are not routed.
        let post = HttpRequest::post("/api/docs")
            .header("host", "127.0.0.1")
            .body(Body::empty());
        let post = match app.clone().oneshot(post.unwrap_or_default()).await {
            Ok(response) => response.status(),
            Err(never) => match never {},
        };
        assert_eq!(post, StatusCode::METHOD_NOT_ALLOWED);
        engine.shutdown().await;
    }

    /// The script and stylesheet: gzipped, revalidated by ETag, cached for
    /// good under their versioned URL; nothing else is served there.
    #[tokio::test]
    async fn assets_are_precompressed_with_etags() {
        let engine = engine().await;
        let app = token_router(&engine);
        let gzip = [("host", "127.0.0.1"), ("accept-encoding", "gzip")];
        let script = get(app.clone(), &versioned(&TRY_JS, "try.js"), &gzip).await;
        assert_eq!(script.status(), StatusCode::OK);
        let headers = script.headers();
        assert_eq!(
            headers[header::CONTENT_TYPE],
            "text/javascript; charset=utf-8"
        );
        assert_eq!(headers[header::CONTENT_ENCODING], "gzip");
        assert_eq!(
            headers[header::CACHE_CONTROL],
            "public, max-age=31536000, immutable"
        );
        assert_eq!(headers[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
        let etag = headers[header::ETAG]
            .to_str()
            .unwrap_or_default()
            .to_owned();
        assert_eq!(etag, format!("\"{}-gzip\"", TRY_JS.tag));
        let body = axum::body::to_bytes(script.into_body(), 1 << 20)
            .await
            .unwrap_or_default();
        assert_eq!(&body[..], TRY_JS.gz);
        let again = [
            ("host", "127.0.0.1"),
            ("accept-encoding", "gzip"),
            ("if-none-match", etag.as_str()),
        ];
        assert_eq!(
            status(&app, "/api/docs/try.js", &again).await,
            StatusCode::NOT_MODIFIED
        );
        let style = get(app.clone(), "/api/docs/app.css", &gzip).await;
        assert_eq!(
            style.headers()[header::CONTENT_TYPE],
            "text/css; charset=utf-8"
        );
        assert_eq!(style.headers()[header::CACHE_CONTROL], "no-cache");
        // The project icon is served by the page itself, so it shows without the console.
        let icon = get(app.clone(), &versioned(&ICON_SVG, "icon.svg"), &gzip).await;
        assert_eq!(icon.status(), StatusCode::OK);
        assert_eq!(icon.headers()[header::CONTENT_TYPE], "image/svg+xml");
        assert!(DOCS_HTML.text().contains(&versioned(&ICON_SVG, "icon.svg")));
        let page = get(app.clone(), "/api/docs", &gzip).await;
        let etag = page.headers()[header::ETAG]
            .to_str()
            .unwrap_or_default()
            .to_owned();
        let again = [
            ("host", "127.0.0.1"),
            ("accept-encoding", "gzip"),
            ("if-none-match", etag.as_str()),
        ];
        assert_eq!(
            status(&app, "/api/docs", &again).await,
            StatusCode::NOT_MODIFIED
        );
        for uri in [
            "/api/docs/docs.css",
            "/api/docs/console.js",
            "/api/docs/docs.html",
            "/api/docs/..%2Fopenapi.yaml",
        ] {
            assert_eq!(
                status(&app, uri, &gzip).await,
                StatusCode::NOT_FOUND,
                "{uri}"
            );
        }
        engine.shutdown().await;
    }

    /// Admitted like the API: a non-loopback peer on a loopback-control
    /// listener is refused (the API refuses it too), and only Host names a
    /// rebinding attacker cannot present are answered.
    #[tokio::test]
    async fn admitted_on_the_apis_listener_rules() {
        let engine = engine().await;
        let base = token_router(&engine);
        let on =
            |router: Router, loopback: bool| router.layer(axum::Extension(LoopbackPeer(loopback)));
        let local = base.clone().layer(axum::Extension(LocalControl));
        let lan_host = [("host", "192.168.1.5:7373")];
        let token = [
            ("host", "192.168.1.5:7373"),
            ("authorization", "Bearer AURJ-78DD"),
        ];
        // Loopback-only control (the default HTTP listener).
        let remote = on(local.clone(), false);
        assert_eq!(
            status(&remote, "/api/docs", &lan_host).await,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            status(&remote, "/api/docs/try.js", &lan_host).await,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            status(&remote, "/api/v1/torrents", &token).await,
            StatusCode::FORBIDDEN
        );
        let refused = get(remote.clone(), "/api/docs", &lan_host).await;
        assert_eq!(refused.headers()[header::CONTENT_SECURITY_POLICY], CSP);
        let loopback = on(local, true);
        assert_eq!(
            status(&loopback, "/api/docs", &[("host", "127.0.0.1:7373")]).await,
            StatusCode::OK
        );
        // LAN control, or the HTTPS listener: other devices too, as for the API.
        let lan = on(base.clone(), false);
        assert_eq!(status(&lan, "/api/docs", &lan_host).await, StatusCode::OK);
        assert_eq!(
            status(&lan, "/api/v1/torrents", &token).await,
            StatusCode::OK
        );
        // Host names: IP literals, localhost and local-only names, else refused.
        for host in [
            "127.0.0.1:7373",
            "[::1]:7373",
            "localhost:7373",
            "tvbox",
            "nas.local:7373",
            "box.home.arpa",
        ] {
            assert_eq!(
                status(&lan, "/api/docs", &[("host", host)]).await,
                StatusCode::OK,
                "{host}"
            );
        }
        for host in ["evil.example", "evil.example:7373", "127.0.0.1.nip.io"] {
            let host = [("host", host)];
            assert_eq!(
                status(&lan, "/api/docs", &host).await,
                StatusCode::FORBIDDEN,
                "{host:?}"
            );
            assert_eq!(
                status(&lan, "/api/docs/try.js", &host).await,
                StatusCode::FORBIDDEN,
                "{host:?}"
            );
        }
        // A name the operator allowed (--allow-host) is answered.
        let hosts = crate::PlaybackHosts::new(["media.example.org".to_owned()]);
        let allowed = crate::with_playback_hosts(lan.clone(), hosts);
        let named = [("host", "media.example.org")];
        assert_eq!(status(&allowed, "/api/docs", &named).await, StatusCode::OK);
        let evil = [("host", "evil.example")];
        assert_eq!(
            status(&allowed, "/api/docs", &evil).await,
            StatusCode::FORBIDDEN
        );
        engine.shutdown().await;
    }

    /// The same rules hold without a token, and CORS stays off the page.
    #[tokio::test]
    async fn open_servers_and_cors_leave_the_page_alone() {
        let engine = engine().await;
        let open = crate::router(engine.clone()).layer(axum::Extension(LoopbackPeer(true)));
        let local = [("host", "127.0.0.1")];
        let evil = [("host", "evil.example")];
        assert_eq!(status(&open, "/api/docs", &local).await, StatusCode::OK);
        assert_eq!(
            status(&open, "/api/docs", &evil).await,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            status(&open, "/api/v1/torrents", &evil).await,
            StatusCode::FORBIDDEN
        );
        let origins =
            crate::CorsOrigins::new(["https://player.example".to_owned()]).unwrap_or_default();
        let cors = crate::with_cors(open, origins);
        let from = [("host", "127.0.0.1"), ("origin", "https://player.example")];
        let page = get(cors.clone(), "/api/docs", &from).await;
        assert_eq!(page.status(), StatusCode::OK);
        assert!(
            page.headers()
                .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
                .is_none()
        );
        let api = get(cors, "/api/v1/torrents", &from).await;
        assert_eq!(
            api.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN],
            "https://player.example"
        );
        engine.shutdown().await;
    }

    /// With the console merged in (feature `web-ui`), the page is the same.
    #[cfg(feature = "web-ui")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn served_beside_the_console() {
        let engine = engine().await;
        let auth: Arc<dyn Authenticator> = Arc::new(TokenAuth::new("AURJ-78DD"));
        let options = crate::WebUiOptions {
            token_required: true,
            ..Default::default()
        };
        let router = crate::router_with(engine.clone(), auth.clone());
        let app = crate::with_web_ui(router, engine.clone(), auth, options)
            .await
            .unwrap_or_default()
            .layer(axum::Extension(LoopbackPeer(true)));
        let local = [("host", "127.0.0.1")];
        let page = get(app.clone(), "/api/docs", &local).await;
        assert_eq!(page.status(), StatusCode::OK);
        assert_eq!(page.headers()[header::CONTENT_SECURITY_POLICY], CSP);
        assert_eq!(status(&app, "/ui", &local).await, StatusCode::OK);
        engine.shutdown().await;
    }
}
