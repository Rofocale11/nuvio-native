//! Read-only snapshots for the daemon and an individual torrent.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::problem::Problem;
use axum::{
    Extension, Json,
    extract::{Path, State},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};
use seedpipe_engine::{Engine, EngineError, StreamHealth, TorrentHandle, metrics::DIAL_OUTCOMES};
use serde_json::{Value, json};

#[derive(Clone)]
pub(crate) struct ProfileName(pub &'static str);

#[derive(Default)]
pub(crate) struct Readers {
    pub active: usize,
    pub paused: usize,
    pub waiting: usize,
    pub stalled: usize,
    /// Streams whose download is too slow for smooth playback.
    pub slow: usize,
    /// Prebuffer sessions: not players, so in none of the counts above.
    pub prebuffers: usize,
}

pub(crate) fn readers(engine: &Engine, torrents: &[TorrentHandle]) -> Readers {
    let warning = Duration::from_micros(engine.config().sched.stall_ladder[2]);
    let mut counts = Readers::default();
    for stream in torrents.iter().flat_map(TorrentHandle::stream_statuses) {
        if stream.prebuffer {
            counts.prebuffers += 1;
        } else if stream.paused {
            counts.paused += 1;
        } else {
            counts.active += 1;
            counts.slow += usize::from(stream.health == StreamHealth::TooSlow);
            if let Some(wait) = stream.waiting {
                counts.waiting += 1;
                counts.stalled += usize::from(wait >= warning);
            }
        }
    }
    counts
}

/// Seconds of media the ready buffer holds at `needed` bytes/s, to 0.1 s.
pub(crate) fn buffer_seconds(ready_bytes: u64, needed: Option<u64>) -> Option<f64> {
    let needed = needed.filter(|&n| n > 0)?;
    Some((ready_bytes as f64 / needed as f64 * 10.0).round() / 10.0)
}

/// The cache burst for `/api/v1/status` (bytes).
fn burst_json(burst: &seedpipe_engine::BurstStatus) -> Value {
    json!({
        "state": burst.state.as_str(),
        "base_bytes": burst.base,
        "target_bytes": burst.target,
        "limit_bytes": burst.limit,
        "max_bytes": burst.max,
        // Unlimited (the default on desktop until the host is measured) as null.
        "allowance_bytes": (burst.allowance != u64::MAX).then_some(burst.allowance),
    })
}

fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

fn now_ms() -> u64 {
    millis(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default(),
    )
}

fn snapshot(body: Value) -> Response {
    ([(header::CACHE_CONTROL, "no-store")], Json(body)).into_response()
}

pub(crate) async fn daemon(
    State(engine): State<Engine>,
    profile: Option<Extension<ProfileName>>,
    update: Option<Extension<crate::update::UpdateCheck>>,
    hls: Option<Extension<crate::hls::Hls>>,
) -> Response {
    let torrents = engine.list();
    let counts = readers(&engine, &torrents);
    let cache = engine.pool().stats();
    let sl = seedpipe_types::SLAB_LEN as u64;
    let config = engine.config();
    let services = config.services();
    let burst = engine.burst_status();
    snapshot(json!({
        "sampled_at_unix_ms": now_ms(),
        "version": seedpipe_types::build::VERSION,
        "build": {
            "commit": seedpipe_types::build::COMMIT,
            "date": seedpipe_types::build::DATE,
        },
        "uptime_ms": millis(engine.uptime()),
        "profile": profile.map(|Extension(profile)| profile.0),
        "torrents": torrents.len(),
        "cache": {
            "configured_bytes": config.cache_bytes,
            "budget_bytes": cache.cap * sl,
            "charged_bytes": cache.used * sl,
            "live_bytes": cache.live * sl,
            "hot_free_bytes": cache.hot * sl,
            "orphan_bytes": cache.orphans * sl,
            "cross_torrent_evictions": cache.steals,
            "burst": burst_json(&burst),
        },
        "streams": {
            "active": counts.active, "paused": counts.paused,
            "waiting": counts.waiting, "stalled": counts.stalled, "slow": counts.slow,
            "prebuffers": counts.prebuffers,
            "stall_warnings_total": engine.stall_warnings(),
        },
        "limits": {
            "peers_per_torrent": config.peer_target,
            "dials_per_torrent": config.dial_concurrency,
            "http_connections": crate::MAX_CONNECTIONS,
            "stall_warning_ms": config.sched.stall_ladder[2] / 1000,
            "stall_timeout_ms": config.sched.stall_ladder[3] / 1000,
        },
        "network": {
            "bt_port": engine.peer_port(), "bt_port_error": engine.listen_error(),
            "dht": services.dht, "public_trackers": config.dht && config.public_trackers,
            "upnp": services.upnp, "natpmp": services.natpmp, "lsd": services.lsd,
            "egress": engine.egress(),
        },
        "persistence": {
            "enabled": engine.is_persistent(),
            "status": engine.persistence(),
            "error": engine.store_error(),
        },
        "update": update.map(|Extension(check)| check.status()),
        // Desktop HLS: the worker was found and passed its check.
        "hls": hls.is_some(),
    }))
}

/// `GET /api/v1/torrents/{ih}/debug`: the scheduler's report as plain text, for
/// diagnosing stalls where no logs are kept (the TV). The format is unstable.
pub(crate) async fn debug(State(engine): State<Engine>, Path(ih): Path<String>) -> Response {
    let torrent = match crate::api::get_entry(&engine, &ih) {
        Ok(seedpipe_engine::Entry::Active(torrent)) => torrent,
        Ok(seedpipe_engine::Entry::Stored(_)) => {
            return Problem::new(
                StatusCode::CONFLICT,
                "torrent-not-loaded",
                "the torrent is not loaded",
            )
            .into_response();
        }
        Err(error) => return error.into_response(),
    };
    match torrent.debug_report().await {
        Ok(text) => (
            [
                (header::CONTENT_TYPE, "text/plain; charset=utf-8"),
                (header::CACHE_CONTROL, "no-store"),
            ],
            text,
        )
            .into_response(),
        Err(EngineError::NotFound) => Problem::new(
            StatusCode::CONFLICT,
            "torrent-not-loaded",
            "the torrent is asleep or closing",
        )
        .into_response(),
        Err(_) => (
            [(header::RETRY_AFTER, "1")],
            Problem::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "torrent-busy",
                "the torrent is busy; retry shortly",
            ),
        )
            .into_response(),
    }
}

pub(crate) async fn torrent(State(engine): State<Engine>, Path(ih): Path<String>) -> Response {
    let torrent = match crate::api::get_entry(&engine, &ih) {
        Ok(seedpipe_engine::Entry::Active(torrent)) => torrent,
        // Status polling must not load a stored torrent: report the record.
        Ok(seedpipe_engine::Entry::Stored(r)) => {
            return snapshot(json!({
                "sampled_at_unix_ms": now_ms(),
                "info_hash": r.info_hash.as_string(),
                "name": r.name,
                "state": "stored",
                "size_bytes": r.total_len(),
                "piece_size_bytes": r.piece_len,
                "cache": {"pieces_total": r.pieces, "pieces_verified_resident": 0},
                "streams": [],
            }));
        }
        Err(error) => return error.into_response(),
    };
    // A failed torrent has no actor to ask: report why it serves nothing.
    if let Some(error) = torrent.failure() {
        let meta = torrent.meta();
        return snapshot(json!({
            "sampled_at_unix_ms": now_ms(),
            "info_hash": torrent.info_hash().as_string(),
            "name": meta.name,
            "state": "failed",
            "error": error,
            "size_bytes": meta.geometry.total_len(),
            "piece_size_bytes": meta.geometry.piece_len(),
            "streams": [],
        }));
    }
    let stats = match torrent.telemetry().await {
        Ok(stats) => stats,
        Err(EngineError::NotFound) => {
            return Problem::new(
                StatusCode::NOT_FOUND,
                "torrent-not-found",
                "torrent not found",
            )
            .into_response();
        }
        Err(_) => {
            return (
                [(header::RETRY_AFTER, "1")],
                Problem::new(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "status-unavailable",
                    "torrent status temporarily unavailable",
                ),
            )
                .into_response();
        }
    };
    let meta = torrent.meta();
    let streams: Vec<_> = stats
        .streams
        .iter()
        .map(|stream| {
            let reader = &stream.reader;
            json!({
                "id": reader.id.0,
                "file_index": reader.file.0,
                "file_path": meta.file(reader.file).map(|file| &file.path),
                "range_start_bytes": reader.start,
                "range_end_bytes_exclusive": reader.end,
                "read_offset_bytes": reader.pos,
                "bytes_served": reader.served,
                "age_ms": millis(reader.age),
                "waiting_ms": reader.waiting.map(millis),
                "paused": reader.paused,
                "buffer_ready_bytes": stream.buffer_ready_bytes,
                "buffer_scan_limited": stream.buffer_scan_limited,
                "target_window_bytes": stream.target_window_bytes,
                "watchdog_stage": stream.watchdog_stage,
                "health": reader.health.as_str(),
                "needed_bytes_per_sec": reader.needed_bps,
                "buffer_seconds": buffer_seconds(stream.buffer_ready_bytes, reader.needed_bps),
                "prebuffer": reader.prebuffer,
            })
        })
        .collect();
    let dial_results: serde_json::Map<String, Value> = stats
        .dial_results
        .iter()
        .map(|(result, n)| ((*result).to_owned(), json!(n)))
        .collect();
    let dial_origins: serde_json::Map<String, Value> = stats
        .dial_origins
        .iter()
        .map(|(origin, counts)| {
            let by_outcome: serde_json::Map<String, Value> = DIAL_OUTCOMES
                .iter()
                .zip(counts)
                .map(|(outcome, n)| ((*outcome).to_owned(), json!(n)))
                .collect();
            ((*origin).to_owned(), Value::Object(by_outcome))
        })
        .collect();
    snapshot(json!({
        "sampled_at_unix_ms": now_ms(),
        "info_hash": torrent.info_hash().as_string(),
        "name": meta.name,
        "state": stats.state,
        "size_bytes": meta.geometry.total_len(),
        "piece_size_bytes": meta.geometry.piece_len(),
        "peers": {
            "connected": stats.connected, "unchoked": stats.unchoked,
            "inbound": stats.inbound, "outbound": stats.connected - stats.inbound,
            "target": stats.peer_target, "dials_in_flight": stats.dials_in_flight,
            "dropped_slow": stats.dropped_slow,
            "known": stats.known_peers, "seeders": stats.seeders,
        },
        "dial_results": dial_results,
        "dial_sources": dial_origins,
        "transfer": {
            "download_bytes_per_sec": stats.download_bytes_per_sec,
            "upload_bytes_per_sec": stats.upload_bytes_per_sec,
            "downloaded_bytes": stats.downloaded_bytes,
            "uploaded_bytes": stats.uploaded_bytes,
            "duplicate_bytes": stats.duplicate_bytes,
        },
        "cache": {
            "reserved_bytes": stats.reserved_bytes,
            "cap_bytes": stats.cap_bytes.unwrap_or_else(|| engine.pool().cap_bytes()),
            "burst": engine.burst_status().state.as_str(),
            "bound_readahead_secs": stats.bound_readahead_secs.map(|s| (s * 10.0).round() / 10.0),
            "pieces_total": meta.geometry.num_pieces(),
            "pieces_verified_resident": stats.verified_pieces,
            "pieces_partial": stats.partial_pieces,
            "hash_failures": stats.hash_failures,
            "evictions": stats.evictions,
        },
        "requests": {
            "on_wire": stats.requests_on_wire, "target_depth": stats.request_depth,
            "timeouts": stats.request_timeouts,
            "rescue_retracts": stats.rescue_retracts, "rescue_dups": stats.rescue_dups,
        },
        "stall_warnings": stats.stall_warnings,
        "streams": streams,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn daemon_status_names_the_build() {
        let engine = Engine::start(seedpipe_engine::EngineConfig {
            listen: None,
            dht: false,
            upnp: false,
            ..Default::default()
        })
        .await;
        let response = daemon(State(engine), None, None, None).await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap_or_default();
        let status: Value = serde_json::from_slice(&body).unwrap_or_default();
        assert_eq!(status["version"], seedpipe_types::build::VERSION);
        assert_eq!(
            status["build"]["commit"],
            json!(seedpipe_types::build::COMMIT)
        );
        assert_eq!(status["build"]["date"], json!(seedpipe_types::build::DATE));
        assert_eq!(status["update"], Value::Null, "no checker, no report");
    }
}
