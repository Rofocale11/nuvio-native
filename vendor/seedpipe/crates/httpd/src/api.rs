//! Torrent control routes and the read-only playback shortcut.

use std::{
    sync::{Arc, atomic::Ordering},
    time::Duration,
};

use axum::{
    Extension, Json, Router,
    body::Bytes,
    extract::{
        DefaultBodyLimit, FromRequest, Multipart, Path, Query, Request, State,
        rejection::{BytesRejection, JsonRejection, QueryRejection},
    },
    http::{StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use seedpipe_engine::{
    AddOptions, BufferAsk, Engine, EngineError, Entry, Link, PrebufferStatus, ProbedTracks,
    TorrentCategory, TorrentDetails, TorrentHandle, TrackKind,
};
use seedpipe_types::{FileIdx, ReaderId};
use seedpipe_wire::Id20;
use serde::{Deserialize, Serialize};

use crate::{
    Authenticator, DEFAULT_PLAYBACK_TTL_SECS, MAX_PLAYBACK_TTL_SECS, entry_stream_path,
    problem::Problem,
};

/// Largest accepted add request body. axum's 2 MB default rejects the .torrent
/// of a big pack with small pieces (its piece hashes alone can exceed 2 MB);
/// 16 MiB matches what the TV client reads from a picked file.
pub(crate) const MAX_TORRENT_BODY: usize = 16 << 20;

pub(crate) fn routes() -> Router<Engine> {
    Router::new()
        .route(
            "/api/v1/torrents",
            get(list)
                .post(add)
                .layer(DefaultBodyLimit::max(MAX_TORRENT_BODY)),
        )
        .route(
            "/api/v1/torrents/{ih}",
            get(show).patch(edit).delete(remove),
        )
        .route("/api/v1/torrents/{ih}/files", get(files))
        .route("/api/v1/torrents/{ih}/files/{file}/info", get(media_info))
        .route(
            "/api/v1/torrents/{ih}/files/{file}/tracks",
            get(file_tracks),
        )
        .route("/api/v1/adds", get(add_jobs))
        .route("/api/v1/adds/{ih}", get(add_job).delete(cancel_add))
        .route("/api/v1/resume", get(continue_watching))
        .route(
            "/api/v1/play",
            axum::routing::post(crate::play::play).layer(DefaultBodyLimit::max(64 << 10)),
        )
        .route(
            "/api/v1/torrents/{ih}/files/{file}/prebuffer",
            get(prebuffer_status)
                .post(start_prebuffer)
                .delete(cancel_prebuffer),
        )
        .route(
            "/api/v1/torrents/{ih}/files/{file}/prebuffer/{session}",
            get(session_status)
                .post(refresh_session)
                .delete(cancel_session),
        )
        .route(
            "/api/v1/torrents/{ih}/files/{file}/resume",
            axum::routing::put(save_resume).delete(clear_resume),
        )
        .route(
            "/api/v1/torrents/{ih}/files/{file}/watched",
            axum::routing::put(mark_watched).delete(mark_unwatched),
        )
        .route(
            "/api/v1/torrents/{ih}/playback",
            axum::routing::post(playback),
        )
        .route(
            "/api/v1/torrents/{ih}/status",
            get(crate::telemetry::torrent),
        )
        .route("/api/v1/torrents/{ih}/debug", get(crate::telemetry::debug))
        .route("/api/v1/status", get(crate::telemetry::daemon))
        .route(
            "/api/v1/events",
            get(crate::events::events).layer(Extension(crate::events::Hub::default())),
        )
        .route("/api/v1/openapi.yaml", get(openapi))
        .route("/metrics", get(crate::metrics::metrics))
}

async fn openapi(method: axum::http::Method, headers: header::HeaderMap) -> Response {
    crate::precompressed::OPENAPI_YAML.respond(&method, &headers, false, "no-cache")
}

pub(crate) const NOT_FOUND: Problem = Problem::new(
    StatusCode::NOT_FOUND,
    "torrent-not-found",
    "torrent not found",
);
pub(crate) const BAD_LINK: Problem = Problem::new(
    StatusCode::BAD_REQUEST,
    "invalid-torrent",
    "expected a v1 magnet, info hash, http(s) link to a .torrent file, or torrent body",
);
pub(crate) const FILE_NOT_FOUND: Problem =
    Problem::new(StatusCode::NOT_FOUND, "file-not-found", "file not found");

/// A running or stored torrent; a stored one is not loaded.
pub(crate) fn get_entry(engine: &Engine, ih: &str) -> Result<Entry, Problem> {
    engine
        .entry(&ih.parse::<Id20>().map_err(|_| NOT_FOUND)?)
        .ok_or(NOT_FOUND)
}

#[derive(Serialize)]
struct TorrentSummary {
    info_hash: String,
    name: String,
    size_bytes: u64,
    connected_seeders: usize,
    #[serde(flatten)]
    details: TorrentDetails,
    asleep: bool,
    /// False while a restored torrent waits for its first use (nothing in memory
    /// but its file list).
    loaded: bool,
    /// Whether the torrent survives a restart: absent without a store, false
    /// while a failed save waits for its retry.
    #[serde(skip_serializing_if = "Option::is_none")]
    persisted: Option<bool>,
    /// Added to play without keeping: never stored, removed once idle.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    temporary: bool,
    peers: usize,
    /// Peer addresses discovery has named so far, connected or not.
    known_peers: usize,
    pieces_resident: u32,
    pieces_total: u32,
    streams: usize,
    /// When the torrent was added, in Unix seconds.
    added_at: u64,
    /// Payload rates over the last second (0 while asleep or stored).
    download_bytes_per_sec: u64,
    upload_bytes_per_sec: u64,
    /// Files, padding excluded.
    file_count: usize,
    /// The worst playback verdict of the open streams ("unknown" when none).
    health: &'static str,
    magnet_uri: String,
    /// Why the torrent failed and serves nothing (remove and add it again).
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

/// A BitTorrent v1 magnet link for the entry: the info hash, the torrent's own
/// name and its trackers in their original order, each value strictly
/// percent-encoded so `&`, `=` or `#` inside a tracker URL cannot break the query.
pub(crate) fn magnet_uri(entry: &Entry) -> String {
    let mut uri = format!("magnet:?xt=urn:btih:{}", entry.info_hash().as_string());
    let name = entry.name();
    if !name.is_empty() {
        uri.push_str("&dn=");
        uri.push_str(&crate::percent_encode(name));
    }
    for tracker in entry.trackers() {
        uri.push_str("&tr=");
        uri.push_str(&crate::percent_encode(tracker));
    }
    uri
}

pub(crate) fn torrent_rates(entry: &Entry) -> (u64, u64) {
    match entry {
        Entry::Active(torrent) => {
            let counters = torrent.counters();
            (
                counters.download_bps.load(Ordering::Relaxed),
                counters.upload_bps.load(Ordering::Relaxed),
            )
        }
        Entry::Stored(_) => (0, 0),
    }
}

fn summary(engine: &Engine, entry: &Entry) -> TorrentSummary {
    let status = entry.status();
    let (download_bytes_per_sec, upload_bytes_per_sec) = torrent_rates(entry);
    TorrentSummary {
        added_at: engine.added_at(entry),
        download_bytes_per_sec,
        upload_bytes_per_sec,
        file_count: entry.file_count(),
        magnet_uri: magnet_uri(entry),
        info_hash: status.info_hash.as_string(),
        name: status.name,
        size_bytes: entry.total_len(),
        connected_seeders: status.connected_seeders.min(status.peers),
        details: entry.details(),
        asleep: status.asleep,
        loaded: entry.is_loaded(),
        persisted: engine.persisted(&status.info_hash),
        temporary: entry.is_temporary(),
        peers: status.peers,
        known_peers: status.known_peers,
        pieces_resident: status.pieces_resident,
        pieces_total: status.pieces_total,
        streams: status.streams.len(),
        health: status.health.as_str(),
        error: status.error,
    }
}

#[derive(Deserialize)]
struct ListFilters {
    category: Option<TorrentCategory>,
    q: Option<String>,
    // Paging fields stay text here so a mistake in them gets its own problem.
    sort: Option<String>,
    order: Option<String>,
    limit: Option<String>,
    cursor: Option<String>,
}

const INVALID_CATEGORY: Problem = Problem::new(
    StatusCode::BAD_REQUEST,
    "invalid-category",
    "category must be movie, series, music, other or none",
);

/// What `?q=` looks in: [`search_names`] and the info hash.
pub(crate) fn search_text(entry: &Entry, details: &TorrentDetails) -> String {
    format!(
        "{} {}",
        search_names(entry, details),
        entry.info_hash().as_string()
    )
}

/// The torrent's name, title and original title, [`fold`]ed. The console's
/// cards carry this and search their info hash (in their id) too.
pub(crate) fn search_names(entry: &Entry, details: &TorrentDetails) -> String {
    fold(
        &[
            entry.name(),
            details.title.as_deref().unwrap_or_default(),
            details.original_title.as_deref().unwrap_or_default(),
        ]
        .join(" "),
    )
}

/// Whether every word of a [`fold`]ed `query` occurs in [`fold`]ed `text`, so
/// "test movie" finds `Test.Movie.2024.1080p` (WEB-8).
pub fn search_matches(text: &str, query: &str) -> bool {
    query.split(' ').all(|word| text.contains(word))
}

/// 32-byte lines as one table of `N` bytes (for [`fold`]).
const fn table<const L: usize, const N: usize>(lines: [&[u8; 32]; L]) -> [u8; N] {
    assert!(N == L * 32);
    let mut out = [0; N];
    let mut i = 0;
    while i < N {
        out[i] = lines[i / 32][i % 32];
        i += 1;
    }
    out
}

/// The ASCII base letter of a Latin letter with accents (`é`, `ș`, `ộ`), or
/// with a stroke the browser's NFD keeps (`ł`, `ø`).
fn latin_base(c: char) -> Option<char> {
    /// U+00C0 to U+025F (Latin-1, Extended-A and -B), 32 code points a line;
    /// `_` marks a character that is not a letter, has no single base letter
    /// or has two (handled in [`fold`]). Generated from Unicode NFD.
    const LATIN: &[u8; 416] = &table([
        b"aaaaaa_ceeeeiiiidnooooo_ouuuuy__",
        b"aaaaaa_ceeeeiiiidnooooo_ouuuuy_y",
        b"aaaaaaccccccccddddeeeeeeeeeegggg",
        b"gggghhhhiiiiiiiiii__jjkkklllllll",
        b"lllnnnnnnnnnoooooo__rrrrrrssssss",
        b"ssttttttuuuuuuuuuuuuwwyyyzzzzzzs",
        b"________________________________",
        b"oo_____________uu_______________",
        b"_____________aaiioouuuuuuuuuu_aa",
        b"aa____ggkkoooo__j___gg__nnaa__oo",
        b"aaaaeeeeiiiioooorrrruuuusstt__hh",
        b"______aaeeooooooooyy____________",
        b"________________________________",
    ]);
    /// U+1E00 to U+1EFF (Latin Extended Additional, Vietnamese among them).
    const ADDITIONAL: &[u8; 256] = &table([
        b"aabbbbbbccddddddddddeeeeeeeeeeff",
        b"gghhhhhhhhhhiiiikkkkkkllllllllmm",
        b"mmmmnnnnnnnnoooooooopppprrrrrrrr",
        b"ssssssssssttttttttuuuuuuuuuuvvvv",
        b"wwwwwwwwwwxxxxyyzzzzzzhtwy_s____",
        b"aaaaaaaaaaaaaaaaaaaaaaaaeeeeeeee",
        b"eeeeeeeeiiiioooooooooooooooooooo",
        b"oooouuuuuuuuuuuuuuyyyyyyyy______",
    ]);
    let code = c as u32;
    let base = match code.checked_sub(0x1e00) {
        Some(at) => ADDITIONAL.get(at as usize),
        None => LATIN.get(code.checked_sub(0xc0)? as usize),
    };
    base.filter(|&&base| base != b'_')
        .map(|&base| char::from(base))
}

/// Text for searching and sorting by name, the one rule of the API, the CLI,
/// the web console (`fold` in console.js) and the TV app (`Search.java`);
/// `testdata/search_fold.txt` holds the cases all three pass. Lower case;
/// accents dropped from Latin letters (`é` is `e`, `ł` is `l`, `ß` is `ss`,
/// `æ` is `ae`) and Greek ones (`ά` is `α`), `ς` as `σ`; in Cyrillic only `ё`
/// becomes `е`, as `й`, `ї` and `ў` are letters of their own, also typed as a
/// letter and a combining mark. Every run of other characters (dots, dashes,
/// underscores, brackets, spaces) is one space.
pub fn fold(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut gap = false;
    for c in text.chars() {
        // A combining accent belongs to the letter before: dropped, except
        // the marks that make `й`, `ў` and `ї`.
        if ('\u{300}'..='\u{36f}').contains(&c) {
            let joined = match (out.chars().next_back(), c) {
                (Some('и'), '\u{306}') => Some('й'),
                (Some('у'), '\u{306}') => Some('ў'),
                (Some('і'), '\u{308}') => Some('ї'),
                _ => None,
            };
            if let Some(joined) = joined.filter(|_| !gap) {
                out.pop();
                out.push(joined);
            }
            continue;
        }
        if !c.is_alphanumeric() {
            gap = true;
            continue;
        }
        if gap && !out.is_empty() {
            out.push(' ');
        }
        gap = false;
        match c {
            'Æ' | 'æ' | 'Ǣ' | 'ǣ' | 'Ǽ' | 'ǽ' => out.push_str("ae"),
            'Œ' | 'œ' => out.push_str("oe"),
            'ß' | 'ẞ' => out.push_str("ss"),
            'Þ' | 'þ' => out.push_str("th"),
            'Ĳ' | 'ĳ' => out.push_str("ij"),
            'Ǯ' | 'ǯ' => out.push('ʒ'),
            'Ё' | 'ё' => out.push('е'),
            'ς' => out.push('σ'),
            'Ά' | 'ά' => out.push('α'),
            'Έ' | 'έ' => out.push('ε'),
            'Ή' | 'ή' => out.push('η'),
            'Ί' | 'ί' | 'Ϊ' | 'ϊ' | 'ΐ' => out.push('ι'),
            'Ό' | 'ό' => out.push('ο'),
            'Ύ' | 'ύ' | 'Ϋ' | 'ϋ' | 'ΰ' => out.push('υ'),
            'Ώ' | 'ώ' => out.push('ω'),
            _ => match latin_base(c) {
                Some(base) => out.push(base),
                None => out.extend(c.to_lowercase()),
            },
        }
    }
    out
}

async fn list(
    State(engine): State<Engine>,
    filters: Result<Query<ListFilters>, QueryRejection>,
) -> Result<Response, Problem> {
    let Query(filters) = filters.map_err(|_| INVALID_CATEGORY)?;
    let query = fold(filters.q.as_deref().unwrap_or_default());
    let mut torrents = engine.entries();
    torrents.retain(|entry| {
        if filters.category.is_none() && query.is_empty() {
            return true;
        }
        let details = entry.details();
        filters
            .category
            .is_none_or(|category| details.category == category)
            && (query.is_empty() || search_matches(&search_text(entry, &details), &query))
    });
    let page = crate::listing::page(
        &engine,
        torrents,
        crate::listing::Query {
            sort: filters.sort.as_deref(),
            order: filters.order.as_deref(),
            limit: filters.limit.as_deref(),
            cursor: filters.cursor.as_deref(),
        },
    )?;
    let mut response = Json(
        page.entries
            .iter()
            .map(|t| summary(&engine, t))
            .collect::<Vec<_>>(),
    )
    .into_response();
    let headers = response.headers_mut();
    headers.insert("x-total-count", page.total.into());
    if let Some(Ok(next)) = page.next.map(|next| next.parse()) {
        headers.insert("x-next-cursor", next);
    }
    Ok(response)
}

async fn show(State(engine): State<Engine>, Path(ih): Path<String>) -> Result<Response, Problem> {
    Ok(Json(summary(&engine, &get_entry(&engine, &ih)?)).into_response())
}

#[derive(Serialize)]
struct TorrentFile {
    index: usize,
    path: Vec<String>,
    bytes: u64,
    stream: String,
    /// Where the last long-running stream of this file was (file-relative bytes).
    #[serde(skip_serializing_if = "Option::is_none")]
    resume_offset: Option<u64>,
    /// When, in Unix seconds.
    #[serde(skip_serializing_if = "Option::is_none")]
    resume_at: Option<u64>,
    /// Where to resume, in milliseconds: the time the player reported, else the
    /// byte offset scaled by a known duration. Absent when neither is known.
    #[serde(skip_serializing_if = "Option::is_none")]
    resume_position_ms: Option<u64>,
    /// Whether `resume_position_ms` is the byte offset scaled by the duration
    /// (a player that reports nothing, like VLC) rather than a player's report.
    #[serde(skip_serializing_if = "Option::is_none")]
    resume_estimated: Option<bool>,
    /// The file's duration, as a player reported it.
    #[serde(skip_serializing_if = "Option::is_none")]
    resume_duration_ms: Option<u64>,
    /// The file's playback duration when known: a player's report, else its
    /// container header (MKV/WebM, MP4/MOV), read once from memory.
    #[serde(skip_serializing_if = "Option::is_none")]
    duration_ms: Option<u64>,
    /// Whether the mark counts as watched to the end (it is not in `GET
    /// /api/v1/resume`). Present with a mark.
    #[serde(skip_serializing_if = "Option::is_none")]
    resume_finished: Option<bool>,
    /// Whether the mark is worth offering to resume: not finished, and a
    /// reported time or at least 1% read. `GET /api/v1/resume` lists the file
    /// when this is true and `watched` is false. Present with a mark.
    #[serde(skip_serializing_if = "Option::is_none")]
    resume_in_progress: Option<bool>,
    /// Whether the file was watched to the end. It stays watched when a later
    /// stream goes back; Forget (`DELETE .../resume`) or `DELETE .../watched`
    /// clears it.
    watched: bool,
    /// When it was marked watched, in Unix seconds.
    #[serde(skip_serializing_if = "Option::is_none")]
    watched_at: Option<u64>,
    /// Sidecar subtitles of a video, matched by file name (absent when none).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    subtitles: Vec<SubtitleFile>,
}

#[derive(Serialize)]
struct SubtitleFile {
    /// The subtitle's own file index.
    file: u32,
    /// An ISO 639-1 code, or null when the name does not say.
    lang: Option<&'static str>,
    label: String,
    /// `srt`, `vtt`, `ass` or `ssa`.
    format: &'static str,
    /// Where a player reads it, authorised like `stream`: its WebVTT path, or
    /// for ASS/SSA (not converted) its stream path.
    url: String,
}

async fn files(
    State(engine): State<Engine>,
    Path(ih): Path<String>,
) -> Result<Json<Vec<TorrentFile>>, Problem> {
    let entry = get_entry(&engine, &ih)?;
    // Header bytes already in memory only: this never waits for the network.
    engine.probe_container_durations(Some(&entry.info_hash()));
    let record = engine.record(&entry.info_hash());
    let files = entry.files();
    let mut subtitles = crate::subtitles_of(&files);
    Ok(Json(
        files
            .into_iter()
            .enumerate()
            .filter(|(_, f)| !f.padding)
            .map(|(index, f)| {
                let resume = record.as_ref().and_then(|r| r.resume_of(index as u32));
                let watched_at = record.as_ref().and_then(|r| r.watched_at(index as u32));
                TorrentFile {
                    index,
                    path: f.path,
                    bytes: f.len,
                    stream: entry_stream_path(&entry, FileIdx(index as u32)),
                    resume_offset: resume.map(|r| r.offset),
                    resume_at: resume.map(|r| r.at),
                    resume_position_ms: resume.and_then(|r| r.time_ms(f.len)),
                    resume_estimated: resume
                        .filter(|r| r.time_ms(f.len).is_some())
                        .map(|r| r.time_is_estimated(f.len)),
                    resume_duration_ms: resume.and_then(|r| r.duration_ms),
                    duration_ms: resume.and_then(|r| r.duration()),
                    resume_finished: resume.map(|r| r.is_finished(f.len)),
                    resume_in_progress: resume.map(|r| r.in_progress(f.len)),
                    watched: watched_at.is_some(),
                    watched_at,
                    subtitles: std::mem::take(&mut subtitles[index])
                        .into_iter()
                        .map(|s| SubtitleFile {
                            url: crate::subtitle_path(&entry, &s),
                            file: s.file,
                            lang: s.lang,
                            label: s.label,
                            format: s.format,
                        })
                        .collect(),
                }
            })
            .collect(),
    ))
}

/// What a file is, from what is already known: the header bytes in memory
/// and the player's reports. Never fetches.
#[derive(Serialize)]
struct MediaInfo {
    file_index: u32,
    path: Vec<String>,
    size_bytes: u64,
    /// By extension.
    content_type: &'static str,
    /// Whether the file's first bytes are in memory; `container` and a header
    /// duration need them.
    header_resident: bool,
    container: Option<&'static str>,
    duration_ms: Option<u64>,
    /// `header` (the container states it) or `player` (a player reported it).
    duration_source: Option<&'static str>,
    tracks: Option<Vec<seedpipe_engine::MediaTrack>>,
}

async fn media_info(
    State(engine): State<Engine>,
    Path((ih, file)): Path<(String, String)>,
) -> Result<Response, Problem> {
    let entry = get_entry(&engine, &ih)?;
    let index = media_file(&entry, &file)?;
    let stored = entry.file(index.0).ok_or(FILE_NOT_FOUND)?;
    let probed = match &entry {
        Entry::Active(t) => t.media_info(index).unwrap_or_default(),
        Entry::Stored(_) => seedpipe_engine::MediaInfo::default(),
    };
    let reported = engine
        .record(&entry.info_hash())
        .and_then(|record| record.resume_of(index.0))
        .and_then(|mark| mark.duration_ms);
    let (duration_ms, duration_source) = match (probed.duration_ms, reported) {
        (Some(ms), _) => (Some(ms), Some("header")),
        (None, Some(ms)) => (Some(ms), Some("player")),
        (None, None) => (None, None),
    };
    let name = stored.path.last().map(String::as_str).unwrap_or_default();
    let body = MediaInfo {
        file_index: index.0,
        content_type: crate::content_type(name),
        path: stored.path,
        size_bytes: stored.len,
        header_resident: probed.header_resident,
        container: probed.container,
        duration_ms,
        duration_source,
        tracks: probed.tracks,
    };
    Ok(([(header::CACHE_CONTROL, "no-store")], Json(body)).into_response())
}

/// `GET /api/v1/torrents/{ih}/files/{file}/tracks`: a Matroska file's tracks,
/// as the console's player lists them; an audio track's `id` is what desktop
/// HLS takes as `audio`.
async fn file_tracks(
    State(engine): State<Engine>,
    Path((ih, file)): Path<(String, String)>,
) -> Result<Response, Problem> {
    let entry = get_entry(&engine, &ih)?;
    let index = media_file(&entry, &file)?;
    if !entry
        .file(index.0)
        .and_then(|file| file.path.last().cloned())
        .is_some_and(|name| crate::is_media(&name))
    {
        return Err(FILE_NOT_FOUND);
    }
    let tracks = media_tracks(entry, index.0).await;
    Ok(([(header::CACHE_CONTROL, "no-store")], Json(tracks)).into_response())
}

/// The tracks of media file `file` of `entry` ([`tracks_json`]); probing
/// waits at most 3 s for the header.
pub(crate) async fn media_tracks(entry: Entry, file: u32) -> serde_json::Value {
    let matroska = entry
        .file(file)
        .and_then(|file| file.path.last().cloned())
        .and_then(|name| {
            name.rsplit_once('.')
                .map(|(_, ext)| ext.to_ascii_lowercase())
        })
        .is_some_and(|ext| matches!(ext.as_str(), "mkv" | "webm"));
    let probed = match entry {
        Entry::Active(torrent) if matroska => tokio::time::timeout(
            std::time::Duration::from_secs(3),
            torrent.probe_tracks(FileIdx(file)),
        )
        .await
        .unwrap_or(ProbedTracks::Later),
        Entry::Stored(_) if matroska => ProbedTracks::Later,
        _ => ProbedTracks::Absent,
    };
    tracks_json(probed)
}

/// `pending` (the header is not in yet), `unavailable` (not Matroska), or
/// `ready` with each track: `id` is its Matroska track number, `supported`
/// whether desktop HLS can play its codec.
pub(crate) fn tracks_json(probed: ProbedTracks) -> serde_json::Value {
    match probed {
        ProbedTracks::Later => serde_json::json!({"state": "pending"}),
        ProbedTracks::Absent => serde_json::json!({"state": "unavailable", "tracks": []}),
        ProbedTracks::Found(tracks) => {
            let tracks = tracks
                .into_iter()
                .map(|track| {
                    let codec = track.codec.as_str();
                    let (kind, supported) = match track.kind {
                        TrackKind::Video => (
                            "video",
                            matches!(codec, "V_MPEG4/ISO/AVC" | "V_MPEGH/ISO/HEVC"),
                        ),
                        TrackKind::Audio => (
                            "audio",
                            codec.starts_with("A_AAC")
                                || matches!(codec, "A_AC3" | "A_EAC3" | "A_DTS"),
                        ),
                        TrackKind::Subtitle => (
                            "subtitle",
                            matches!(
                                codec,
                                "S_TEXT/UTF8" | "S_TEXT/ASS" | "S_TEXT/SSA" | "S_TEXT/WEBVTT"
                            ),
                        ),
                    };
                    serde_json::json!({
                        "id": track.number.to_string(), "kind": kind, "codec": track.codec,
                        "language": track.language, "name": track.name, "default": track.default,
                        "forced": track.forced, "enabled": track.enabled, "supported": supported
                    })
                })
                .collect::<Vec<_>>();
            serde_json::json!({"state": "ready", "tracks": tracks})
        }
    }
}

/// Default and largest `?limit=` of `GET /api/v1/resume`.
const RESUME_LIMIT: usize = 20;
const MAX_RESUME_LIMIT: usize = 100;

const INVALID_LIMIT: Problem = Problem::new(
    StatusCode::BAD_REQUEST,
    "invalid-limit",
    "limit must be a whole number (at most 100 are returned)",
);

#[derive(Deserialize)]
struct ResumeQuery {
    limit: Option<usize>,
}

/// A file with a resume mark still in progress, for "Continue watching".
#[derive(Serialize)]
struct ResumeEntry {
    info_hash: String,
    file_index: u32,
    /// The torrent's own name.
    name: String,
    /// The title the user gave the torrent, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    title: Option<String>,
    /// `title`, else `name`.
    display_title: String,
    category: seedpipe_engine::TorrentCategory,
    #[serde(skip_serializing_if = "Option::is_none")]
    poster_url: Option<String>,
    /// How many files the torrent has (a client names the file only when
    /// there are several).
    torrent_files: usize,
    path: Vec<String>,
    file_name: String,
    size_bytes: u64,
    stream: String,
    resume_offset: u64,
    resume_at: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    resume_position_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    resume_estimated: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    duration_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    percent: Option<u8>,
}

impl From<seedpipe_engine::ResumeItem> for ResumeEntry {
    fn from(item: seedpipe_engine::ResumeItem) -> Self {
        let mark = item.mark;
        let at = mark.time_ms(item.len);
        let file_name = item.path.last().cloned().unwrap_or_default();
        Self {
            info_hash: item.info_hash.as_string(),
            file_index: item.file,
            display_title: item.title().to_owned(),
            name: item.name,
            title: item.details.title,
            category: item.details.category,
            poster_url: item.details.poster_url,
            torrent_files: item.files,
            stream: crate::stream_path_for(item.info_hash, FileIdx(item.file), &file_name),
            path: item.path,
            file_name,
            size_bytes: item.len,
            resume_offset: mark.offset,
            resume_at: mark.at,
            resume_position_ms: at,
            resume_estimated: at.map(|_| mark.time_is_estimated(item.len)),
            duration_ms: mark.duration(),
            percent: mark.percent(item.len),
        }
    }
}

/// `GET /api/v1/resume`: files that stopped part-way across the library and
/// are not watched, newest first. Read from memory (the engine's records), so
/// it is cheap to poll.
async fn continue_watching(
    State(engine): State<Engine>,
    query: Result<Query<ResumeQuery>, QueryRejection>,
) -> Result<Json<Vec<ResumeEntry>>, Problem> {
    let Query(query) = query.map_err(|_| INVALID_LIMIT)?;
    let limit = query.limit.unwrap_or(RESUME_LIMIT).min(MAX_RESUME_LIMIT);
    Ok(Json(
        engine
            .continue_watching(limit)
            .into_iter()
            .map(ResumeEntry::from)
            .collect(),
    ))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct DetailsEdit {
    category: Option<TorrentCategory>,
    #[serde(default, deserialize_with = "provided_text")]
    title: Option<Option<String>>,
    #[serde(default, deserialize_with = "provided_text")]
    original_title: Option<Option<String>>,
    #[serde(default, deserialize_with = "provided_text")]
    poster_url: Option<Option<String>>,
    #[serde(default, deserialize_with = "provided_text")]
    description_url: Option<Option<String>>,
}

fn provided_text<'de, D: serde::Deserializer<'de>>(
    input: D,
) -> Result<Option<Option<String>>, D::Error> {
    Option::<String>::deserialize(input).map(Some)
}

impl DetailsEdit {
    #[cfg(feature = "web-ui")]
    pub(crate) fn replace(details: TorrentDetails) -> Self {
        Self {
            category: Some(details.category),
            title: Some(details.title),
            original_title: Some(details.original_title),
            poster_url: Some(details.poster_url),
            description_url: Some(details.description_url),
        }
    }

    fn validated(self) -> Result<impl FnOnce(&mut TorrentDetails) + Send + 'static, Problem> {
        let has_title = self.title.is_some();
        let has_original_title = self.original_title.is_some();
        let has_poster_url = self.poster_url.is_some();
        let has_description_url = self.description_url.is_some();
        let category = self.category;
        let changes = normalize_details(TorrentDetails {
            category: category.unwrap_or_default(),
            title: self.title.flatten(),
            original_title: self.original_title.flatten(),
            poster_url: self.poster_url.flatten(),
            description_url: self.description_url.flatten(),
        })?;
        Ok(move |details: &mut TorrentDetails| {
            if let Some(category) = category {
                details.category = category;
            }
            if has_title {
                details.title = changes.title;
            }
            if has_original_title {
                details.original_title = changes.original_title;
            }
            if has_poster_url {
                details.poster_url = changes.poster_url;
            }
            if has_description_url {
                details.description_url = changes.description_url;
            }
        })
    }
}

async fn edit(
    State(engine): State<Engine>,
    Path(ih): Path<String>,
    input: Result<Json<DetailsEdit>, JsonRejection>,
) -> Result<Response, Problem> {
    let Json(input) = input.map_err(|error| {
        Problem::new(
            error.status(),
            "invalid-details-edit",
            "send a JSON object with valid category or artwork fields",
        )
    })?;
    let entry = edit_details(&engine, &ih, input).await?;
    Ok(Json(summary(&engine, &entry)).into_response())
}

pub(crate) async fn edit_details(
    engine: &Engine,
    ih: &str,
    input: DetailsEdit,
) -> Result<Entry, Problem> {
    let ih = ih.parse::<Id20>().map_err(|_| NOT_FOUND)?;
    let edit = input.validated()?;
    match engine.edit_details(ih, edit).await {
        Ok(entry) => Ok(entry),
        Err(EngineError::NotFound) => Err(NOT_FOUND),
        Err(error) => {
            tracing::warn!(%error, info_hash = %ih.as_string(), "torrent details could not be saved");
            Err(Problem::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "edit-unavailable",
                "torrent details could not be saved; retry",
            ))
        }
    }
}

/// Remove a torrent, or cancel its magnet add while its metadata is still
/// being fetched.
async fn remove(
    State(engine): State<Engine>,
    Path(ih): Path<String>,
) -> Result<StatusCode, Problem> {
    let ih = ih.parse::<Id20>().map_err(|_| NOT_FOUND)?;
    match remove_torrent(&engine, ih).await {
        Err(problem) if problem == NOT_FOUND && engine.cancel_add(&ih) => {}
        result => result?,
    }
    Ok(StatusCode::NO_CONTENT)
}

/// A magnet add as `GET /api/v1/adds` lists it.
#[derive(Serialize)]
struct AddJob {
    info_hash: String,
    /// `resolving` while metadata is being fetched, `failed` after.
    state: &'static str,
    elapsed_ms: u64,
    peers_found: u32,
    peers_connected: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    last_error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

impl From<seedpipe_engine::AddJob> for AddJob {
    fn from(job: seedpipe_engine::AddJob) -> Self {
        Self {
            info_hash: job.info_hash.as_string(),
            state: if job.error.is_some() {
                "failed"
            } else {
                "resolving"
            },
            elapsed_ms: u64::try_from(job.elapsed.as_millis()).unwrap_or(u64::MAX),
            peers_found: job.peers_found,
            peers_connected: job.peers_connected,
            last_error: job.last_error,
            error: job.error,
        }
    }
}

const ADD_NOT_FOUND: Problem = Problem::new(
    StatusCode::NOT_FOUND,
    "add-not-found",
    "no magnet add is running or recently failed for this info hash",
);

async fn add_jobs(State(engine): State<Engine>) -> Response {
    let jobs: Vec<AddJob> = engine.add_jobs().into_iter().map(AddJob::from).collect();
    ([(header::CACHE_CONTROL, "no-store")], Json(jobs)).into_response()
}

async fn add_job(
    State(engine): State<Engine>,
    Path(ih): Path<String>,
) -> Result<Response, Problem> {
    let ih = ih.parse::<Id20>().map_err(|_| ADD_NOT_FOUND)?;
    let job = engine.add_job(&ih).ok_or(ADD_NOT_FOUND)?;
    Ok((
        [(header::CACHE_CONTROL, "no-store")],
        Json(AddJob::from(job)),
    )
        .into_response())
}

/// Cancel a running magnet add, or forget a failed one.
async fn cancel_add(
    State(engine): State<Engine>,
    Path(ih): Path<String>,
) -> Result<StatusCode, Problem> {
    let ih = ih.parse::<Id20>().map_err(|_| ADD_NOT_FOUND)?;
    if engine.cancel_add(&ih) {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(ADD_NOT_FOUND)
    }
}

pub(crate) async fn remove_torrent(engine: &Engine, ih: Id20) -> Result<(), Problem> {
    match engine.remove(&ih).await {
        Ok(()) => {}
        Err(EngineError::NotFound) => return Err(NOT_FOUND),
        Err(error) => {
            tracing::warn!(%error, info_hash = %ih.as_string(), "torrent removal failed");
            return Err(Problem::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "remove-unavailable",
                "torrent removal could not be committed; retry",
            ));
        }
    }
    Ok(())
}

/// A link an add or play may give: [`remote_link`], or an `http(s)` URL of a
/// `.torrent` file, which the server fetches ([`crate::fetch`]).
pub(crate) async fn add_link(engine: &Engine, link: &str) -> Result<Link, Problem> {
    if crate::fetch::is_url(link) {
        crate::fetch::fetch(engine, link).await
    } else {
        remote_link(link)
    }
}

pub(crate) fn remote_link(link: &str) -> Result<Link, Problem> {
    // File paths are only accepted by the local CLI. A remote client uploads bytes.
    let hash = link.len() == 40 && link.bytes().all(|b| b.is_ascii_hexdigit());
    if !(link.starts_with("magnet:") || hash) {
        return Err(BAD_LINK);
    }
    Link::parse(link).map_err(|_| BAD_LINK)
}

pub(crate) const PIECE_TOO_LARGE: Problem = Problem::new(
    StatusCode::UNPROCESSABLE_ENTITY,
    "piece-too-large",
    "four pieces of this torrent exceed the server's payload memory limit (the cache size, or 256 MiB if larger)",
);

/// How long an add request waits for a magnet's metadata before answering
/// [`STILL_RESOLVING`]; the engine keeps fetching it for up to its metadata timeout.
pub(crate) const ADD_WAIT: Duration = Duration::from_secs(20);

/// The longest metadata wait a caller may ask for with `wait_seconds`.
pub(crate) const MAX_WAIT_SECS: u64 = 120;

/// A caller's `wait_seconds`, or `default` when it gave none; `None` when out of range.
pub(crate) fn metadata_wait(seconds: Option<u64>, default: Duration) -> Option<Duration> {
    match seconds {
        None => Some(default),
        Some(s) if s <= MAX_WAIT_SECS => Some(Duration::from_secs(s)),
        Some(_) => None,
    }
}

const INVALID_WAIT: Problem = Problem::new(
    StatusCode::BAD_REQUEST,
    "invalid-wait",
    "wait_seconds must be a whole number from 0 to 120, given once",
);

const INVALID_TEMPORARY: Problem = Problem::new(
    StatusCode::BAD_REQUEST,
    "invalid-temporary",
    "temporary must be true or false",
);

#[derive(Deserialize)]
struct AddQuery {
    wait_seconds: Option<u64>,
}

/// The add is still running (a magnet's metadata is being fetched) or the
/// engine is briefly busy: a retry joins it.
pub(crate) const STILL_RESOLVING: Problem = Problem::new(
    StatusCode::SERVICE_UNAVAILABLE,
    "torrent-unavailable",
    "torrent metadata is still resolving or registration is temporarily unavailable; retry",
)
.with_retry_after("5");

/// The engine gave up on a magnet: no peer sent its metadata in time.
pub(crate) const METADATA_TIMEOUT: Problem = Problem::new(
    StatusCode::GATEWAY_TIMEOUT,
    "metadata-timeout",
    "no peer sent the torrent's metadata within the metadata timeout; try again later or upload the .torrent file",
);

/// Fetching a magnet's metadata failed for another reason (no way to find
/// peers, or peers sent metadata that does not match the info hash).
pub(crate) const METADATA_UNAVAILABLE: Problem = Problem::new(
    StatusCode::BAD_GATEWAY,
    "metadata-unavailable",
    "the torrent's metadata could not be fetched from peers; try again later or upload the .torrent file",
);

const BAD_TORRENT: Problem = Problem::new(
    StatusCode::BAD_REQUEST,
    "invalid-torrent",
    "the torrent file is not valid BitTorrent v1 metainfo",
);

/// How an add treats the temporary flag ([`AddOptions::temporary`]).
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Keeping {
    /// Kept, and keeps a temporary torrent already registered.
    Keep,
    /// A new torrent is temporary; a registered one stays as it is.
    Temporary,
    /// A new torrent is kept; a registered one stays as it is.
    AsIs,
}

impl Keeping {
    /// What an add with this `temporary` flag asks for.
    pub(crate) fn asked(temporary: bool) -> Self {
        if temporary {
            Self::Temporary
        } else {
            Self::Keep
        }
    }
}

/// Add `link`, waiting at most `wait` for a new magnet's metadata ([`ADD_WAIT`]
/// for anything else). A magnet keeps resolving in the engine after that (up
/// to its metadata timeout), and a retry joins it, so slow metadata answers
/// 503 with Retry-After until the torrent is registered, then 504 if the
/// engine gave up. The wait ends as soon as the metadata arrives; dropping
/// this future ends only the wait, never the lookup.
pub(crate) async fn resolve(
    engine: &Engine,
    link: Link,
    details: TorrentDetails,
    wait: Duration,
    keeping: Keeping,
) -> Result<(TorrentHandle, bool), Problem> {
    let details = normalize_details(details)?;
    let magnet = matches!(link, Link::Magnet { .. });
    // A known torrent only needs loading: a short wait must not refuse it.
    let wait = match &link {
        Link::Magnet { info_hash, .. } if engine.entry(info_hash).is_none() => wait,
        _ => ADD_WAIT,
    };
    let opts = AddOptions {
        temporary: keeping == Keeping::Temporary,
        ..AddOptions::default()
    };
    let add = async {
        if keeping == Keeping::Keep {
            engine.add_link_with_details(&link, opts, details).await
        } else {
            engine.add_link_as_is(&link, opts, details).await
        }
    };
    match tokio::time::timeout(wait, add).await {
        Ok(Ok(torrent)) => Ok(torrent),
        Ok(Err(error)) => Err(add_problem(&error, magnet)),
        Err(_) => Err(STILL_RESOLVING),
    }
}

/// The answer to an add that failed with `error`; `magnet` when the link was one.
pub(crate) fn add_problem(error: &EngineError, magnet: bool) -> Problem {
    match error {
        error if error.is_metadata_timeout() => METADATA_TIMEOUT,
        EngineError::Metadata(_) => METADATA_UNAVAILABLE,
        EngineError::Busy | EngineError::ShuttingDown => STILL_RESOLVING,
        EngineError::PieceTooLarge { .. } => PIECE_TOO_LARGE,
        EngineError::Internal(_) => ADD_FAILED,
        EngineError::Cancelled => ADD_CANCELLED,
        // A magnet's link was valid: what failed is the metainfo its peers sent.
        _ if magnet => METADATA_UNAVAILABLE,
        _ => BAD_TORRENT,
    }
}

/// `DELETE /api/v1/adds/{ih}` (or the torrent) stopped this add.
pub(crate) const ADD_CANCELLED: Problem = Problem::new(
    StatusCode::CONFLICT,
    "add-cancelled",
    "the add was cancelled before the torrent's metadata arrived",
);

const ADD_FAILED: Problem = Problem::new(
    StatusCode::INTERNAL_SERVER_ERROR,
    "add-failed",
    "adding the torrent failed unexpectedly; see the server log",
);

const INVALID_DETAILS: Problem = Problem::new(
    StatusCode::BAD_REQUEST,
    "invalid-torrent-details",
    "Titles must be at most 512 bytes without control characters. URLs must be absolute HTTP(S) URLs without credentials and at most 2048 bytes.",
);

pub(crate) fn normalize_details(mut details: TorrentDetails) -> Result<TorrentDetails, Problem> {
    for title in [&mut details.title, &mut details.original_title] {
        *title = title
            .take()
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty());
        if title
            .as_ref()
            .is_some_and(|value| value.len() > 512 || value.chars().any(char::is_control))
        {
            return Err(INVALID_DETAILS);
        }
    }
    for field in [&mut details.poster_url, &mut details.description_url] {
        if let Some(raw) = field.take() {
            let value = raw.trim();
            if value.is_empty() {
                continue;
            }
            let url = url::Url::parse(value).map_err(|_| INVALID_DETAILS)?;
            if !matches!(url.scheme(), "http" | "https")
                || url.host().is_none()
                || !url.username().is_empty()
                || url.password().is_some()
                || url.as_str().len() > 2048
                || value.chars().any(char::is_control)
            {
                return Err(INVALID_DETAILS);
            }
            *field = Some(url.into());
        }
    }
    details.remove_poster_email();
    Ok(details)
}

/// What an add form holds.
// Only the console reads the display name and `uploaded`; the API ignores them.
#[cfg_attr(not(feature = "web-ui"), expect(dead_code))]
pub(crate) struct AddForm {
    pub(crate) link: Link,
    pub(crate) details: TorrentDetails,
    /// The magnet's display name (`dn`), if it has one.
    pub(crate) display_name: Option<String>,
    /// The torrent came from an uploaded file, not the link field.
    pub(crate) uploaded: bool,
    /// `temporary=true`: play without keeping.
    pub(crate) temporary: bool,
}

/// An add form: the link or uploaded file, the details, and the magnet's
/// display name.
pub(crate) async fn multipart_add(
    engine: &Engine,
    mut form: Multipart,
) -> Result<AddForm, Problem> {
    let mut link = None;
    let mut display_name = None;
    let mut torrent = None;
    let mut temporary = false;
    let mut details = TorrentDetails::default();
    let mut fields = std::collections::HashSet::new();
    while let Some(field) = form
        .next_field()
        .await
        .map_err(|error| upload_error(error.status()))?
    {
        let name = field.name().ok_or(BAD_LINK)?.to_owned();
        if !fields.insert(name.clone()) {
            return Err(BAD_LINK);
        }
        if name == "torrent" {
            if field.file_name().is_some_and(|value| !value.is_empty()) {
                let bytes = field
                    .bytes()
                    .await
                    .map_err(|error| upload_error(error.status()))?;
                if bytes.is_empty() {
                    return Err(BAD_LINK);
                }
                torrent = Some(Link::Torrent(bytes.to_vec()));
            }
            continue;
        }
        let text = field
            .text()
            .await
            .map_err(|error| upload_error(error.status()))?;
        match name.as_str() {
            "link" if !text.trim().is_empty() => {
                link = Some(add_link(engine, text.trim()).await?);
                display_name = magnet_name(text.trim());
            }
            "link" => {}
            "category" => details.category = text.trim().parse().map_err(|_| INVALID_CATEGORY)?,
            "title" => details.title = Some(text),
            "original_title" => details.original_title = Some(text),
            "poster_url" => details.poster_url = Some(text),
            "description_url" => details.description_url = Some(text),
            "temporary" => temporary = text.trim().parse().map_err(|_| INVALID_TEMPORARY)?,
            _ => return Err(BAD_LINK),
        }
    }
    match (link, torrent) {
        (Some(link), None) => Ok(AddForm {
            link,
            details,
            display_name,
            uploaded: false,
            temporary,
        }),
        (None, Some(link)) => Ok(AddForm {
            link,
            details,
            display_name: None,
            uploaded: true,
            temporary,
        }),
        _ => Err(BAD_LINK),
    }
}

/// A magnet link's display name (`dn`), if it has a nonempty one.
fn magnet_name(link: &str) -> Option<String> {
    let query = link.strip_prefix("magnet:?")?;
    url::form_urlencoded::parse(query.as_bytes())
        .find(|(key, _)| key == "dn")
        .map(|(_, value)| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

fn upload_error(status: StatusCode) -> Problem {
    Problem::new(
        status,
        "invalid-body",
        "could not read the torrent request body or it exceeds the request limit",
    )
}

async fn add(State(engine): State<Engine>, req: Request) -> Result<Response, Problem> {
    // Checked before a link is fetched; a JSON body may give it instead.
    let Query(query) = Query::<AddQuery>::try_from_uri(req.uri()).map_err(|_| INVALID_WAIT)?;
    let mut wait = metadata_wait(query.wait_seconds, ADD_WAIT).ok_or(INVALID_WAIT)?;
    let content_type = req
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(';').next())
        .map(str::trim);
    let mut temporary = false;
    let (link, details) = match content_type {
        Some(t) if t.eq_ignore_ascii_case("multipart/form-data") => {
            let form = Multipart::from_request(req, &engine)
                .await
                .map_err(|error| upload_error(error.status()))?;
            let form = multipart_add(&engine, form).await?;
            temporary = form.temporary;
            (form.link, form.details)
        }
        Some(t) if t.eq_ignore_ascii_case("application/x-bittorrent") => {
            let body = Bytes::from_request(req, &engine)
                .await
                .map_err(|error| upload_error(error.status()))?;
            (Link::Torrent(body.to_vec()), TorrentDetails::default())
        }
        Some(t) if t.eq_ignore_ascii_case("application/json") => {
            let body = Bytes::from_request(req, &engine)
                .await
                .map_err(|error| upload_error(error.status()))?;
            // The link first, then the details, so each mistake gets its own problem.
            let input: serde_json::Map<String, serde_json::Value> =
                serde_json::from_slice(&body).map_err(|_| BAD_LINK)?;
            let link = input
                .get("link")
                .and_then(serde_json::Value::as_str)
                .ok_or(BAD_LINK)?;
            // null means unset, as in a play's body.
            if let Some(seconds) = input.get("wait_seconds").filter(|v| !v.is_null()) {
                let seconds = seconds.as_u64().filter(|_| query.wait_seconds.is_none());
                wait = metadata_wait(Some(seconds.ok_or(INVALID_WAIT)?), ADD_WAIT)
                    .ok_or(INVALID_WAIT)?;
            }
            if let Some(value) = input.get("temporary").filter(|v| !v.is_null()) {
                temporary = value.as_bool().ok_or(INVALID_TEMPORARY)?;
            }
            let link = add_link(&engine, link).await?;
            if let Some(category) = input.get("category") {
                TorrentCategory::deserialize(category).map_err(|_| INVALID_CATEGORY)?;
            }
            let details = TorrentDetails::deserialize(&serde_json::Value::Object(input))
                .map_err(|_| INVALID_DETAILS)?;
            (link, details)
        }
        _ => {
            return Err(Problem::new(
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                "unsupported-media-type",
                "use application/json, application/x-bittorrent or multipart/form-data",
            ));
        }
    };
    let job = match &link {
        Link::Magnet { info_hash, .. } => Some(*info_hash),
        _ => None,
    };
    let (torrent, created) =
        match resolve(&engine, link, details, wait, Keeping::asked(temporary)).await {
            Ok(added) => added,
            Err(problem) => return Ok(with_add_job(&engine, problem, job)),
        };
    // An idle temporary torrent added again gets its whole wait again.
    torrent.touch();
    let entry = Entry::Active(torrent.clone());
    let body = Json(summary(&engine, &entry));
    Ok(if created {
        (
            StatusCode::CREATED,
            [(
                header::LOCATION,
                format!("/api/v1/torrents/{}", torrent.info_hash().as_string()),
            )],
            body,
        )
            .into_response()
    } else {
        body.into_response()
    })
}

/// `problem` as a response; while the magnet `job` is still resolving, with a
/// Location of its add job, which reports progress and cancels it.
pub(crate) fn with_add_job(engine: &Engine, problem: Problem, job: Option<Id20>) -> Response {
    let mut response = problem.into_response();
    if problem == STILL_RESOLVING
        && let Some(Ok(location)) = job
            .filter(|ih| engine.is_resolving(ih))
            .map(|ih| format!("/api/v1/adds/{}", ih.as_string()).parse())
    {
        response.headers_mut().insert(header::LOCATION, location);
    }
    response
}

#[derive(Deserialize)]
pub(crate) struct StreamLink {
    link: String,
    file: Option<u32>,
    temporary: Option<String>,
}

/// `GET /stream?link=…`: a redirect to a registered torrent's stream. With
/// `temporary=true` a torrent that is not registered is first added to play
/// without keeping, for players that can only open a URL; a registered one
/// stays as it is.
// Both variants are a Response (the error is the reply), so boxing the error
// would not shrink the Result.
#[allow(clippy::result_large_err)]
pub(crate) async fn link_stream(
    State(engine): State<Engine>,
    Extension(auth): Extension<Arc<dyn Authenticator>>,
    parts: axum::http::request::Parts,
    input: Result<Query<StreamLink>, QueryRejection>,
) -> Result<Response, Response> {
    let Query(input) = input.map_err(|_| BAD_LINK.into_response())?;
    let temporary = match input.temporary.as_deref() {
        None | Some("false") => false,
        Some("true") => true,
        Some(_) => return Err(INVALID_TEMPORARY.into_response()),
    };
    let link = remote_link(&input.link).map_err(IntoResponse::into_response)?;
    let Link::Magnet { info_hash, .. } = link else {
        return Err(BAD_LINK.into_response());
    };
    let torrent = match engine.entry(&info_hash) {
        Some(torrent) => torrent,
        None if temporary => {
            if let Some(refusal) = crate::auth::add_refusal(auth.as_ref(), &parts) {
                return Err(refusal);
            }
            let wait = crate::play::play_wait(engine.config().metadata_timeout);
            let details = TorrentDetails::default();
            let (torrent, _) = resolve(&engine, link, details, wait, Keeping::Temporary)
                .await
                .map_err(|problem| with_add_job(&engine, problem, Some(info_hash)))?;
            Entry::Active(torrent)
        }
        None => return Err(NOT_FOUND.into_response()),
    };
    // The redirect counts as use: an idle temporary torrent is not removed
    // just before the player follows it.
    if let Entry::Active(torrent) = &torrent {
        torrent.touch();
    }
    // Without a file: where watching stopped, else the next episode, the
    // first one or the film, as the console, the TV app and the CLI start.
    let file = input
        .file
        .or_else(|| {
            let record = engine.record(&torrent.info_hash());
            crate::start_file::start_file_of(&torrent.files(), record.as_ref())
        })
        .filter(|&i| torrent.file(i).is_some_and(|f| !f.padding))
        .map(FileIdx)
        .ok_or_else(|| FILE_NOT_FOUND.into_response())?;
    Ok((
        StatusCode::FOUND,
        [
            (header::LOCATION, entry_stream_path(&torrent, file)),
            (header::CACHE_CONTROL, "no-store".into()),
        ],
    )
        .into_response())
}

#[derive(Deserialize)]
struct PlaybackInput {
    file: Option<u32>,
    ttl_seconds: Option<u64>,
}

#[derive(Serialize)]
pub(crate) struct PlaybackLink {
    pub path: String,
    pub expires_in_seconds: Option<u64>,
}

async fn playback(
    State(engine): State<Engine>,
    Path(ih): Path<String>,
    Extension(auth): Extension<Arc<dyn Authenticator>>,
    input: Result<Json<PlaybackInput>, JsonRejection>,
) -> Result<Response, Problem> {
    let Json(input) = input.map_err(|error| {
        Problem::new(
            error.status(),
            "invalid-playback-request",
            "send a JSON object with optional file and ttl_seconds",
        )
    })?;
    let link = playback_link(
        &engine,
        auth.as_ref(),
        &ih,
        input.file,
        input.ttl_seconds.unwrap_or(DEFAULT_PLAYBACK_TTL_SECS),
    )?;
    // The link counts as use, as in `POST /play`. Not in `playback_link`: an
    // open console page makes links too, and must not hold a torrent.
    if let Ok(Entry::Active(torrent)) = get_entry(&engine, &ih) {
        torrent.touch();
    }
    Ok(([(header::CACHE_CONTROL, "no-store")], Json(link)).into_response())
}

/// A playback link lifetime in range (1 s to 12 h).
pub(crate) fn check_playback_ttl(ttl: u64) -> Result<(), Problem> {
    if (1..=MAX_PLAYBACK_TTL_SECS).contains(&ttl) {
        Ok(())
    } else {
        Err(Problem::new(
            StatusCode::BAD_REQUEST,
            "invalid-playback-ttl",
            "ttl_seconds must be between 1 and 43200",
        ))
    }
}

pub(crate) fn playback_link(
    engine: &Engine,
    auth: &dyn Authenticator,
    ih: &str,
    file: Option<u32>,
    ttl: u64,
) -> Result<PlaybackLink, Problem> {
    let torrent = get_entry(engine, ih)?;
    let file = file.map(FileIdx);
    check_playback_ttl(ttl)?;
    let hash = torrent.info_hash();
    let mut path = match file {
        Some(file) if torrent.file(file.0).is_some_and(|f| !f.padding) => {
            entry_stream_path(&torrent, file)
        }
        Some(_) => return Err(FILE_NOT_FOUND),
        None => format!("/playlist/{}.m3u", hash.as_string()),
    };
    let query = auth.playback_query(hash, file, ttl).map_err(|detail| {
        Problem::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "playback-link-unavailable",
            detail,
        )
    })?;
    let expires_in_seconds = query.as_ref().map(|_| ttl);
    if let Some(query) = query {
        path.push('?');
        path.push_str(&query);
    }
    Ok(PlaybackLink {
        path,
        expires_in_seconds,
    })
}

const PREBUFFER_NOT_FOUND: Problem = Problem::new(
    StatusCode::NOT_FOUND,
    "prebuffer-not-found",
    "no prebuffer session for this file",
);
const BAD_PREBUFFER: Problem = Problem::new(
    StatusCode::BAD_REQUEST,
    "invalid-prebuffer-request",
    "send no body or a JSON object with optional start_bytes (below the file size) and seconds (non-negative, or \"auto\")",
);
const TORRENT_UNAVAILABLE: Problem = Problem::new(
    StatusCode::SERVICE_UNAVAILABLE,
    "torrent-unavailable",
    "the torrent is loading or busy; retry",
)
.with_retry_after("1");
/// The torrent failed (its actor kept panicking): retrying will not help.
const TORRENT_FAILED: Problem = Problem::new(
    StatusCode::INTERNAL_SERVER_ERROR,
    "torrent-failed",
    "the torrent failed; remove it and add it again",
);

/// How much to buffer, as a request gives it: seconds of media (a JSON
/// number, non-negative) or the string `"auto"` (sized from the download and
/// media rates). Missing means Auto.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct BufferInput(pub BufferAsk);

impl<'de> Deserialize<'de> for BufferInput {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct Visit;
        impl serde::de::Visitor<'_> for Visit {
            type Value = BufferInput;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("a non-negative number of seconds or \"auto\"")
            }
            fn visit_f64<E: serde::de::Error>(self, v: f64) -> Result<BufferInput, E> {
                if v.is_finite() && v >= 0.0 {
                    Ok(BufferInput(BufferAsk::Secs(v)))
                } else {
                    Err(E::custom("seconds must be finite and non-negative"))
                }
            }
            fn visit_u64<E: serde::de::Error>(self, v: u64) -> Result<BufferInput, E> {
                self.visit_f64(v as f64)
            }
            fn visit_i64<E: serde::de::Error>(self, v: i64) -> Result<BufferInput, E> {
                self.visit_f64(v as f64)
            }
            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<BufferInput, E> {
                if v.eq_ignore_ascii_case("auto") {
                    Ok(BufferInput(BufferAsk::Auto))
                } else {
                    Err(E::custom("expected \"auto\""))
                }
            }
        }
        d.deserialize_any(Visit)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PrebufferInput {
    start_bytes: Option<u64>,
    seconds: Option<BufferInput>,
    /// Open a session of the caller's own instead of the file's shared one.
    #[serde(default)]
    new_session: bool,
}

/// Which prebuffer session a call warms.
#[derive(Clone, Copy)]
pub(crate) enum Session {
    /// The file's shared session.
    Shared,
    /// A new session of the caller's own.
    New,
    /// This live session.
    Id(u64),
}

/// A prebuffer session's progress as the API reports it.
#[derive(Serialize)]
pub(crate) struct Prebuffer {
    /// Address a session of one's own by this id.
    pub session_id: u64,
    /// Whether this is the file's shared session.
    pub shared: bool,
    pub file_index: u32,
    pub start_bytes: u64,
    pub ready_bytes: u64,
    pub target_bytes: u64,
    /// What was asked: the seconds at the media rate, before the memory bound.
    pub asked_bytes: u64,
    /// The cache holds only `target_bytes` of what was asked and cannot grow.
    pub memory_limited: bool,
    pub percent: u8,
    pub ready: bool,
    pub health: &'static str,
    pub needed_bytes_per_sec: Option<u64>,
    pub download_bytes_per_sec: u64,
    pub eta_ms: Option<u64>,
    /// The caller asked for `"auto"`.
    pub auto: bool,
    /// Seconds of media the session holds before it is ready: what was
    /// asked, or Auto's current choice (it moves with the download rate);
    /// null while Auto waits for the media rate.
    pub seconds: Option<f64>,
}

impl From<PrebufferStatus> for Prebuffer {
    fn from(status: PrebufferStatus) -> Self {
        Self {
            session_id: status.id.0,
            shared: status.shared,
            file_index: status.file.0,
            start_bytes: status.start,
            ready_bytes: status.ready_bytes,
            target_bytes: status.target_bytes,
            asked_bytes: status.asked_bytes,
            memory_limited: status.memory_limited,
            percent: percent(status.ready, status.ready_bytes, status.target_bytes),
            ready: status.ready,
            health: status.health.as_str(),
            needed_bytes_per_sec: status.needed_bps,
            download_bytes_per_sec: status.download_bps,
            eta_ms: status
                .eta
                .map(|eta| u64::try_from(eta.as_millis()).unwrap_or(u64::MAX)),
            auto: status.auto,
            seconds: status.seconds,
        }
    }
}

/// Whole percent of `target` that is ready: 100 only once the session is ready.
pub(crate) fn percent(ready: bool, ready_bytes: u64, target: u64) -> u8 {
    if ready || target == 0 {
        return 100;
    }
    let share = u128::from(ready_bytes.min(target)) * 100 / u128::from(target);
    u8::try_from(share).unwrap_or(100).min(99)
}

/// The file index in a prebuffer path, if it names a real (non-padding) file of
/// the entry.
fn media_file(entry: &Entry, file: &str) -> Result<FileIdx, Problem> {
    file.parse::<u32>()
        .ok()
        .filter(|&i| entry.file(i).is_some_and(|f| !f.padding))
        .map(FileIdx)
        .ok_or(FILE_NOT_FOUND)
}

/// Start (or refresh) the shared session warming `file` of the torrent from
/// `start`, loading a stored torrent first.
pub(crate) async fn prebuffer(
    engine: &Engine,
    ih: &str,
    file: &str,
    start: u64,
    ask: impl Into<BufferAsk>,
) -> Result<Prebuffer, Problem> {
    prebuffer_in(engine, ih, file, start, ask.into(), Session::Shared).await
}

const PREBUFFER_SESSIONS_FULL: Problem = Problem::new(
    StatusCode::SERVICE_UNAVAILABLE,
    "prebuffer-sessions-full",
    "the torrent already has four prebuffer sessions of callers' own; cancel one or wait for one to end",
)
.with_retry_after("5");

/// [`prebuffer`] for `session`.
pub(crate) async fn prebuffer_in(
    engine: &Engine,
    ih: &str,
    file: &str,
    start: u64,
    ask: BufferAsk,
    session: Session,
) -> Result<Prebuffer, Problem> {
    let entry = get_entry(engine, ih)?;
    let file = media_file(&entry, file)?;
    let torrent =
        match tokio::time::timeout(crate::LOAD_TIMEOUT, engine.torrent(&entry.info_hash())).await {
            Ok(Ok(torrent)) => torrent,
            Ok(Err(EngineError::NotFound)) => return Err(NOT_FOUND),
            // Never loads: retrying would not help.
            Ok(Err(EngineError::PieceTooLarge { .. })) => return Err(PIECE_TOO_LARGE),
            Ok(Err(_)) | Err(_) => return Err(TORRENT_UNAVAILABLE),
        };
    let start_in = |torrent: &TorrentHandle| match &session {
        Session::Shared => torrent.prebuffer(file, start, ask),
        Session::New => torrent.prebuffer_session(file, start, ask),
        Session::Id(id) => torrent.prebuffer_refresh(ReaderId(*id), file, start, ask),
    };
    let mut warmed = start_in(&torrent);
    if matches!(warmed, Err(EngineError::ShuttingDown)) {
        // An idle unload may have taken the torrent since it was loaded.
        if let Ok(Ok(torrent)) =
            tokio::time::timeout(crate::LOAD_TIMEOUT, engine.reload(&torrent)).await
        {
            warmed = start_in(&torrent);
        }
    }
    match warmed {
        Ok(status) => Ok(status.into()),
        Err(EngineError::NotFound) if matches!(session, Session::Id(_)) => Err(PREBUFFER_NOT_FOUND),
        Err(EngineError::Busy) if matches!(session, Session::New) => Err(PREBUFFER_SESSIONS_FULL),
        Err(EngineError::NoSuchFile) => Err(FILE_NOT_FOUND),
        Err(EngineError::BadRange) => Err(BAD_PREBUFFER),
        Err(EngineError::Internal(_)) => Err(TORRENT_FAILED),
        Err(_) => Err(TORRENT_UNAVAILABLE),
    }
}

/// The live shared session warming `file` (or session `id` of it), refreshing
/// its lease. A stored torrent has none and is not loaded.
pub(crate) fn prebuffer_progress(
    engine: &Engine,
    ih: &str,
    file: &str,
    id: Option<u64>,
) -> Result<Prebuffer, Problem> {
    let entry = get_entry(engine, ih)?;
    let file = media_file(&entry, file)?;
    match entry {
        Entry::Active(torrent) if torrent.failure().is_some() => Err(TORRENT_FAILED),
        Entry::Active(torrent) => match id {
            None => torrent.prebuffer_status(file),
            Some(id) => torrent.prebuffer_session_status(ReaderId(id), file),
        }
        .map(Prebuffer::from)
        .ok_or(PREBUFFER_NOT_FOUND),
        Entry::Stored(_) => Err(PREBUFFER_NOT_FOUND),
    }
}

fn no_store(body: Prebuffer) -> Response {
    ([(header::CACHE_CONTROL, "no-store")], Json(body)).into_response()
}

const PREBUFFER_MEDIA_TYPE: Problem = Problem::new(
    StatusCode::UNSUPPORTED_MEDIA_TYPE,
    "unsupported-media-type",
    "send Content-Type: application/json (the body may be empty)",
);

/// Whether the request declares a JSON body (`application/json`, any parameters).
/// Starting a download must not be reachable by a CORS-simple cross-site POST
/// (form or `text/plain`), which a loopback daemon without auth would accept.
pub(crate) fn declares_json(headers: &header::HeaderMap) -> bool {
    headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(';').next())
        .is_some_and(|t| t.trim().eq_ignore_ascii_case("application/json"))
}

/// A prebuffer request body: JSON, possibly empty (all defaults).
fn prebuffer_input(
    headers: &header::HeaderMap,
    body: Result<Bytes, BytesRejection>,
) -> Result<(PrebufferInput, BufferAsk), Problem> {
    if !declares_json(headers) {
        return Err(PREBUFFER_MEDIA_TYPE);
    }
    let body = body.map_err(|error| upload_error(error.status()))?;
    let input = if body.iter().all(u8::is_ascii_whitespace) {
        PrebufferInput {
            start_bytes: None,
            seconds: None,
            new_session: false,
        }
    } else {
        serde_json::from_slice::<PrebufferInput>(&body).map_err(|_| BAD_PREBUFFER)?
    };
    let ask = input.seconds.map_or(BufferAsk::Auto, |s| s.0);
    Ok((input, ask))
}

async fn start_prebuffer(
    State(engine): State<Engine>,
    Path((ih, file)): Path<(String, String)>,
    headers: header::HeaderMap,
    body: Result<Bytes, BytesRejection>,
) -> Result<Response, Problem> {
    let (input, ask) = prebuffer_input(&headers, body)?;
    let session = if input.new_session {
        Session::New
    } else {
        Session::Shared
    };
    let start = input.start_bytes.unwrap_or(0);
    let status = prebuffer_in(&engine, &ih, &file, start, ask, session).await?;
    Ok(no_store(status))
}

async fn prebuffer_status(
    State(engine): State<Engine>,
    Path((ih, file)): Path<(String, String)>,
) -> Result<Response, Problem> {
    prebuffer_progress(&engine, &ih, &file, None).map(no_store)
}

/// Refresh or move a session of one's own.
async fn refresh_session(
    State(engine): State<Engine>,
    Path((ih, file, id)): Path<(String, String, String)>,
    headers: header::HeaderMap,
    body: Result<Bytes, BytesRejection>,
) -> Result<Response, Problem> {
    let id = id.parse::<u64>().map_err(|_| PREBUFFER_NOT_FOUND)?;
    let (input, ask) = prebuffer_input(&headers, body)?;
    if input.new_session {
        return Err(BAD_PREBUFFER);
    }
    let start = input.start_bytes.unwrap_or(0);
    let status = prebuffer_in(&engine, &ih, &file, start, ask, Session::Id(id)).await?;
    Ok(no_store(status))
}

async fn session_status(
    State(engine): State<Engine>,
    Path((ih, file, id)): Path<(String, String, String)>,
) -> Result<Response, Problem> {
    let id = id.parse::<u64>().map_err(|_| PREBUFFER_NOT_FOUND)?;
    prebuffer_progress(&engine, &ih, &file, Some(id)).map(no_store)
}

async fn cancel_session(
    State(engine): State<Engine>,
    Path((ih, file, id)): Path<(String, String, String)>,
) -> Result<StatusCode, Problem> {
    let id = id.parse::<u64>().map_err(|_| PREBUFFER_NOT_FOUND)?;
    let entry = get_entry(&engine, &ih)?;
    let file = media_file(&entry, &file)?;
    match entry {
        Entry::Active(torrent) if torrent.cancel_prebuffer_session(ReaderId(id), file) => {
            Ok(StatusCode::NO_CONTENT)
        }
        _ => Err(PREBUFFER_NOT_FOUND),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ResumeInput {
    position_ms: u64,
    #[serde(default)]
    duration_ms: Option<u64>,
}

const BAD_RESUME: Problem = Problem::new(
    StatusCode::BAD_REQUEST,
    "invalid-resume",
    "send a JSON object with position_ms and an optional duration_ms, in milliseconds",
);
const RESUME_UNAVAILABLE: Problem = Problem::new(
    StatusCode::CONFLICT,
    "resume-unavailable",
    "resume positions are kept only with persistence on, and never for a temporary torrent",
);
const RESUME_NOT_SAVED: Problem = Problem::new(
    StatusCode::SERVICE_UNAVAILABLE,
    "resume-not-saved",
    "the store could not save the resume position; retry",
)
.with_retry_after("5");

/// Save where a player stopped `file` (a player-reported time). Near the end the
/// file counts as finished: the mark is cleared and the file marked watched.
async fn save_resume(
    State(engine): State<Engine>,
    Path((ih, file)): Path<(String, String)>,
    body: Result<Json<ResumeInput>, axum::extract::rejection::JsonRejection>,
) -> Result<StatusCode, Problem> {
    let Ok(Json(input)) = body else {
        return Err(BAD_RESUME);
    };
    if input.duration_ms == Some(0) {
        return Err(BAD_RESUME);
    }
    let entry = get_entry(&engine, &ih)?;
    let file = media_file(&entry, &file)?;
    resume_result(
        &engine,
        engine
            .set_resume_time(
                entry.info_hash(),
                file.0,
                input.position_ms,
                input.duration_ms,
            )
            .await,
    )
}

/// Forget where `file` stopped and that it was watched, so it plays from the
/// start as new.
async fn clear_resume(
    State(engine): State<Engine>,
    Path((ih, file)): Path<(String, String)>,
) -> Result<StatusCode, Problem> {
    let entry = get_entry(&engine, &ih)?;
    let file = media_file(&entry, &file)?;
    resume_result(
        &engine,
        engine.clear_resume(entry.info_hash(), file.0).await,
    )
}

/// Mark `file` watched, as when a player finishes it: its resume mark goes and
/// it leaves `GET /api/v1/resume`.
async fn mark_watched(
    State(engine): State<Engine>,
    Path((ih, file)): Path<(String, String)>,
) -> Result<StatusCode, Problem> {
    set_watched(&engine, &ih, &file, true).await
}

/// Mark `file` unwatched; a resume mark at the end goes too. A mark part-way
/// (a rewatch) is kept and returns to `GET /api/v1/resume`.
async fn mark_unwatched(
    State(engine): State<Engine>,
    Path((ih, file)): Path<(String, String)>,
) -> Result<StatusCode, Problem> {
    set_watched(&engine, &ih, &file, false).await
}

async fn set_watched(
    engine: &Engine,
    ih: &str,
    file: &str,
    watched: bool,
) -> Result<StatusCode, Problem> {
    let entry = get_entry(engine, ih)?;
    let file = media_file(&entry, file)?;
    resume_result(
        engine,
        engine.set_watched(entry.info_hash(), file.0, watched).await,
    )
}

fn resume_result(engine: &Engine, result: Result<(), EngineError>) -> Result<StatusCode, Problem> {
    match result {
        Ok(()) => Ok(StatusCode::NO_CONTENT),
        Err(EngineError::NotFound) => Err(NOT_FOUND),
        Err(EngineError::NoSuchFile) => Err(FILE_NOT_FOUND),
        Err(EngineError::Temporary) => Err(RESUME_UNAVAILABLE),
        Err(_) if !engine.is_persistent() => Err(RESUME_UNAVAILABLE),
        // A real store failure (full disk, I/O): the client should retry, not
        // conclude persistence is off.
        Err(error) => {
            tracing::warn!(%error, "could not save a resume position");
            Err(RESUME_NOT_SAVED)
        }
    }
}

async fn cancel_prebuffer(
    State(engine): State<Engine>,
    Path((ih, file)): Path<(String, String)>,
) -> Result<StatusCode, Problem> {
    let entry = get_entry(&engine, &ih)?;
    let file = media_file(&entry, &file)?;
    if let Entry::Active(torrent) = entry {
        torrent.cancel_prebuffer(file);
    }
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use super::{fold, search_matches};

    /// The console folds with NFD and a table of the letters NFD keeps
    /// (`LETTERS` in console.js); each must fold as here, or a console search
    /// for `Łódź` would miss the card the API finds.
    #[test]
    fn console_search_letters_fold_as_the_server_does() {
        const CONSOLE: &str = include_str!("web_ui/assets/console.js");
        // Latin letters with no NFD decomposition that fold to ASCII here, and
        // the sigma that ends a word.
        const KEPT_BY_NFD: &str = "ßæœþðøđħıĳĸŀłŉŋŧſς";
        let table = CONSOLE
            .split_once("const LETTERS = {")
            .and_then(|(_, rest)| rest.split_once('}'))
            .map(|(table, _)| table)
            .unwrap_or_default();
        let mut letters = Vec::new();
        for pair in table
            .split(',')
            .map(str::trim)
            .filter(|pair| !pair.is_empty())
        {
            let (letter, folded) = pair.split_once(':').unwrap_or_default();
            let folded = folded.trim().trim_matches('"');
            assert_eq!(
                fold(letter),
                folded,
                "console.js folds {letter} differently"
            );
            // Capitals too (where one letter: `ß` has none).
            let upper = letter.to_uppercase();
            if upper.chars().count() == 1 {
                assert_eq!(fold(&upper), folded, "{upper}");
            }
            letters.push(letter.to_owned());
        }
        assert_eq!(letters.concat(), KEPT_BY_NFD);
        assert!(CONSOLE.contains(".replace(KEPT, (letter) => LETTERS[letter])"));
    }

    /// `\uXXXX` in a line of `testdata/search_fold.txt` as that character.
    fn unescape(line: &str) -> String {
        let mut parts = line.split("\\u");
        let mut out = parts.next().unwrap_or_default().to_owned();
        for part in parts {
            let (code, rest) = part.split_at(4);
            let code = u32::from_str_radix(code, 16).unwrap_or_else(|e| panic!("{line}: {e}"));
            out.extend(char::from_u32(code));
            out.push_str(rest);
        }
        out
    }

    /// The cases the console's and the TV app's fold pass too.
    #[test]
    fn search_fold_cases_shared_with_the_console_and_the_tv_app() {
        let mut cases = 0;
        for line in include_str!("../testdata/search_fold.txt").lines() {
            let Some((text, folded)) = line.split_once('\t') else {
                continue;
            };
            assert_eq!(fold(&unescape(text)), unescape(folded), "{line}");
            cases += 1;
        }
        assert!(cases >= 20, "{cases}");
    }

    #[test]
    fn search_matches_every_word() {
        let text = fold("Test.Movie.2024.1080p");
        assert!(search_matches(&text, &fold("test movie")));
        assert!(search_matches(&text, &fold("MOVIE test")));
        assert!(!search_matches(&text, &fold("test film")));
        assert!(search_matches(&text, &fold("")));
    }
}
