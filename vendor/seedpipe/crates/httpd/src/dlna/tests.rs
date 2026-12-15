#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::net::{Ipv4Addr, Ipv6Addr};

use axum::{body::Body, http::Request as HttpRequest};
use tower::ServiceExt;

use super::*;

const HASH: &str = "0123456789abcdef0123456789abcdef01234567";

fn hash() -> Id20 {
    Id20::from_str(HASH).unwrap()
}

#[test]
fn object_ids_round_trip() {
    for object in [
        Object::Root,
        Object::Continue,
        Object::Torrent(hash()),
        Object::File(hash(), 3),
        Object::Resumed(hash(), 12),
    ] {
        assert_eq!(Object::parse(&object.id()), Some(object), "{object:?}");
    }
    assert_eq!(Object::File(hash(), 3).parent(), format!("t/{HASH}"));
    assert_eq!(Object::Resumed(hash(), 3).parent(), "c");
    assert_eq!(Object::Torrent(hash()).parent(), "0");
    assert_eq!(Object::Root.parent(), "-1");
    for bad in [
        "",
        "1",
        "t/",
        "t/zz",
        "f/x",
        &format!("f/{HASH}"),
        &format!("f/{HASH}/x"),
        &format!("q/{HASH}/1"),
    ] {
        assert_eq!(Object::parse(bad), None, "{bad}");
    }
}

#[test]
fn only_lan_and_link_local_peers_count() {
    for ok in [
        IpAddr::from(Ipv4Addr::new(192, 168, 1, 20)),
        Ipv4Addr::new(10, 0, 0, 7).into(),
        Ipv4Addr::new(172, 16, 3, 4).into(),
        Ipv4Addr::new(169, 254, 1, 1).into(),
        "fe80::1".parse().unwrap(),
        "fd12:3456::1".parse().unwrap(),
        // An IPv4 peer on a dual-stack socket.
        "::ffff:192.168.1.20".parse().unwrap(),
    ] {
        assert!(lan_peer(ok), "{ok}");
    }
    for no in [
        IpAddr::from(Ipv4Addr::new(8, 8, 8, 8)),
        Ipv4Addr::new(100, 64, 0, 1).into(),
        Ipv4Addr::new(172, 32, 0, 1).into(),
        "2001:db8::1".parse().unwrap(),
        "::ffff:8.8.8.8".parse().unwrap(),
        // Loopback: a local proxy or tunnel speaks for anyone.
        Ipv4Addr::LOCALHOST.into(),
        Ipv4Addr::new(127, 0, 0, 2).into(),
        Ipv6Addr::LOCALHOST.into(),
        "::ffff:127.0.0.1".parse().unwrap(),
    ] {
        assert!(!lan_peer(no), "{no}");
    }
}

#[test]
fn the_uuid_is_stable_for_a_secret_and_well_formed() {
    let a = DlnaServer::new("seedpipe on nas", Some(&[7; 32])).unwrap();
    let b = DlnaServer::new("another name", Some(&[7; 32])).unwrap();
    let c = DlnaServer::new("seedpipe on nas", Some(&[8; 32])).unwrap();
    assert_eq!(a.uuid(), b.uuid(), "the secret alone decides");
    assert_ne!(a.uuid(), c.uuid());
    let named = DlnaServer::new("seedpipe on nas", None).unwrap();
    assert_eq!(
        named.uuid(),
        DlnaServer::new("seedpipe on nas", None).unwrap().uuid()
    );
    let parts: Vec<usize> = a.uuid().split('-').map(str::len).collect();
    assert_eq!(parts, [8, 4, 4, 4, 12]);
    assert_eq!(&a.uuid()[14..15], "5", "version 5");
}

#[test]
fn media_credentials_name_one_file_and_expire() {
    let server = DlnaServer::new("x", Some(&[1; 32])).unwrap();
    let credential = server.credential(hash(), 2, 1_000);
    assert!(server.verify(hash(), 2, &credential, 999));
    assert!(!server.verify(hash(), 2, &credential, 1_000), "expired");
    assert!(!server.verify(hash(), 3, &credential, 0), "another file");
    let other = Id20::from_str("1123456789abcdef0123456789abcdef01234567").unwrap();
    assert!(!server.verify(other, 2, &credential, 0), "another torrent");
    let later = credential.replacen("1000.", "9000.", 1);
    assert!(!server.verify(hash(), 2, &later, 0), "the expiry is signed");
    // Another server's key (another secret) does not verify it.
    let stranger = DlnaServer::new("x", Some(&[2; 32])).unwrap();
    assert!(!stranger.verify(hash(), 2, &credential, 0));
    for junk in ["", "1000", "1000.zz", "x.00"] {
        assert!(!server.verify(hash(), 2, junk, 0), "{junk}");
    }
}

async fn app() -> (Engine, Router) {
    let engine = Engine::start(seedpipe_engine::EngineConfig {
        listen: None,
        dht: false,
        upnp: false,
        ..Default::default()
    })
    .await;
    let server = Arc::new(DlnaServer::new("seedpipe on test", Some(&[3; 32])).unwrap());
    server.advertise(Some("192.168.1.5:7373".parse().unwrap()));
    let router = with_dlna(Router::new(), engine.clone(), server);
    (engine, router)
}

async fn call(
    app: &Router,
    peer: &str,
    request: HttpRequest<Body>,
) -> (StatusCode, HeaderMap, String) {
    let peer: SocketAddr = peer.parse().unwrap();
    let app = app.clone().layer(axum::Extension(ConnectInfo(peer)));
    let response = app.oneshot(request).await.unwrap();
    let (parts, body) = response.into_parts();
    let body = axum::body::to_bytes(body, 1 << 20).await.unwrap();
    (
        parts.status,
        parts.headers,
        String::from_utf8_lossy(&body).into_owned(),
    )
}

fn get(uri: &str, host: &str) -> HttpRequest<Body> {
    HttpRequest::get(uri)
        .header(header::HOST, host)
        .body(Body::empty())
        .unwrap()
}

fn control(service: &str, action: &str, body: &str) -> HttpRequest<Body> {
    HttpRequest::post(format!("/dlna/{service}/control"))
        .header(header::HOST, "192.168.1.5:7373")
        .header(header::CONTENT_TYPE, "text/xml; charset=\"utf-8\"")
        .header(
            "soapaction",
            format!(
                "\"urn:schemas-upnp-org:service:{}:1#{action}\"",
                if service == "cds" {
                    "ContentDirectory"
                } else {
                    "ConnectionManager"
                }
            ),
        )
        .body(Body::from(body.to_owned()))
        .unwrap()
}

fn browse_body(id: &str, flag: &str) -> String {
    format!(
        r#"<?xml version="1.0"?><s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/"><s:Body><u:Browse xmlns:u="urn:schemas-upnp-org:service:ContentDirectory:1"><ObjectID>{id}</ObjectID><BrowseFlag>{flag}</BrowseFlag><Filter>*</Filter><StartingIndex>0</StartingIndex><RequestedCount>0</RequestedCount><SortCriteria></SortCriteria></u:Browse></s:Body></s:Envelope>"#
    )
}

#[tokio::test]
async fn descriptions_are_served_to_lan_peers_by_ip_only() {
    let (engine, app) = app().await;
    let (status, headers, body) = call(
        &app,
        "192.168.1.20:5000",
        get("/dlna/device.xml", "192.168.1.5:7373"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        headers[header::CONTENT_TYPE]
            .to_str()
            .unwrap()
            .starts_with("text/xml")
    );
    assert!(body.contains("<friendlyName>seedpipe on test</friendlyName>"));
    let (status, _, body) = call(
        &app,
        "192.168.1.20:5000",
        get("/dlna/cds.xml", "192.168.1.5:7373"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("<name>Browse</name>"));
    // Off the LAN, or by name (DNS rebinding): refused.
    let (status, _, _) = call(
        &app,
        "203.0.113.9:5000",
        get("/dlna/device.xml", "192.168.1.5:7373"),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    for host in [
        "evil.example:7373",
        // Another of this host's addresses, or the right one on another port.
        "10.0.0.5:7373",
        "192.168.1.5:80",
        "192.168.1.5",
        "127.0.0.1:7373",
    ] {
        let (status, _, _) = call(&app, "192.168.1.20:5000", get("/dlna/device.xml", host)).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{host}");
    }
    engine.shutdown().await;
}

/// A reverse proxy or tunnel on this host connects from loopback (or this
/// host's LAN address) on behalf of anyone, whatever `X-Forwarded-For` says:
/// never served.
#[tokio::test]
async fn loopback_peers_are_refused() {
    let (engine, app) = app().await;
    // This host's own LAN address too: a proxy that targets it, not loopback.
    for peer in [
        "127.0.0.1:5000",
        "[::1]:5000",
        "[::ffff:127.0.0.1]:5000",
        "192.168.1.5:5000",
        "[::ffff:192.168.1.5]:5000",
    ] {
        for forwarded in [None, Some("203.0.113.9"), Some("192.168.1.20")] {
            let mut request = control("cds", "Browse", &browse_body("0", "BrowseDirectChildren"));
            if let Some(forwarded) = forwarded {
                request
                    .headers_mut()
                    .insert("x-forwarded-for", forwarded.parse().unwrap());
            }
            let (status, _, _) = call(&app, peer, request).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{peer} {forwarded:?}");
        }
        let (status, _, _) = call(&app, peer, get("/dlna/device.xml", "192.168.1.5:7373")).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{peer}");
    }
    engine.shutdown().await;
}

/// Until SSDP has an address to advertise, nothing is answered.
#[tokio::test]
async fn nothing_is_served_without_an_advertised_address() {
    let engine = Engine::start(seedpipe_engine::EngineConfig {
        listen: None,
        dht: false,
        upnp: false,
        ..Default::default()
    })
    .await;
    let server = Arc::new(DlnaServer::new("seedpipe on test", Some(&[3; 32])).unwrap());
    let app = with_dlna(Router::new(), engine.clone(), server.clone());
    let device = || get("/dlna/device.xml", "192.168.1.5:7373");
    assert_eq!(
        call(&app, "192.168.1.20:5000", device()).await.0,
        StatusCode::FORBIDDEN
    );
    server.advertise(Some("192.168.1.5:7373".parse().unwrap()));
    assert_eq!(
        call(&app, "192.168.1.20:5000", device()).await.0,
        StatusCode::OK
    );
    // The address moved: the old one is refused.
    server.advertise(Some("192.168.1.6:7373".parse().unwrap()));
    assert_eq!(
        call(&app, "192.168.1.20:5000", device()).await.0,
        StatusCode::FORBIDDEN
    );
    engine.shutdown().await;
}

/// A body made to be slow to scan (thousands of unclosed tags) is refused
/// at once, and the scanner itself is linear in it.
#[tokio::test]
async fn hostile_soap_bodies_are_cheap() {
    let (engine, app) = app().await;
    let hostile = "<a".repeat(4 << 10);
    let started = std::time::Instant::now();
    for name in [
        "ObjectID",
        "BrowseFlag",
        "StartingIndex",
        "RequestedCount",
        "a",
    ] {
        assert_eq!(xml::arg(&hostile, name), None);
    }
    let names = "<ObjectID<".repeat(1600);
    assert_eq!(xml::arg(&names, "BrowseFlag"), None);
    assert!(
        started.elapsed() < std::time::Duration::from_millis(200),
        "{:?}",
        started.elapsed()
    );
    let (status, _, body) = call(
        &app,
        "192.168.1.20:5000",
        control("cds", "Browse", &hostile),
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(body.contains("<errorCode>402</errorCode>"), "{body}");
    engine.shutdown().await;
}

#[tokio::test]
async fn an_empty_library_browses_to_an_empty_root() {
    let (engine, app) = app().await;
    let (status, headers, body) = call(
        &app,
        "192.168.1.20:5000",
        control("cds", "Browse", &browse_body("0", "BrowseDirectChildren")),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(headers.contains_key("ext"));
    assert!(body.contains("<NumberReturned>0</NumberReturned><TotalMatches>0</TotalMatches>"));
    let (_, _, root) = call(
        &app,
        "192.168.1.20:5000",
        control("cds", "Browse", &browse_body("0", "BrowseMetadata")),
    )
    .await;
    assert!(root.contains("container id=&quot;0&quot; parentID=&quot;-1&quot;"));
    // Unknown objects, actions and flags are UPnP errors.
    let (status, _, body) = call(
        &app,
        "192.168.1.20:5000",
        control(
            "cds",
            "Browse",
            &browse_body(&format!("t/{HASH}"), "BrowseDirectChildren"),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(body.contains("<errorCode>701</errorCode>"));
    let (_, _, body) = call(
        &app,
        "192.168.1.20:5000",
        control("cds", "Browse", &browse_body("0", "Sideways")),
    )
    .await;
    assert!(body.contains("<errorCode>402</errorCode>"));
    let (_, _, body) = call(
        &app,
        "192.168.1.20:5000",
        control("cds", "DestroyObject", ""),
    )
    .await;
    assert!(body.contains("<errorCode>401</errorCode>"), "read-only");
    engine.shutdown().await;
}

#[tokio::test]
async fn connection_manager_and_samsung_extras_answer() {
    let (engine, app) = app().await;
    let (status, _, body) = call(
        &app,
        "192.168.1.20:5000",
        control("cms", "GetProtocolInfo", ""),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("<Source>http-get:*:video/mp4:*,"));
    let (_, _, body) = call(
        &app,
        "192.168.1.20:5000",
        control("cds", "X_GetFeatureList", ""),
    )
    .await;
    assert!(body.contains("samsung.com_BASICVIEW"));
    let (_, _, body) = call(
        &app,
        "192.168.1.20:5000",
        control("cds", "GetSystemUpdateID", ""),
    )
    .await;
    // An empty library: only the day the links are signed for counts, so a
    // TV re-reads its folders when the links are re-signed.
    let day = (expires_now() / DAY) as u32;
    assert!(body.contains(&format!("<Id>{day}</Id>")), "{body}");
    let subscribe = HttpRequest::builder()
        .method("SUBSCRIBE")
        .uri("/dlna/cds/event")
        .header(header::HOST, "192.168.1.5:7373")
        .body(Body::empty())
        .unwrap();
    let (status, headers, _) = call(&app, "192.168.1.20:5000", subscribe).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers["timeout"], "Second-1800");
    engine.shutdown().await;
}

#[tokio::test]
async fn unknown_paths_and_methods_are_not_found() {
    let (engine, app) = app().await;
    let lan = "192.168.1.20:5000";
    for (method, uri) in [
        ("GET", "/dlna/nope"),
        ("GET", "/dlna/cds/control"),
        ("POST", "/dlna/device.xml"),
        ("DELETE", "/dlna/media/1.00/x/0/a.mkv"),
        ("GET", "/dlna/media/1.00"),
    ] {
        let request = HttpRequest::builder()
            .method(method)
            .uri(uri)
            .header(header::HOST, "192.168.1.5:7373")
            .body(Body::empty())
            .unwrap();
        assert_eq!(
            call(&app, lan, request).await.0,
            StatusCode::NOT_FOUND,
            "{method} {uri}"
        );
    }
    let head = HttpRequest::head("/dlna/device.xml")
        .header(header::HOST, "192.168.1.5:7373")
        .body(Body::empty())
        .unwrap();
    assert_eq!(call(&app, lan, head).await.0, StatusCode::OK);
    engine.shutdown().await;
}
