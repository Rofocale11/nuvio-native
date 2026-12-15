//! Private media and browser progress routes shared by both playback sources.

use axum::{
    Json, Router,
    extract::{Path, State},
    http::{HeaderMap, Method, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use seedpipe_engine::{EngineError, Entry};
use serde::Deserialize;

use super::Ui;

pub(super) fn routes() -> Router<Ui> {
    Router::new()
        .route("/player/{ih}/{file}/tracks", get(tracks))
        .route("/player/{ih}/{file}/stats", get(stats))
        .route("/player/{ih}/{file}/media", get(media))
        .route("/player/{ih}/{file}/position", post(position))
}

fn entry(ui: &Ui, ih: &str, file: u32) -> Result<Entry, StatusCode> {
    let entry = crate::api::get_entry(&ui.engine, ih).map_err(|_| StatusCode::NOT_FOUND)?;
    if !entry.file(file).is_some_and(|file| {
        !file.padding && file.path.last().is_some_and(|name| crate::is_media(name))
    }) {
        return Err(StatusCode::NOT_FOUND);
    }
    Ok(entry)
}

async fn stats(
    State(ui): State<Ui>,
    Path((ih, file)): Path<(String, u32)>,
) -> Result<Response, StatusCode> {
    let entry = entry(&ui, &ih, file)?;
    let file_size = entry.file(file).ok_or(StatusCode::NOT_FOUND)?.len;
    let status = entry.status();
    let (download_bytes_per_sec, upload_bytes_per_sec) = crate::api::torrent_rates(&entry);
    let value = serde_json::json!({
        "download_bytes_per_sec": download_bytes_per_sec,
        "upload_bytes_per_sec": upload_bytes_per_sec,
        "connected_seeders": status.connected_seeders.min(status.peers),
        "peers": status.peers,
        "file_size": file_size,
        "torrent_size": entry.total_len(),
        "bytes_received": status.bytes_received,
        "pieces_resident": status.pieces_resident,
        "pieces_total": status.pieces_total,
    });
    Ok(([(header::CACHE_CONTROL, "no-store")], Json(value)).into_response())
}

async fn tracks(
    State(ui): State<Ui>,
    Path((ih, file)): Path<(String, u32)>,
) -> Result<Response, StatusCode> {
    let entry = entry(&ui, &ih, file)?;
    let value = crate::api::media_tracks(entry, file).await;
    Ok(([(header::CACHE_CONTROL, "no-store")], Json(value)).into_response())
}

async fn media(
    State(ui): State<Ui>,
    Path((ih, file)): Path<(String, u32)>,
    method: Method,
    headers: HeaderMap,
) -> Response {
    if let Err(status) = entry(&ui, &ih, file) {
        return status.into_response();
    }
    // Browser positions are authoritative. Reads made for buffering, seeking
    // and demuxing must never be sampled as playback positions.
    crate::serve_media_range(ui.engine, &ih, &file.to_string(), &method, &headers, true).await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Position {
    position_ms: u64,
    duration_ms: Option<u64>,
}

async fn position(
    State(ui): State<Ui>,
    Path((ih, file)): Path<(String, u32)>,
    Json(input): Json<Position>,
) -> Result<StatusCode, StatusCode> {
    const LIMIT: u64 = 1000 * 3600 * 1000;
    if input.position_ms > LIMIT
        || input.duration_ms.is_some_and(|duration| {
            duration == 0 || duration > LIMIT || input.position_ms > duration
        })
    {
        return Err(StatusCode::BAD_REQUEST);
    }
    let entry = entry(&ui, &ih, file)?;
    match ui
        .engine
        .set_resume_time(
            entry.info_hash(),
            file,
            input.position_ms,
            input.duration_ms,
        )
        .await
    {
        Ok(()) => Ok(StatusCode::NO_CONTENT),
        Err(EngineError::NotFound) => Err(StatusCode::NOT_FOUND),
        Err(_) => Err(StatusCode::CONFLICT),
    }
}
