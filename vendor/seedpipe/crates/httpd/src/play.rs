//! `POST /api/v1/play`: one call from a link to a playable URL (API-3).
//!
//! Registers the link if needed (waiting for a magnet's metadata up to
//! `wait_seconds`, by default 5 s past the engine's metadata timeout, where an
//! add waits 20 s), picks the file (the
//! main video unless named), starts warming it, and returns a signed stream
//! URL and playlist, so an integration needs one round trip instead of four.
//! Inputs are checked before anything changes, except `file` and
//! `start_bytes`, which need the metadata the add fetches.

use std::{sync::Arc, time::Duration};

use axum::{
    Extension, Json,
    body::Bytes,
    extract::{State, rejection::BytesRejection},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use seedpipe_engine::{BufferAsk, Engine, Entry, Link, TorrentDetails};
use serde::{Deserialize, Serialize};

use crate::{
    Authenticator, DEFAULT_PLAYBACK_TTL_SECS,
    api::{self, Prebuffer},
    problem::Problem,
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PlayInput {
    link: String,
    file: Option<u32>,
    start_bytes: Option<u64>,
    prebuffer_seconds: Option<api::BufferInput>,
    ttl_seconds: Option<u64>,
    wait_seconds: Option<u64>,
    /// Register a new torrent to play without keeping it.
    #[serde(default)]
    temporary: bool,
}

/// How long a play waits past the engine's metadata timeout unless told
/// otherwise. The engine's clock starts after the play's, so a wait equal to
/// it would usually end first with a 503 instead of the lookup's own 504.
const PLAY_WAIT_MARGIN: Duration = Duration::from_secs(5);

/// A play's default metadata wait: the engine's whole lookup and a margin,
/// at most `MAX_WAIT_SECS`.
pub(crate) fn play_wait(metadata_timeout: Duration) -> Duration {
    (metadata_timeout + PLAY_WAIT_MARGIN).min(Duration::from_secs(api::MAX_WAIT_SECS))
}

#[derive(Serialize)]
struct Play {
    info_hash: String,
    /// Whether this call registered the torrent.
    created: bool,
    file_index: u32,
    file_name: String,
    size_bytes: u64,
    /// The signed stream URL: absolute on the public origin or the request's
    /// host, root-relative without either.
    url: String,
    /// The signed playlist of the torrent's media files.
    playlist: String,
    expires_in_seconds: Option<u64>,
    /// Where warming starts: `start_bytes`, else the file's resume offset.
    start_bytes: u64,
    /// The player-facing resume time, when the file has an in-progress mark.
    #[serde(skip_serializing_if = "Option::is_none")]
    resume_position_ms: Option<u64>,
    /// The warming session; absent with `prebuffer_seconds: 0`. Missing
    /// `prebuffer_seconds` is Auto.
    #[serde(skip_serializing_if = "Option::is_none")]
    prebuffer: Option<Prebuffer>,
}

const BAD_PLAY: Problem = Problem::new(
    StatusCode::BAD_REQUEST,
    "invalid-play-request",
    "send a JSON object with link and optional file, start_bytes, prebuffer_seconds (0 or more, or \"auto\"), ttl_seconds, wait_seconds (0 to 120) and temporary",
);
const PLAY_MEDIA_TYPE: Problem = Problem::new(
    StatusCode::UNSUPPORTED_MEDIA_TYPE,
    "unsupported-media-type",
    "send Content-Type: application/json",
);

// Both variants are a Response (the error is the reply), so boxing the error
// would not shrink the Result.
#[allow(clippy::result_large_err)]
pub(crate) async fn play(
    State(engine): State<Engine>,
    Extension(auth): Extension<Arc<dyn Authenticator>>,
    scheme: Option<Extension<crate::playlist::Scheme>>,
    public: Option<Extension<crate::PublicOrigin>>,
    headers: HeaderMap,
    body: Result<Bytes, BytesRejection>,
) -> Result<Response, Response> {
    // Playing starts a download: not reachable by a CORS-simple cross-site POST.
    if !api::declares_json(&headers) {
        return Err(PLAY_MEDIA_TYPE.into_response());
    }
    let body = body.map_err(|_| BAD_PLAY.into_response())?;
    let input: PlayInput = serde_json::from_slice(&body).map_err(|_| BAD_PLAY.into_response())?;
    let ask = input.prebuffer_seconds.map_or(BufferAsk::Auto, |s| s.0);
    let ttl = input.ttl_seconds.unwrap_or(DEFAULT_PLAYBACK_TTL_SECS);
    api::check_playback_ttl(ttl).map_err(IntoResponse::into_response)?;
    let wait = api::metadata_wait(
        input.wait_seconds,
        play_wait(engine.config().metadata_timeout),
    )
    .ok_or_else(|| BAD_PLAY.into_response())?;
    let link = api::add_link(&engine, input.link.trim())
        .await
        .map_err(IntoResponse::into_response)?;
    let hash = match &link {
        Link::Magnet { info_hash, .. } => Some(*info_hash),
        _ => None,
    };
    let (entry, created) = match hash.and_then(|ih| engine.entry(&ih)) {
        Some(entry) => (entry, false),
        None => {
            let (torrent, created) = api::resolve(
                &engine,
                link,
                TorrentDetails::default(),
                wait,
                // A play never changes whether a registered torrent is kept.
                if input.temporary {
                    api::Keeping::Temporary
                } else {
                    api::Keeping::AsIs
                },
            )
            .await
            .map_err(|problem| api::with_add_job(&engine, problem, hash))?;
            (Entry::Active(torrent), created)
        }
    };
    // The links handed out count as use: an idle torrent is not unloaded or,
    // when temporary, removed just before the player opens them.
    if let Entry::Active(torrent) = &entry {
        torrent.touch();
    }
    let ih = entry.info_hash().as_string();
    let files = entry.files();
    let record = engine.record(&entry.info_hash());
    let index = input
        .file
        .or_else(|| crate::start_file::start_file_of(&files, record.as_ref()))
        .filter(|&i| files.get(i as usize).is_some_and(|f| !f.padding))
        .ok_or_else(|| api::FILE_NOT_FOUND.into_response())?;
    let file = &files[index as usize];
    let mark = record
        .as_ref()
        .and_then(|record| record.resume_of(index))
        .filter(|mark| mark.in_progress(file.len));
    let start = input
        .start_bytes
        .or(mark.map(|mark| mark.offset))
        .unwrap_or(0);
    if start >= file.len.max(1) {
        return Err(BAD_PLAY.into_response());
    }
    let stream = api::playback_link(&engine, auth.as_ref(), &ih, Some(index), ttl)
        .map_err(IntoResponse::into_response)?;
    let playlist = api::playback_link(&engine, auth.as_ref(), &ih, None, ttl)
        .map_err(IntoResponse::into_response)?;
    // Last: a refused request must not move the shared warm position.
    let prebuffer = if ask != BufferAsk::Secs(0.0) {
        let file = index.to_string();
        Some(
            api::prebuffer(&engine, &ih, &file, start, ask)
                .await
                .map_err(IntoResponse::into_response)?,
        )
    } else {
        None
    };
    let base = crate::playlist::origin(
        &headers,
        scheme.map(|Extension(s)| s),
        public.as_ref().map(|Extension(p)| p),
    );
    let body = Play {
        info_hash: ih,
        created,
        file_index: index,
        file_name: file.path.last().cloned().unwrap_or_default(),
        size_bytes: file.len,
        url: format!("{base}{}", stream.path),
        playlist: format!("{base}{}", playlist.path),
        expires_in_seconds: stream.expires_in_seconds,
        start_bytes: start,
        resume_position_ms: mark.and_then(|mark| mark.time_ms(file.len)),
        prebuffer,
    };
    let status = if created {
        StatusCode::CREATED
    } else {
        StatusCode::OK
    };
    Ok((status, [(header::CACHE_CONTROL, "no-store")], Json(body)).into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A default play outlasts the engine's lookup, so it sees how it ended.
    #[test]
    fn a_default_play_outwaits_the_metadata_timeout() {
        let timeout = seedpipe_engine::EngineConfig::default().metadata_timeout;
        assert_eq!(play_wait(timeout), timeout + Duration::from_secs(5));
        assert_eq!(
            play_wait(Duration::from_secs(300)),
            Duration::from_secs(api::MAX_WAIT_SECS)
        );
    }
}
