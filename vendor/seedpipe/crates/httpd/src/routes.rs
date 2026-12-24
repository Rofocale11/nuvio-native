//! The one table of routes the API router serves, and the contract test that
//! holds the router, its sources and `docs/openapi.yaml` to it.
//!
//! Add a route here, in the router and in the spec at once: the test fails
//! when any of the three disagrees. The web console's pages and the API docs
//! page are not API and are left out.

use std::collections::BTreeSet;

/// Every API route by axum path pattern, with the methods the spec documents.
/// HEAD is answered by every GET route (axum strips the body); it is listed
/// only where the spec documents it as its own operation.
const ROUTES: &[(&str, &[&str])] = &[
    ("/api/v1/torrents", &["get", "post"]),
    ("/api/v1/torrents/{ih}", &["get", "patch", "delete"]),
    ("/api/v1/torrents/{ih}/files", &["get"]),
    ("/api/v1/torrents/{ih}/files/{file}/info", &["get"]),
    ("/api/v1/torrents/{ih}/files/{file}/tracks", &["get"]),
    ("/api/v1/torrents/{ih}/files/{file}/hls", &["post"]),
    ("/api/v1/hls/{id}", &["get", "delete"]),
    ("/api/v1/hls/{id}/rate", &["post"]),
    ("/api/v1/adds", &["get"]),
    ("/api/v1/adds/{ih}", &["get", "delete"]),
    ("/api/v1/resume", &["get"]),
    ("/api/v1/play", &["post"]),
    (
        "/api/v1/torrents/{ih}/files/{file}/prebuffer",
        &["get", "post", "delete"],
    ),
    (
        "/api/v1/torrents/{ih}/files/{file}/prebuffer/{session}",
        &["get", "post", "delete"],
    ),
    (
        "/api/v1/torrents/{ih}/files/{file}/resume",
        &["put", "delete"],
    ),
    (
        "/api/v1/torrents/{ih}/files/{file}/watched",
        &["put", "delete"],
    ),
    ("/api/v1/torrents/{ih}/playback", &["post"]),
    ("/api/v1/torrents/{ih}/status", &["get"]),
    ("/api/v1/torrents/{ih}/debug", &["get"]),
    ("/api/v1/status", &["get"]),
    ("/api/v1/events", &["get"]),
    ("/api/v1/openapi.yaml", &["get"]),
    ("/api/v1/settings", &["get", "put", "patch"]),
    ("/api/v1/network-access", &["get", "put"]),
    ("/api/v1/restart", &["post"]),
    ("/api/v1/shutdown", &["post"]),
    ("/api/v1/pairing", &["post"]),
    ("/api/v1/pairing/redeem", &["post"]),
    ("/api/v1/access/ask", &["post"]),
    ("/api/v1/access/claim", &["post"]),
    ("/api/v1/access/requests", &["get"]),
    ("/api/v1/access/requests/{id}", &["delete"]),
    ("/api/v1/access/requests/{id}/allow", &["post"]),
    ("/metrics", &["get"]),
    ("/stream", &["get", "head"]),
    ("/stream/{ih}/{file}", &["get", "head"]),
    ("/stream/{ih}/{file}/{*name}", &["get", "head"]),
    ("/playlist/{name}", &["get"]),
    ("/hls/{id}/{expires}/{signature}/{file}", &["get"]),
    ("/hls/{id}/{expires}/{signature}/subs/{file}", &["get"]),
    ("/healthz", &["get"]),
];

/// Paths the spec documents on their own that a [`ROUTES`] pattern serves
/// (axum cannot route a suffix after a parameter): spec path, the serving
/// route, and the methods documented.
const SPEC_ALIASES: &[(&str, &str, &[&str])] = &[(
    "/stream/{ih}/{file}.vtt",
    "/stream/{ih}/{file}",
    &["get", "head"],
)];

/// Sources whose routes are not in [`ROUTES`], and why. Every other source
/// file of this crate is scanned.
const NOT_API: &[(&str, &str)] = &[
    ("routes.rs", "this table"),
    ("web_ui", "the console's pages"),
    (
        "api_docs",
        "the API docs page (/api/docs) documents the API; it is not part of it",
    ),
    (
        "lampa.rs",
        "the Lampa plugin script (/seedpipe.js), a client of the API",
    ),
    (
        "dlna",
        "the DLNA media server (/dlna/), a UPnP surface for TVs, not the API",
    ),
    (
        "hls/session.rs",
        "the HLS worker's private loopback listener (/source/), not on the server's port",
    ),
];

const METHODS: [&str; 6] = ["get", "head", "post", "put", "patch", "delete"];

/// The spec's form of an axum path (`{*name}` is `{name}`).
fn spec_path(path: &str) -> String {
    path.replace("{*", "{")
}

/// The path literals of every `.route(` call in `source`, and how many calls
/// there are (a call whose path is not a literal is counted but not found).
fn routed_paths(source: &str) -> (Vec<String>, usize) {
    let code = source
        .split("#[cfg(test)]\nmod tests")
        .next()
        .unwrap_or_default();
    let mut paths = Vec::new();
    let calls = code.matches(".route(").count();
    for (at, _) in code.match_indices(".route(") {
        let rest = code[at + ".route(".len()..].trim_start();
        if let Some(literal) = rest.strip_prefix('"')
            && let Some(end) = literal.find('"')
        {
            paths.push(literal[..end].to_owned());
        }
    }
    (paths, calls)
}

/// Every `.rs` file under `src/`, by path relative to it, with its text.
fn sources() -> Vec<(String, String)> {
    fn walk(dir: &std::path::Path, root: &std::path::Path, out: &mut Vec<(String, String)>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            panic!("cannot read {}", dir.display());
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(&path, root, out);
            } else if path.extension().is_some_and(|e| e == "rs") {
                let name = path.strip_prefix(root).unwrap_or(&path);
                let name = name.to_string_lossy().replace('\\', "/");
                let Ok(text) = std::fs::read_to_string(&path) else {
                    panic!("cannot read {}", path.display());
                };
                out.push((name, text));
            }
        }
    }
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut out = Vec::new();
    walk(&root, &root, &mut out);
    out
}

/// Whether `file` is one of [`NOT_API`] (a file, or a directory of them).
fn not_api(file: &str) -> bool {
    NOT_API
        .iter()
        .any(|(name, _)| file == *name || file.starts_with(&format!("{name}/")))
}

#[test]
fn every_routed_path_is_in_the_table() {
    let table: BTreeSet<&str> = ROUTES.iter().map(|(path, _)| *path).collect();
    let sources = sources();
    assert!(
        sources.iter().any(|(file, _)| file == "lib.rs"),
        "the sources were not found"
    );
    let mut routed = BTreeSet::new();
    for (file, source) in sources.iter().filter(|(file, _)| !not_api(file)) {
        let (paths, calls) = routed_paths(source);
        assert_eq!(
            paths.len(),
            calls,
            "{file}: a .route( call without a literal path"
        );
        for path in paths {
            assert!(
                table.contains(path.as_str()),
                "{file} routes {path}, missing from ROUTES"
            );
            routed.insert(path);
        }
    }
    for path in &table {
        assert!(routed.contains(*path), "{path} is in ROUTES but not routed");
    }
    for (alias, route, methods) in SPEC_ALIASES {
        let served = ROUTES.iter().find(|(path, _)| path == route);
        assert!(
            served.is_some_and(|(_, served)| methods.iter().all(|m| served.contains(m))),
            "{alias}: {route} is not in ROUTES with {methods:?}"
        );
    }
}

#[test]
fn the_spec_documents_exactly_the_table() {
    let spec: serde_json::Value = match yaml_serde::from_str(crate::OPENAPI) {
        Ok(spec) => spec,
        Err(error) => panic!("openapi.yaml does not parse: {error}"),
    };
    let mut documented = BTreeSet::new();
    for (path, item) in spec["paths"].as_object().into_iter().flatten() {
        for method in METHODS {
            if item.get(method).is_some() {
                documented.insert((path.clone(), method.to_owned()));
            }
        }
    }
    let aliases = SPEC_ALIASES
        .iter()
        .map(|(alias, _, methods)| (*alias, *methods));
    let table: BTreeSet<(String, String)> = ROUTES
        .iter()
        .copied()
        .chain(aliases)
        .flat_map(|(path, methods)| {
            methods
                .iter()
                .map(move |method| (spec_path(path), (*method).to_owned()))
        })
        .collect();
    let undocumented: Vec<_> = table.difference(&documented).collect();
    let unserved: Vec<_> = documented.difference(&table).collect();
    assert!(
        undocumented.is_empty(),
        "served but not in the spec: {undocumented:?}"
    );
    assert!(
        unserved.is_empty(),
        "in the spec but not served: {unserved:?}"
    );
    // Every operation has a unique id, and every $ref resolves.
    let mut ids = BTreeSet::new();
    for (path, method) in &documented {
        let id = spec["paths"][path][method]["operationId"].as_str();
        assert!(
            id.is_some_and(|id| ids.insert(id.to_owned())),
            "{method} {path}: missing or duplicate operationId"
        );
    }
    // Every operation has one tag the spec declares: the docs page groups by it.
    let tags: BTreeSet<&str> = spec["tags"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|tag| tag["name"].as_str())
        .collect();
    for (path, method) in &documented {
        let tagged = spec["paths"][path][method]["tags"].as_array();
        assert!(
            tagged.is_some_and(|t| t.len() == 1 && t[0].as_str().is_some_and(|t| tags.contains(t))),
            "{method} {path}: needs exactly one tag from the spec's tags list"
        );
    }
    let mut refs = Vec::new();
    collect_refs(&spec, &mut refs);
    for reference in refs {
        let pointer = reference.strip_prefix('#').unwrap_or("!");
        assert!(
            spec.pointer(pointer).is_some(),
            "unresolved $ref {reference}"
        );
        // Codegen-friendly: refs name components, never their properties.
        assert_eq!(
            pointer.matches('/').count(),
            3,
            "$ref into a component's insides: {reference}"
        );
    }
}

/// Operations and schemas other code and docs depend on are in the spec.
#[test]
fn bundled_specification_parses_and_lists_prebuffer() {
    let spec: Result<serde_json::Value, _> = yaml_serde::from_str(crate::OPENAPI);
    let Ok(spec) = spec else {
        panic!("openapi.yaml does not parse");
    };
    let path = &spec["paths"]["/api/v1/torrents/{ih}/files/{file}/prebuffer"];
    for method in ["get", "post", "delete"] {
        assert!(path[method].is_object(), "{method} missing");
    }
    assert!(
        spec["paths"]["/api/v1/settings"]["put"].is_object(),
        "settings put missing"
    );
    assert!(
        spec["paths"]["/api/v1/settings"]["patch"].is_object(),
        "settings patch missing"
    );
    assert!(
        spec["paths"]["/api/v1/restart"]["post"].is_object(),
        "restart missing"
    );
    let resume = &spec["paths"]["/api/v1/torrents/{ih}/files/{file}/resume"];
    assert!(
        resume["put"].is_object() && resume["delete"].is_object(),
        "resume missing"
    );
    let schemas = &spec["components"]["schemas"];
    let required = |schema: &str| -> Vec<String> {
        schemas[schema]["required"]
            .as_array()
            .map(|r| {
                r.iter()
                    .filter_map(|v| v.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default()
    };
    // Every required field is a documented property.
    for schema in ["Prebuffer", "Stream", "Torrent"] {
        for field in required(schema) {
            assert!(
                schemas[schema]["properties"][&field].is_object(),
                "{schema}.{field} is required but not described"
            );
        }
    }
    assert!(required("Stream").contains(&"buffer_seconds".to_owned()));
    assert!(required("Torrent").contains(&"health".to_owned()));
}

fn collect_refs(value: &serde_json::Value, out: &mut Vec<String>) {
    match value {
        serde_json::Value::Object(map) => {
            for (key, value) in map {
                match value.as_str() {
                    Some(target) if key == "$ref" => out.push(target.to_owned()),
                    _ => collect_refs(value, out),
                }
            }
        }
        serde_json::Value::Array(items) => items.iter().for_each(|v| collect_refs(v, out)),
        _ => {}
    }
}

#[tokio::test]
async fn the_router_serves_exactly_the_table() {
    use std::sync::Arc;

    use axum::{
        body::Body,
        http::{Request, StatusCode, header},
    };
    use tower::ServiceExt;

    let engine = seedpipe_engine::Engine::start(seedpipe_engine::EngineConfig {
        listen: None,
        dht: false,
        upnp: false,
        ..seedpipe_engine::EngineConfig::default()
    })
    .await;
    let auth: Arc<dyn crate::Authenticator> = Arc::new(crate::NoAuth);
    let settings = Arc::new(crate::SettingsService::new(
        None,
        engine.config().clone(),
        Default::default(),
        None,
    ));
    let app = crate::with_settings_api(
        crate::router_with(engine.clone(), auth.clone()),
        engine.clone(),
        auth.clone(),
        settings,
    );
    let network = crate::NetworkAccess::new(Arc::new(seedpipe_engine::MemStore::default()));
    let app = crate::with_network_access_api(app, Arc::downgrade(&network), auth.clone());
    let app =
        crate::with_access_requests(app, auth.clone(), Arc::new(crate::AccessRequests::new("t")));
    let app = crate::with_pairing_api(app, auth, Arc::new(crate::Pairing::new("t")))
        // Unrouted paths get a status no handler sends.
        .fallback(|| async { StatusCode::IM_A_TEAPOT })
        // Network access answers this device only.
        .layer(axum::Extension(crate::auth::LoopbackPeer(true)));
    // A hash nothing is registered under: handlers answer 404 themselves.
    let hash = "0123456789abcdef0123456789abcdef01234567";
    let aliases = SPEC_ALIASES
        .iter()
        .map(|(alias, _, methods)| (*alias, *methods));
    for (path, methods) in ROUTES.iter().copied().chain(aliases) {
        let uri = path
            .replace("{ih}", hash)
            .replace("{file}", "0")
            .replace("{session}", "1")
            .replace("{*name}", "a.mkv")
            .replace("{name}", hash);
        let uri = if path == "/stream" {
            format!("{uri}?link={hash}")
        } else {
            uri
        };
        for method in METHODS {
            let request = Request::builder()
                .method(method.to_ascii_uppercase().as_str())
                .uri(&uri)
                .header(header::HOST, "127.0.0.1")
                .body(Body::empty());
            let Ok(request) = request else {
                panic!("bad request for {uri}");
            };
            let status = match app.clone().oneshot(request).await {
                Ok(response) => response.status(),
                Err(never) => match never {},
            };
            assert_ne!(
                status,
                StatusCode::IM_A_TEAPOT,
                "{method} {path} is not routed"
            );
            let served =
                methods.contains(&method) || (method == "head" && methods.contains(&"get"));
            if served {
                assert_ne!(status, StatusCode::METHOD_NOT_ALLOWED, "{method} {path}");
            } else {
                assert_eq!(
                    status,
                    StatusCode::METHOD_NOT_ALLOWED,
                    "{method} {path} is served"
                );
            }
        }
    }
    engine.shutdown().await;
}

/// Built without `api-docs`, the router has no docs page.
#[cfg(not(feature = "api-docs"))]
#[tokio::test]
async fn without_the_api_docs_feature_there_is_no_docs_page() {
    use axum::{
        body::Body,
        http::{Request, StatusCode},
    };
    use tower::ServiceExt;

    let engine = seedpipe_engine::Engine::start(seedpipe_engine::EngineConfig {
        listen: None,
        dht: false,
        upnp: false,
        ..seedpipe_engine::EngineConfig::default()
    })
    .await;
    let app = crate::router(engine.clone());
    for uri in ["/api/docs", "/api/docs/try.js", "/api/docs/app.css"] {
        let request = Request::builder()
            .uri(uri)
            .header("host", "127.0.0.1")
            .body(Body::empty());
        let status = match app.clone().oneshot(request.unwrap_or_default()).await {
            Ok(response) => response.status(),
            Err(never) => match never {},
        };
        assert_eq!(status, StatusCode::NOT_FOUND, "{uri}");
    }
    engine.shutdown().await;
}
