use std::convert::Infallible;

use axum::{
    Extension, Form, Json,
    extract::{
        Multipart, Path, Query, State, multipart::MultipartRejection, rejection::FormRejection,
    },
    http::{StatusCode, header},
    response::{IntoResponse, Response, Sse, sse::Event},
};
use datastar::prelude::{ElementPatchMode, PatchElements, PatchSignals};
use futures::{Stream, StreamExt, stream};
use seedpipe_engine::{BufferAsk, Id20, TorrentDetails};
use serde::Deserialize;

use super::{BrowserSession, Ui, views};
use crate::{api, problem::Problem};

/// How a console add turned out, short of an error.
enum Added {
    Created,
    Existing,
    /// A magnet still fetching its metadata: it shows as a placeholder card.
    Fetching,
}

pub(super) async fn add(
    State(ui): State<Ui>,
    form: Result<Multipart, MultipartRejection>,
) -> Response {
    let result = match form {
        Ok(form) => match api::multipart_add(&ui.engine, form).await {
            Ok(api::AddForm {
                link,
                details,
                display_name: name,
                uploaded,
                temporary,
            }) => {
                let magnet = match &link {
                    seedpipe_engine::Link::Magnet { info_hash, .. } => Some(*info_hash),
                    seedpipe_engine::Link::Torrent(_) => None,
                };
                let keeping = api::Keeping::asked(temporary);
                match api::resolve(&ui.engine, link, details, api::ADD_WAIT, keeping).await {
                    Ok((_, true)) => Ok(Added::Created),
                    Ok((_, false)) => Ok(Added::Existing),
                    // Not a failure: the engine keeps fetching and registers it.
                    Err(problem)
                        if problem.code() == api::STILL_RESOLVING.code()
                            && magnet.is_some_and(|hash| ui.engine.is_resolving(&hash)) =>
                    {
                        if let Some(hash) = magnet {
                            ui.adding.insert(hash, name);
                        }
                        Ok(Added::Fetching)
                    }
                    Err(problem) => Err(add_problem(&problem, uploaded)),
                }
            }
            Err(error) => Err(add_problem(&error, false)),
        },
        Err(_) => Err(("Could not read the upload form.", false)),
    };
    match result {
        Ok(added) => {
            let text = match added {
                Added::Created => "Torrent added.",
                Added::Existing => "Torrent already registered.",
                Added::Fetching => {
                    "Still fetching the torrent's details from peers. It appears in the library when they arrive."
                }
            };
            let message = views::message(text, false);
            let reset = PatchElements::new(views::add_form())
                .mode(ElementPatchMode::Replace)
                .write_as_axum_sse_event();
            response([
                PatchElements::new(&message).write_as_axum_sse_event(),
                reset,
                PatchSignals::new(r#"{"_addOpen":false,"_addLink":"","_addInvalid":false,"_search":"","_category":""}"#)
                    .write_as_axum_sse_event(),
            ])
        }
        // An input error marks the link and file fields (aria-invalid, red outline).
        Err((error, invalid)) => patches(
            views::add_error(error),
            Some(if invalid {
                r#"{"_addInvalid":true}"#
            } else {
                r#"{"_addInvalid":false}"#
            }),
        ),
    }
}

/// The Add dialog's message for a failed add, and whether it is about what
/// was entered (the fields are then marked invalid). `file`: the add was an
/// uploaded .torrent that the form read.
fn add_problem(problem: &Problem, file: bool) -> (&'static str, bool) {
    match problem.code() {
        "invalid-torrent" if file => ("This file is not a valid .torrent file.", true),
        // Also what sending both a link and a file gets.
        "invalid-torrent" => (
            "Enter a magnet link, a 40-character info hash or a link to a .torrent file, or choose a .torrent file (not both).",
            true,
        ),
        "torrent-fetch-failed" => (
            "Could not download a .torrent file from that link. Check it opens, or download it and choose the file.",
            true,
        ),
        "invalid-category" => ("Choose a category from the list.", false),
        "invalid-body" => (
            "Could not read the upload. A .torrent file can be at most 16 MiB.",
            true,
        ),
        "torrent-unavailable" => ("The server is busy. Try again in a moment.", false),
        "metadata-timeout" => (
            "No peer sent the torrent's details in time. Try again later, or upload the .torrent file.",
            false,
        ),
        "metadata-unavailable" => (
            "Could not get the torrent's details from peers. Try again later, or upload the .torrent file.",
            false,
        ),
        "piece-too-large" => (
            "This torrent's pieces are too large for the server's memory limit. Raise the cache size in Settings.",
            false,
        ),
        _ => (problem.detail(), false),
    }
}

pub(super) async fn files(
    State(ui): State<Ui>,
    Extension(session): Extension<BrowserSession>,
    Path(ih): Path<String>,
) -> Response {
    let entry = match api::get_entry(&ui.engine, &ih) {
        Ok(entry) => entry,
        Err(problem) => return dialog(Err(problem)),
    };
    dialog(Ok(files_dialog(&ui, &session, &entry, None).await))
}

/// The file list of `entry`, its subtitle links signed for the console's
/// playback address like its stream links.
async fn files_dialog(
    ui: &Ui,
    session: &BrowserSession,
    entry: &seedpipe_engine::Entry,
    error: Option<&str>,
) -> String {
    let settings = ui.settings.playback(&session.link_origin).await;
    let hash = entry.info_hash();
    let subtitle_url = |sub: &crate::Subtitle| {
        let query = ui
            .auth
            .playback_query(
                hash,
                Some(seedpipe_types::FileIdx(sub.file)),
                settings.ttl_secs,
            )
            .ok()
            .flatten()
            .map(|query| format!("?{query}"))
            .unwrap_or_default();
        format!(
            "{}{}{query}",
            settings.origin,
            crate::subtitle_path(entry, sub)
        )
    };
    let record = ui.engine.record(&hash);
    views::files(entry, record.as_ref(), &subtitle_url, error, ui.has_hls())
}

#[derive(Deserialize)]
pub(super) struct ResumeFile {
    file: u32,
    /// `continue`: dismissed from the Continue watching strip, which then
    /// changes in place (no dialog opens, WEB-14).
    #[serde(default)]
    from: Option<String>,
}

/// Forget where a file stopped (and that it was watched), then show the file
/// list again, or, from Continue watching, the strip without it.
pub(super) async fn clear_resume(
    State(ui): State<Ui>,
    Extension(session): Extension<BrowserSession>,
    Path(ih): Path<String>,
    Query(input): Query<ResumeFile>,
) -> Response {
    let strip = input.from.as_deref() == Some("continue");
    let entry = match api::get_entry(&ui.engine, &ih) {
        Ok(entry) => entry,
        Err(problem) if strip => return toast_error(problem.detail()),
        Err(problem) => return dialog(Err(problem)),
    };
    // Otherwise the same row comes back with nothing said.
    let error = match ui.engine.clear_resume(entry.info_hash(), input.file).await {
        Ok(_) => None,
        Err(error) => {
            tracing::warn!(%error, "could not clear a resume mark");
            Some("Could not forget where it stopped. Try again.")
        }
    };
    if strip {
        return match error {
            None => patches(
                views::continue_watching_now(&ui.engine),
                Some(r#"{"_toast":"Removed from Continue watching."}"#),
            ),
            Some(error) => toast_error(error),
        };
    }
    dialog(Ok(files_dialog(&ui, &session, &entry, error).await))
}

/// The page's warning toast saying `text`.
fn toast_error(text: &str) -> Response {
    let signal = serde_json::json!({ "_toastError": text }).to_string();
    response([PatchSignals::new(signal).write_as_axum_sse_event()])
}

/// `GET /ui/torrents/{ih}`: the torrent's own page, with signed stream links
/// for the console's playback address (WEB-12).
pub(super) async fn detail(
    State(ui): State<Ui>,
    Extension(session): Extension<BrowserSession>,
    Path(ih): Path<String>,
) -> Response {
    let show_logout = ui.session_key.is_some();
    let Ok(entry) = api::get_entry(&ui.engine, &ih) else {
        return not_in_library(show_logout);
    };
    let settings = ui.settings.playback(&session.link_origin).await;
    let hash = entry.info_hash();
    let link = |file: Option<u32>| {
        api::playback_link(
            &ui.engine,
            ui.auth.as_ref(),
            &hash.as_string(),
            file,
            settings.ttl_secs,
        )
        .ok()
        .map(|link| format!("{}{}", settings.origin, link.path))
    };
    let subtitle_url = |sub: &crate::Subtitle| {
        format!(
            "{}{}{}",
            settings.origin,
            crate::subtitle_path(&entry, sub),
            signed(&ui, hash, sub.file, settings.ttl_secs)
        )
    };
    let record = ui.engine.record(&hash);
    let html = views::detail(
        show_logout,
        &views::Detail {
            hls: ui.has_hls(),
            entry: &entry,
            record: record.as_ref(),
            added: ui.engine.added_at(&entry),
            link: &link,
            subtitle_url: &subtitle_url,
        },
    );
    (
        [(header::CACHE_CONTROL, "no-store")],
        axum::response::Html(html),
    )
        .into_response()
}

/// `?` and the signed playback query for `file`, or nothing without a token.
fn signed(ui: &Ui, hash: Id20, file: u32, ttl: u64) -> String {
    ui.auth
        .playback_query(hash, Some(seedpipe_types::FileIdx(file)), ttl)
        .ok()
        .flatten()
        .map(|query| format!("?{query}"))
        .unwrap_or_default()
}

fn not_in_library(show_logout: bool) -> Response {
    (
        StatusCode::NOT_FOUND,
        [(header::CACHE_CONTROL, "no-store")],
        axum::response::Html(views::notice(
            show_logout,
            "Not in the library",
            "This torrent is not in the library. It may have been removed.",
        )),
    )
        .into_response()
}

#[derive(Deserialize)]
pub(super) struct WatchFile {
    file: u32,
    #[serde(default)]
    start_ms: Option<u64>,
    /// `all=1` (Play all): go on to the next file the browser plays when
    /// this one ends.
    #[serde(default)]
    all: u8,
}

/// `GET /ui/torrents/{ih}/watch?file=N[&start_ms=][&all=1]`: play a file in
/// the browser (WEB-1). The stream is same-origin and root-relative, so the
/// console's `media-src 'self'` admits it whatever playback address is
/// set; its WebVTT subtitles come along as tracks. Without `start_ms` a
/// file that stopped part-way resumes there (a watched one starts over).
/// With `all`, the page links the next file in episode order, and the
/// player goes on to it when this one ends.
pub(super) async fn watch(
    State(ui): State<Ui>,
    Extension(session): Extension<BrowserSession>,
    Path(ih): Path<String>,
    Query(input): Query<WatchFile>,
) -> Response {
    let show_logout = ui.session_key.is_some();
    let Ok(entry) = api::get_entry(&ui.engine, &ih) else {
        return not_in_library(show_logout);
    };
    let hash = entry.info_hash();
    let name = entry
        .file(input.file)
        .filter(|file| !file.padding)
        .map(|file| file.path.join("/"))
        .unwrap_or_default();
    let hls = ui.has_hls() && views::hls_candidate(&name);
    let playable = views::can_watch_in_browser(&name, ui.has_hls());
    if !playable {
        return (
            StatusCode::NOT_FOUND,
            [(header::CACHE_CONTROL, "no-store")],
            axum::response::Html(views::notice(
                show_logout,
                "Cannot play this here",
                "Browsers play MP4, WebM and Ogg video and common audio files. Open the torrent's page for a stream link to use in an app.",
            )),
        )
            .into_response();
    }
    let settings = ui.settings.playback(&session.link_origin).await;
    let Ok(link) = api::playback_link(
        &ui.engine,
        ui.auth.as_ref(),
        &hash.as_string(),
        Some(input.file),
        settings.ttl_secs,
    ) else {
        return not_in_library(show_logout);
    };
    let all = entry.files();
    let tracks: Vec<_> = crate::subtitles_of(&all)
        .swap_remove(input.file as usize)
        .into_iter()
        .filter(crate::Subtitle::webvtt)
        .map(|sub| {
            let src = format!(
                "{}{}",
                crate::vtt_path(hash, sub.file),
                signed(&ui, hash, sub.file, settings.ttl_secs)
            );
            (src, sub.lang, sub.label)
        })
        .collect();
    let start_ms = input.start_ms.or_else(|| {
        let len = entry.file(input.file).map_or(0, |file| file.len);
        let mark = ui
            .engine
            .record(&hash)
            .and_then(|record| record.resume_of(input.file));
        views::stopped(mark, len).and_then(|stopped| stopped.start_ms())
    });
    let html = views::watch(
        show_logout,
        &views::Watch {
            hls,
            entry: &entry,
            file: input.file,
            src: &link.path,
            link: &format!("{}{}", settings.origin, link.path),
            tracks: &tracks,
            start_ms,
            play_all: input.all != 0,
            next: (input.all != 0)
                .then(|| views::next_in_queue(&all, ui.has_hls(), input.file))
                .flatten(),
        },
    );
    (
        [(header::CACHE_CONTROL, "no-store")],
        axum::response::Html(html),
    )
        .into_response()
}

/// `GET /ui/torrents/{ih}/debug`: the scheduler's report as a text download,
/// for attaching to a bug report. A torrent that is not running has none, so
/// that gets a page saying so (the link is a plain navigation).
pub(super) async fn debug_report(State(ui): State<Ui>, Path(ih): Path<String>) -> Response {
    const NOT_LOADED: &str = "This torrent is not loaded right now, so there is no report. Play something from it, then try again.";
    let show_logout = ui.session_key.is_some();
    let unavailable = |status: StatusCode, reason: &str| {
        (
            status,
            [(header::CACHE_CONTROL, "no-store")],
            axum::response::Html(views::debug_unavailable(show_logout, reason)),
        )
            .into_response()
    };
    let torrent = match api::get_entry(&ui.engine, &ih) {
        Ok(seedpipe_engine::Entry::Active(torrent)) => torrent,
        Ok(seedpipe_engine::Entry::Stored(_)) => {
            return unavailable(StatusCode::CONFLICT, NOT_LOADED);
        }
        Err(_) => return unavailable(StatusCode::NOT_FOUND, "This torrent is not in the library."),
    };
    match torrent.debug_report().await {
        Ok(text) => {
            let name = format!(
                "attachment; filename=\"seedpipe-debug-{}.txt\"",
                &torrent.info_hash().as_string()[..8]
            );
            (
                [
                    (header::CONTENT_TYPE, "text/plain; charset=utf-8".to_owned()),
                    (header::CONTENT_DISPOSITION, name),
                    (header::CACHE_CONTROL, "no-store".to_owned()),
                ],
                text,
            )
                .into_response()
        }
        Err(seedpipe_engine::EngineError::NotFound) => {
            unavailable(StatusCode::CONFLICT, NOT_LOADED)
        }
        Err(_) => unavailable(
            StatusCode::SERVICE_UNAVAILABLE,
            "The torrent is busy. Go back and try again in a moment.",
        ),
    }
}

pub(super) async fn edit_form(State(ui): State<Ui>, Path(ih): Path<String>) -> Response {
    dialog(
        api::get_entry(&ui.engine, &ih)
            .map(|entry| views::edit_form(entry.info_hash(), entry.name(), &entry.details(), None)),
    )
}

pub(super) async fn save_edit(
    State(ui): State<Ui>,
    Path(ih): Path<String>,
    form: Result<Form<TorrentDetails>, FormRejection>,
) -> Response {
    let entry = match api::get_entry(&ui.engine, &ih) {
        Ok(entry) => entry,
        Err(error) => return dialog(Err(error)),
    };
    let details = match form {
        Ok(Form(details)) => details,
        Err(_) => {
            return dialog(Ok(views::edit_form(
                entry.info_hash(),
                entry.name(),
                &entry.details(),
                Some("Could not read the edit form."),
            )));
        }
    };
    match api::edit_details(&ui.engine, &ih, api::DetailsEdit::replace(details.clone())).await {
        Ok(_) => patches(
            views::message("Torrent details saved.", false),
            Some(r#"{"_dialogOpen":false}"#),
        ),
        Err(error) => dialog(Ok(views::edit_form(
            entry.info_hash(),
            entry.name(),
            &details,
            Some(error.detail()),
        ))),
    }
}

/// What Keep says once done, in the console and (in its own words table) the TV app.
pub(super) const KEPT: &str = "Kept in the library.";

/// `POST /ui/torrents/{ih}/keep`: keep a temporary torrent (added from Lampa
/// with "Keep torrents in Seedpipe" off). As `POST /api/v1/torrents` without
/// `temporary`, which is what the TV app sends: its magnet link added again,
/// which keeps it. From the library's menu (a Datastar request) it says so in
/// the page's message; from the torrent's page (a form) it goes back there.
pub(super) async fn keep(
    State(ui): State<Ui>,
    Path(ih): Path<String>,
    headers: axum::http::HeaderMap,
) -> Response {
    let datastar = headers.contains_key("datastar-request");
    let result = match api::get_entry(&ui.engine, &ih) {
        Ok(entry) => match seedpipe_engine::Link::parse(&api::magnet_uri(&entry)) {
            Ok(link) => api::resolve(
                &ui.engine,
                link,
                TorrentDetails::default(),
                api::ADD_WAIT,
                api::Keeping::Keep,
            )
            .await
            .map(|(torrent, _)| torrent.info_hash()),
            Err(_) => Err(api::NOT_FOUND),
        },
        Err(problem) => Err(problem),
    };
    match (result, datastar) {
        (Ok(_), true) => patches(views::message(KEPT, false), None),
        (Ok(hash), false) => {
            axum::response::Redirect::to(&format!("/ui/torrents/{}", hash.as_string()))
                .into_response()
        }
        (Err(problem), true) => toast_error(problem.detail()),
        (Err(problem), false) => (
            problem.status(),
            [(header::CACHE_CONTROL, "no-store")],
            axum::response::Html(views::notice(
                ui.session_key.is_some(),
                "Could not keep the torrent",
                problem.detail(),
            )),
        )
            .into_response(),
    }
}

/// Give an app that asked for access the token, saying so when that also
/// turned on control from the network, as the CLI and the TV app do.
pub(super) async fn allow_access(State(ui): State<Ui>, Path(id): Path<String>) -> Response {
    let opens_network = ui.access.as_deref().is_some_and(|access| {
        access
            .waiting()
            .iter()
            .any(|request| request.id == id && request.opens_network)
    });
    let done = if opens_network {
        "Access allowed. Control from network is on now."
    } else {
        "Access allowed."
    };
    answered(&ui, |access| access.allow(&id), done)
}

/// Refuse an app that asked for access.
pub(super) async fn deny_access(State(ui): State<Ui>, Path(id): Path<String>) -> Response {
    answered(&ui, |access| access.deny(&id), "Access denied.")
}

/// Answer a request with `answer`, then show the ones left and what happened.
fn answered(ui: &Ui, answer: impl FnOnce(&crate::AccessRequests) -> bool, done: &str) -> Response {
    let access = ui.access.as_deref();
    let message = if access.is_some_and(answer) {
        views::message(done, false)
    } else {
        views::message("This request has expired or was already answered.", true)
    };
    patches(format!("{}{message}", views::access_requests(access)), None)
}

pub(super) async fn confirm_remove(State(ui): State<Ui>, Path(ih): Path<String>) -> Response {
    dialog(api::get_entry(&ui.engine, &ih).map(|entry| views::confirm_remove(&entry)))
}

pub(super) async fn remove(State(ui): State<Ui>, Path(ih): Path<String>) -> Response {
    let result = match api::get_entry(&ui.engine, &ih) {
        Ok(entry) => api::remove_torrent(&ui.engine, entry.info_hash()).await,
        Err(problem) => Err(problem),
    };
    match result {
        Ok(()) => patches(
            views::message("Torrent removed.", false),
            Some(r#"{"_dialogOpen":false}"#),
        ),
        Err(problem) => dialog(Err(problem)),
    }
}

#[derive(Deserialize)]
pub(super) struct RemoveCount {
    count: u32,
}

pub(super) async fn confirm_remove_all(Query(input): Query<RemoveCount>) -> Response {
    dialog(Ok(views::confirm_remove_all(input.count)))
}

/// The torrents to remove: those the page showed when it asked, by info hash.
#[derive(Deserialize)]
pub(super) struct RemoveAll {
    torrents: Vec<String>,
}

/// Remove the listed torrents. One that is already gone is fine; any other
/// failure stops there and is shown.
pub(super) async fn remove_all(State(ui): State<Ui>, Json(input): Json<RemoveAll>) -> Response {
    let Ok(hashes) = input
        .torrents
        .iter()
        .map(|hash| hash.parse::<Id20>())
        .collect::<Result<Vec<_>, _>>()
    else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    // On its own task: closing the page does not leave the job half done.
    let engine = ui.engine.clone();
    let removal = tokio::spawn(async move {
        for hash in hashes {
            match api::remove_torrent(&engine, hash).await {
                Err(problem) if problem != api::NOT_FOUND => return Err(problem),
                _ => {}
            }
        }
        Ok(())
    });
    match removal.await {
        Ok(Ok(())) => patches(
            views::message("Torrents removed.", false),
            Some(r#"{"_dialogOpen":false}"#),
        ),
        Ok(Err(problem)) => dialog(Err(problem)),
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

#[derive(Deserialize)]
pub(super) struct PlaybackFile {
    file: Option<u32>,
    /// Resume at this time (from the file's saved mark).
    #[serde(default)]
    start_ms: Option<u64>,
    /// Reopened from "Now streaming": keep where the file is already buffering
    /// (or its saved mark) rather than start over.
    #[serde(default)]
    reopen: bool,
}

pub(super) async fn playback(
    State(ui): State<Ui>,
    Extension(session): Extension<BrowserSession>,
    Path(ih): Path<String>,
    Query(input): Query<PlaybackFile>,
) -> Response {
    let settings = ui.settings.playback(&session.link_origin).await;
    let (origin, ttl, ask) = (settings.origin, settings.ttl_secs, settings.prebuffer.ask());
    // Only the canonical hash (never the request's spelling) reaches the page.
    let entry = match api::get_entry(&ui.engine, &ih) {
        Ok(entry) => entry,
        Err(problem) => return dialog(Err(problem)),
    };
    let hash = entry.info_hash();
    let ih = hash.as_string();
    let link = match api::playback_link(&ui.engine, ui.auth.as_ref(), &ih, input.file, ttl) {
        Ok(link) => link,
        Err(problem) => return dialog(Err(problem)),
    };
    let (start_ms, start) = match input.file {
        Some(file) if input.reopen => reopen_start(&ui, &entry, file),
        _ => {
            let start_ms = input.start_ms.filter(|&ms| ms > 0 && input.file.is_some());
            let start = input
                .file
                .map_or(0, |file| resume_start_bytes(&ui, hash, file, start_ms));
            (start_ms, start)
        }
    };
    // A media fragment: browsers and several players seek to it on open.
    let url = match start_ms {
        Some(ms) => format!("{origin}{}#t={}", link.path, ms / 1000),
        None => format!("{origin}{}", link.path),
    };
    let loopback = origin
        .parse::<axum::http::Uri>()
        .is_ok_and(|uri| matches!(uri.host(), Some("127.0.0.1" | "localhost" | "[::1]")));
    let buffering = input.file.zip(ask);
    let content = views::playback_link(&views::PlaybackDialog {
        url: &url,
        hash,
        entry: &entry,
        file: input.file,
        expires_in: link.expires_in_seconds,
        loopback,
        prebuffer: buffering.map(|_| views::PREBUFFER_STARTING),
        start_ms,
    });
    // The signals first, so the dialog's content is shown when it lands and
    // its data-init can focus a control (see `dialog`).
    let shown = [
        PatchSignals::new(DIALOG_OPEN).write_as_axum_sse_event(),
        PatchElements::new(&content).write_as_axum_sse_event(),
    ];
    let Some((file, ask)) = buffering else {
        return response(shown);
    };
    // The link shows at once; buffering progress follows when the session starts
    // (loading a stored torrent first can take a moment).
    let warm = async move {
        let html = warm(&ui, hash, file, ask, start_ms, start).await;
        PatchElements::new(&html).write_as_axum_sse_event()
    };
    stream_response(stream::iter(shown).chain(stream::once(warm)))
}

/// `GET /ui/torrents/{ih}/link[?file=N]`: a fresh playback link (the file's
/// stream, or the torrent's M3U playlist) as plain text, for the copy buttons
/// on library cards and the "Now streaming" panel. It starts no buffering.
pub(super) async fn link(
    State(ui): State<Ui>,
    Extension(session): Extension<BrowserSession>,
    Path(ih): Path<String>,
    Query(input): Query<PlaybackFile>,
) -> Response {
    let settings = ui.settings.playback(&session.link_origin).await;
    let link = api::get_entry(&ui.engine, &ih).and_then(|entry| {
        api::playback_link(
            &ui.engine,
            ui.auth.as_ref(),
            &entry.info_hash().as_string(),
            input.file,
            settings.ttl_secs,
        )
    });
    match link {
        Ok(link) => (
            [
                (header::CONTENT_TYPE, "text/plain; charset=utf-8"),
                (header::CACHE_CONTROL, "no-store"),
            ],
            format!("{}{}", settings.origin, link.path),
        )
            .into_response(),
        Err(problem) => problem.into_response(),
    }
}

/// `DELETE /ui/torrents/{ih}/prebuffer?file=N`: end the buffering session for
/// a file (the panel's Stop). What it fetched stays cached.
pub(super) async fn stop_prebuffer(
    State(ui): State<Ui>,
    Path(ih): Path<String>,
    Query(input): Query<PlaybackFile>,
) -> Response {
    let Some(file) = input.file else {
        return StatusCode::NOT_FOUND.into_response();
    };
    // A stored torrent is not loaded, so it buffers nothing.
    if let Ok(seedpipe_engine::Entry::Active(torrent)) = api::get_entry(&ui.engine, &ih) {
        torrent.cancel_prebuffer(seedpipe_types::FileIdx(file));
    }
    // The panel without the session, at once rather than at the next sample.
    let panel = views::playback(&ui.engine).await;
    patches(panel, None)
}

/// Where to buffer for a resume at `start_ms`: the byte offset noted with the
/// mark, else the time scaled by the known duration; 0 to start at the top.
fn resume_start_bytes(ui: &Ui, hash: Id20, file: u32, start_ms: Option<u64>) -> u64 {
    if start_ms.is_none() {
        return 0;
    }
    ui.engine
        .record(&hash)
        .and_then(|r| {
            let mark = r.resume_of(file)?;
            let len = r.files.get(file as usize)?.len;
            Some(match (mark.offset, mark.position_ms, mark.duration_ms) {
                (0, Some(at), Some(total)) if total > 0 => {
                    (u128::from(len) * u128::from(at) / u128::from(total)) as u64
                }
                (offset, ..) => offset,
            })
        })
        .unwrap_or(0)
}

/// Where a file reopened from "Now streaming" buffers from and the time its
/// link seeks to (`#t=`): a live buffering session keeps its own start, with
/// the resume time when that is where it started; without one, the saved
/// mark, as Resume would.
fn reopen_start(ui: &Ui, entry: &seedpipe_engine::Entry, file: u32) -> (Option<u64>, u64) {
    let hash = entry.info_hash();
    let len = entry.file(file).map_or(0, |f| f.len);
    let mark = ui
        .engine
        .record(&hash)
        .and_then(|record| record.resume_of(file));
    let mark_ms = views::stopped(mark, len).and_then(|stopped| stopped.start_ms());
    let mark_bytes = mark_ms.map(|ms| resume_start_bytes(ui, hash, file, Some(ms)));
    let session = match entry {
        seedpipe_engine::Entry::Active(torrent) => torrent
            .prebuffer_peek(seedpipe_types::FileIdx(file))
            .map(|p| p.start),
        seedpipe_engine::Entry::Stored(_) => None,
    };
    match session {
        Some(start) => (
            mark_ms.filter(|_| start > 0 && mark_bytes == Some(start)),
            start,
        ),
        None => (mark_ms, mark_bytes.unwrap_or(0)),
    }
}

/// Start (or refresh) the dialog's buffering session from byte `start` and
/// render its area. A torrent that is still loading keeps retrying; other
/// failures say why in the user's terms, never the API's request-format text.
async fn warm(
    ui: &Ui,
    hash: Id20,
    file: u32,
    ask: BufferAsk,
    start_ms: Option<u64>,
    start: u64,
) -> String {
    let started =
        api::prebuffer(&ui.engine, &hash.as_string(), &file.to_string(), start, ask).await;
    match started {
        Ok(progress) => views::prebuffer_progress(
            hash,
            file,
            Some(&progress),
            views::prebuffer_without_peers(&ui.engine, &hash, file),
        ),
        Err(problem) => match prebuffer_problem(&problem) {
            Some(message) => views::prebuffer_failed(message),
            None => views::prebuffer_retrying(hash, file, start_ms),
        },
    }
}

/// What the dialog says when buffering cannot start, or `None` when it is worth
/// retrying (the torrent is still loading or busy).
fn prebuffer_problem(problem: &Problem) -> Option<&'static str> {
    match problem.code() {
        "torrent-unavailable" => None,
        // The dialog always warms from the start, so only an empty file is out of range.
        "invalid-prebuffer-request" => Some("This file is empty."),
        "file-not-found" => Some("This file is no longer in the torrent."),
        "torrent-not-found" => Some("This torrent was removed."),
        _ => Some("Buffering could not start. The link still plays."),
    }
}

/// Progress of the dialog's buffering session, polled by the fragment itself.
pub(super) async fn prebuffer(
    State(ui): State<Ui>,
    Path(ih): Path<String>,
    Query(input): Query<PlaybackFile>,
) -> Response {
    let Some(file) = input.file else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let Ok(hash) = api::get_entry(&ui.engine, &ih).map(|entry| entry.info_hash()) else {
        return patches(views::prebuffer_failed("This torrent was removed."), None);
    };
    let progress = api::prebuffer_progress(&ui.engine, &ih, &file.to_string(), None).ok();
    let no_peers = views::prebuffer_without_peers(&ui.engine, &hash, file);
    patches(
        views::prebuffer_progress(hash, file, progress.as_ref(), no_peers),
        None,
    )
}

/// Retry starting the dialog's buffering session (the torrent was still loading).
pub(super) async fn retry_prebuffer(
    State(ui): State<Ui>,
    Path(ih): Path<String>,
    Query(input): Query<PlaybackFile>,
) -> Response {
    let Some(file) = input.file else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let Ok(hash) = api::get_entry(&ui.engine, &ih).map(|entry| entry.info_hash()) else {
        return patches(views::prebuffer_failed("This torrent was removed."), None);
    };
    // Retries come from a dialog that is buffering, so a setting since turned
    // off still finishes this session (with Auto, the default) rather than
    // leaving it half-shown.
    let ask = ui
        .settings
        .prebuffer()
        .await
        .ask()
        .unwrap_or(BufferAsk::Auto);
    let start = resume_start_bytes(&ui, hash, file, input.start_ms);
    patches(
        warm(&ui, hash, file, ask, input.start_ms, start).await,
        None,
    )
}

/// The magnet link in a dialog with the text selected, for browsers that block
/// clipboard writes (a plain-HTTP LAN address is not a secure context).
pub(super) async fn magnet(State(ui): State<Ui>, Path(ih): Path<String>) -> Response {
    dialog(
        api::get_entry(&ui.engine, &ih)
            .map(|entry| views::magnet(&entry, &api::magnet_uri(&entry))),
    )
}

/// Opens the torrent dialog and ends its loading shell (`_dialogLoading`, set
/// by the page's click handler while the request runs).
const DIALOG_OPEN: &str = r#"{"_dialogOpen":true,"_dialogLoading":false,"_copyMessage":""}"#;

fn dialog(result: Result<String, Problem>) -> Response {
    let content = result.unwrap_or_else(|problem| {
        views::dialog_content(
            "Request failed",
            &format!("<p>{}</p>", views::escape(problem.detail())),
        )
    });
    // The signals before the content: the content is hidden while the loading
    // shell shows, and its data-init focuses a control only if it is visible.
    let signal = PatchSignals::new(DIALOG_OPEN).write_as_axum_sse_event();
    response([
        signal,
        PatchElements::new(&content).write_as_axum_sse_event(),
    ])
}

pub(super) fn patches(html: String, signals: Option<&str>) -> Response {
    let patch = PatchElements::new(&html).write_as_axum_sse_event();
    let signal = signals.map(|value| PatchSignals::new(value).write_as_axum_sse_event());
    response([Some(patch), signal].into_iter().flatten())
}

fn response(events: impl IntoIterator<Item = Event, IntoIter: Send + 'static>) -> Response {
    stream_response(stream::iter(events))
}

fn stream_response(events: impl Stream<Item = Event> + Send + 'static) -> Response {
    (
        [(header::CACHE_CONTROL, "no-store")],
        Sse::new(events.map(Ok::<_, Infallible>)),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use axum::http::StatusCode;

    use super::prebuffer_problem;
    use crate::problem::Problem;

    #[test]
    fn add_problems_say_what_went_wrong() {
        use super::add_problem;
        let p = |code| Problem::new(StatusCode::BAD_REQUEST, code, "api detail");
        let codes = [
            "invalid-torrent",
            "invalid-category",
            "invalid-body",
            "torrent-unavailable",
            "metadata-timeout",
            "metadata-unavailable",
            "piece-too-large",
            "torrent-fetch-failed",
        ];
        let texts: std::collections::HashSet<_> = codes
            .iter()
            .map(|code| add_problem(&p(code), false).0)
            .collect();
        assert_eq!(texts.len(), codes.len(), "each problem has its own message");
        assert_ne!(
            add_problem(&p("invalid-torrent"), true).0,
            add_problem(&p("invalid-torrent"), false).0
        );
        assert!(add_problem(&p("invalid-torrent"), true).1);
        assert!(!add_problem(&p("metadata-timeout"), false).1);
        assert_eq!(add_problem(&p("add-failed"), false).0, "api detail");
    }

    #[test]
    fn prebuffer_problems_read_as_user_text() {
        let p = |code| {
            Problem::new(
                StatusCode::BAD_REQUEST,
                code,
                "send no body or a JSON object",
            )
        };
        assert_eq!(
            prebuffer_problem(&p("invalid-prebuffer-request")),
            Some("This file is empty.")
        );
        assert_eq!(prebuffer_problem(&p("torrent-unavailable")), None);
        for code in ["file-not-found", "torrent-not-found", "anything-else"] {
            let text = prebuffer_problem(&p(code)).unwrap();
            assert!(!text.contains("JSON"), "{code}: {text}");
        }
    }
}
