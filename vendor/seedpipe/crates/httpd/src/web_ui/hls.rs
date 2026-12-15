//! The console's desktop HLS routes (`/ui/hls/...`), on the session manager
//! the API shares ([`crate::Hls`]), behind the console's own access checks.

use axum::{
    Json, Router,
    extract::{Path, State},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde::Deserialize;

use super::Ui;

const MANIFEST: &str = "index.m3u8";

pub(super) fn routes() -> Router<Ui> {
    Router::new()
        .route("/torrents/{ih}/hls", post(start))
        .route("/hls/{id}", get(session_status).delete(close))
        .route("/hls/{id}/rate", post(rate))
        .route("/hls/{id}/subs/{file}", get(subtitle))
        .route("/hls/{id}/{file}", get(asset))
}

fn manager(ui: &Ui) -> Result<&crate::Hls, StatusCode> {
    ui.hls.as_ref().ok_or(StatusCode::NOT_FOUND)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Start {
    file: u32,
    #[serde(default)]
    start_ms: u64,
    audio: Option<String>,
}

async fn start(
    State(ui): State<Ui>,
    Path(ih): Path<String>,
    Json(input): Json<Start>,
) -> Result<(StatusCode, Json<serde_json::Value>), StatusCode> {
    let id = manager(&ui)?
        .begin(&ih, input.file, input.start_ms, input.audio.as_deref())
        .map_err(|refusal| refusal.status())?;
    Ok((
        StatusCode::ACCEPTED,
        Json(serde_json::json!({ "url": format!("/ui/hls/{id}") })),
    ))
}

async fn session_status(
    State(ui): State<Ui>,
    Path(id): Path<String>,
) -> Result<Response, StatusCode> {
    let status = manager(&ui)?
        .status(&id)
        .await
        .ok_or(StatusCode::NOT_FOUND)?;
    let status = status.json(&format!("/ui/hls/{id}/{MANIFEST}"), None);
    Ok(([(header::CACHE_CONTROL, "no-store")], Json(status)).into_response())
}

async fn close(State(ui): State<Ui>, Path(id): Path<String>) -> Result<StatusCode, StatusCode> {
    manager(&ui)?.close(&id).await;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Rate {
    percent: u16,
}

async fn rate(
    State(ui): State<Ui>,
    Path(id): Path<String>,
    Json(input): Json<Rate>,
) -> Result<StatusCode, StatusCode> {
    manager(&ui)?
        .rate(&id, input.percent)
        .await
        .map_err(|refusal| refusal.status())?;
    Ok(StatusCode::NO_CONTENT)
}

async fn subtitle(
    State(ui): State<Ui>,
    Path((id, file)): Path<(String, String)>,
) -> Result<Response, StatusCode> {
    manager(&ui)?.subtitle(&id, &file).await
}

async fn asset(
    State(ui): State<Ui>,
    Path((id, file)): Path<(String, String)>,
) -> Result<Response, StatusCode> {
    manager(&ui)?.asset(&id, &file).await
}

#[cfg(test)]
#[cfg(unix)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn private_routes_enforce_origin_capacity_and_session_lifetime() {
        use axum::{
            Extension,
            body::{Body, to_bytes},
            http::{Method, Request},
        };
        use seedpipe_engine::Engine;
        use std::os::unix::fs::PermissionsExt;
        use std::{sync::Arc, time::Duration};
        use tower::ServiceExt;

        let dir = tempfile::tempdir().expect("test directory");
        let worker = dir.path().join("test-worker");
        std::fs::write(
            &worker,
            r#"#!/bin/sh
if [ "$1" = "--check" ]; then exit 0; fi
printf '{"start_ms":150000,"duration_ms":300000}' > timing.json
printf 'segment' > segment00000.ts
printf 'WEBVTT\n\n00:00:02.000 --> 00:00:03.000\nExample\n' > subs-4.vtt
: > subs-5.vtt
printf '#EXTM3U\n#EXTINF:2,\nsegment00000.ts\n' > index.m3u8
exec sleep 30
"#,
        )
        .expect("write worker");
        std::fs::set_permissions(&worker, std::fs::Permissions::from_mode(0o700))
            .expect("executable worker");
        let engine = Engine::start(seedpipe_engine::EngineConfig {
            dht: false,
            upnp: false,
            listen: None,
            ..Default::default()
        })
        .await;
        let mut metainfo =
            b"d4:infod6:lengthi1048576e4:name9:movie.mkv12:piece lengthi262144e6:pieces80:"
                .to_vec();
        metainfo.extend_from_slice(&[7; 80]);
        metainfo.extend_from_slice(b"ee");
        let meta = seedpipe_engine::Meta::from_torrent(&metainfo).expect("valid fixture");
        let torrent = engine
            .add(meta, seedpipe_engine::AddOptions::default())
            .expect("register fixture");
        let base = format!("/ui/torrents/{}", torrent.info_hash().as_string());
        let app = super::super::with_web_ui(
            Router::new(),
            engine.clone(),
            Arc::new(crate::NoAuth),
            super::super::WebUiOptions {
                hls: Some(
                    crate::Hls::start(engine.clone(), worker)
                        .await
                        .expect("worker check"),
                ),
                ..Default::default()
            },
        )
        .await
        .expect("console")
        .layer(Extension(crate::auth::LoopbackPeer(true)));
        let request = |method: Method, path: String, origin: &'static str, body: &'static str| {
            let app = app.clone();
            async move {
                app.oneshot(
                    Request::builder()
                        .method(method)
                        .uri(path)
                        .header(header::HOST, "127.0.0.1:7373")
                        .header(header::ORIGIN, origin)
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(body))
                        .expect("build request"),
                )
                .await
                .expect("response")
            }
        };
        let local = "http://127.0.0.1:7373";
        let playable = request(Method::GET, format!("{base}/watch?file=0"), local, "").await;
        assert_eq!(playable.status(), StatusCode::OK);
        let html = to_bytes(playable.into_body(), 128 << 10)
            .await
            .expect("page");
        assert!(String::from_utf8_lossy(&html).contains("data-hls-start"));

        let create = || {
            request(
                Method::POST,
                format!("{base}/hls"),
                local,
                r#"{"file":0,"start_ms":151000}"#,
            )
        };
        let cross_site = request(
            Method::POST,
            format!("{base}/hls"),
            "https://example.com",
            r#"{"file":0}"#,
        )
        .await;
        assert_eq!(cross_site.status(), StatusCode::FORBIDDEN);
        let created = create().await;
        assert_eq!(created.status(), StatusCode::ACCEPTED);
        let json = to_bytes(created.into_body(), 4096)
            .await
            .expect("session JSON");
        let json: serde_json::Value = serde_json::from_slice(&json).expect("valid session JSON");
        let session = json["url"].as_str().expect("session URL");
        let wait_for_worker = async {
            loop {
                let ready = request(Method::GET, session.to_owned(), local, "").await;
                let json = to_bytes(ready.into_body(), 4096)
                    .await
                    .expect("status JSON");
                let json: serde_json::Value =
                    serde_json::from_slice(&json).expect("valid status JSON");
                if json["state"] == "ready" {
                    assert_eq!(json["start_ms"], 150000);
                    assert_eq!(json["duration_ms"], 300000);
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(3), wait_for_worker)
            .await
            .expect("test worker completed");
        let manifest = request(Method::GET, format!("{session}/index.m3u8"), local, "").await;
        assert_eq!(manifest.status(), StatusCode::OK);
        assert_eq!(
            manifest.headers()[header::CONTENT_TYPE],
            "application/vnd.apple.mpegurl"
        );
        let segment = request(Method::GET, format!("{session}/segment00000.ts"), local, "").await;
        assert_eq!(
            to_bytes(segment.into_body(), 4096).await.expect("asset"),
            "segment"
        );
        let subtitle_url = |id| format!("{session}/subs/{id}.vtt");
        let subtitle = request(Method::GET, subtitle_url(4), local, "").await;
        assert_eq!(subtitle.status(), StatusCode::OK);
        assert_eq!(
            subtitle.headers()[header::CONTENT_TYPE],
            "text/vtt; charset=utf-8"
        );
        assert!(
            to_bytes(subtitle.into_body(), 4096)
                .await
                .expect("subtitle")
                .starts_with(b"WEBVTT")
        );
        for missing in [5, 6] {
            assert_eq!(
                request(Method::GET, subtitle_url(missing), local, "")
                    .await
                    .status(),
                StatusCode::NO_CONTENT
            );
        }
        for (origin, body, status) in [
            (local, r#"{"percent":201}"#, StatusCode::BAD_REQUEST),
            (
                "https://example.com",
                r#"{"percent":150}"#,
                StatusCode::FORBIDDEN,
            ),
            (local, r#"{"percent":150}"#, StatusCode::NO_CONTENT),
        ] {
            assert_eq!(
                request(Method::POST, format!("{session}/rate"), origin, body)
                    .await
                    .status(),
                status
            );
        }
        let internal = request(Method::GET, format!("{session}/timing.json"), local, "").await;
        assert_eq!(internal.status(), StatusCode::NOT_FOUND);
        assert_eq!(create().await.status(), StatusCode::ACCEPTED);
        assert_eq!(create().await.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(
            request(Method::DELETE, session.to_owned(), local, "")
                .await
                .status(),
            StatusCode::NO_CONTENT
        );
        assert_eq!(
            request(Method::GET, session.to_owned(), local, "")
                .await
                .status(),
            StatusCode::NOT_FOUND
        );
        assert_eq!(create().await.status(), StatusCode::ACCEPTED);
        drop(app);
        engine.shutdown().await;
    }
}
