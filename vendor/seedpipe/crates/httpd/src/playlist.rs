//! Playlists of a torrent's media files (DESIGN §11: `/playlist/{ih}.m3u`), so a
//! player shows a whole series and switches episodes itself.

use std::cmp::Ordering;

use axum::{
    Extension,
    extract::{Path, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use seedpipe_engine::{Engine, Entry, Meta, StoredFile};
use seedpipe_types::FileIdx;
use seedpipe_wire::Id20;

use crate::{auth::PlaybackQuery, content_type, entry_stream_path};

/// Whether a file is something a player can open (by extension).
pub fn is_media(name: &str) -> bool {
    let t = content_type(name);
    t.starts_with("video/") || t.starts_with("audio/")
}

/// Compare names so that "S01E2" sorts before "S01E10" (digit runs by value).
pub fn natural_cmp(a: &str, b: &str) -> Ordering {
    let (mut a, mut b) = (a.as_bytes(), b.as_bytes());
    loop {
        match (a.first(), b.first()) {
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(x), Some(y)) if x.is_ascii_digit() && y.is_ascii_digit() => {
                let na = a.iter().take_while(|c| c.is_ascii_digit()).count();
                let nb = b.iter().take_while(|c| c.is_ascii_digit()).count();
                let (da, db) = (&a[..na], &b[..nb]);
                let trim = |d: &[u8]| {
                    let z = d.iter().take_while(|&&c| c == b'0').count();
                    d[z.min(d.len().saturating_sub(1))..].to_vec()
                };
                let (ta, tb) = (trim(da), trim(db));
                let ord = ta.len().cmp(&tb.len()).then_with(|| ta.cmp(&tb));
                if ord != Ordering::Equal {
                    return ord;
                }
                a = &a[na..];
                b = &b[nb..];
            }
            (Some(x), Some(y)) => {
                let ord = x.to_ascii_lowercase().cmp(&y.to_ascii_lowercase());
                if ord != Ordering::Equal {
                    return ord;
                }
                a = &a[1..];
                b = &b[1..];
            }
        }
    }
}

/// A torrent's playable files in natural order of their paths: `(index, path)`.
pub fn media_files(meta: &Meta) -> Vec<(FileIdx, String)> {
    sorted_media(meta.files.iter().map(|f| (f.path.as_slice(), f.padding)))
}

/// [`media_files`] from a stored file list (a torrent that is not loaded).
pub fn media_files_of(files: &[StoredFile]) -> Vec<(FileIdx, String)> {
    sorted_media(files.iter().map(|f| (f.path.as_slice(), f.padding)))
}

fn sorted_media<'a>(files: impl Iterator<Item = (&'a [String], bool)>) -> Vec<(FileIdx, String)> {
    let mut files: Vec<(FileIdx, String)> = files
        .enumerate()
        .filter(|(_, (path, padding))| !padding && path.last().is_some_and(|n| is_media(n)))
        .map(|(i, (path, _))| (FileIdx(i as u32), path.join("/")))
        .collect();
    files.sort_by(|a, b| natural_cmp(&a.1, &b.1));
    files
}

/// The file a player most likely wants: the largest media file, else the
/// largest file when none is media. Padding files never count.
pub fn main_file(files: &[StoredFile]) -> Option<FileIdx> {
    let largest = |media: bool| {
        files
            .iter()
            .enumerate()
            .filter(|(_, f)| !f.padding && (!media || f.path.last().is_some_and(|n| is_media(n))))
            // The first of equal sizes, so the choice is stable.
            .max_by(|(i, a), (j, b)| a.len.cmp(&b.len).then(j.cmp(i)))
            .map(|(i, _)| FileIdx(i as u32))
    };
    largest(true).or_else(|| largest(false))
}

/// An M3U8 playlist of `t`'s media files, with URLs under `base`
/// (`http://host:port`, or empty for root-relative `/stream/...` entries) and
/// `query` (e.g. `token=...`) appended to each. A video with sidecar subtitles
/// gets one as `#EXTVLCOPT:sub-file` (VLC takes one): in language `lang` (an
/// ISO 639-1 code) when there is one, else the one named like the video, else
/// the first. A stored torrent is listed without loading it.
pub fn m3u(t: &Entry, base: &str, query: Option<&str>, lang: Option<&str>) -> String {
    let files = t.files();
    let subtitles = crate::subtitles_of(&files);
    let query = query
        .filter(|q| !q.is_empty())
        .map(|q| format!("?{q}"))
        .unwrap_or_default();
    let mut out = String::from("#EXTM3U\n");
    for (f, path) in media_files_of(&files) {
        let title = path.rsplit('/').next().unwrap_or(&path);
        out.push_str(&format!(
            "#EXTINF:-1,{}\n",
            title.replace(['\r', '\n'], " ")
        ));
        let sub = subtitles
            .get(f.0 as usize)
            .and_then(|subs| crate::preferred_subtitle(subs, lang));
        if let Some(sub) = sub {
            out.push_str(&format!(
                "#EXTVLCOPT:sub-file={base}{}{query}\n",
                crate::subtitle_path(t, sub)
            ));
        }
        out.push_str(base);
        out.push_str(&entry_stream_path(t, f));
        out.push_str(&query);
        out.push('\n');
    }
    out
}

/// The scheme a connection was accepted with, set per connection by the server.
#[derive(Clone, Copy)]
pub(crate) struct Scheme(pub &'static str);

/// Where clients reach this server, for absolute links (CDX-12): a fixed
/// public origin, and whether a reverse proxy's `X-Forwarded-*` headers are
/// believed. Without it, links use the request's Host and forwarded headers
/// are ignored. Mounted with [`crate::with_public_origin`].
#[derive(Clone, Debug, Default)]
pub struct PublicOrigin {
    /// `scheme://host[:port]` for every absolute link, whatever the request
    /// named.
    pub origin: Option<String>,
    /// Believe `X-Forwarded-Host`, `X-Forwarded-Proto` and `Forwarded`: only
    /// behind a proxy that sets them and strips clients' own.
    pub trust_proxy: bool,
}

impl PublicOrigin {
    /// The host name of the public origin, without its port.
    pub fn host(&self) -> Option<String> {
        let origin = url::Url::parse(self.origin.as_deref()?).ok()?;
        origin.host_str().map(str::to_owned)
    }
}

/// `scheme://host` for links in a response to a request with `headers`, or
/// empty when there is no usable host (then links stay root-relative). Many
/// players (Android, set-top boxes) do not resolve relative playlist entries
/// against the playlist's URL, so absolute links are preferred.
pub(crate) fn origin(
    headers: &HeaderMap,
    scheme: Option<Scheme>,
    public: Option<&PublicOrigin>,
) -> String {
    if let Some(origin) = public.and_then(|p| p.origin.clone()) {
        return origin;
    }
    let valid = |h: &&str| {
        !h.is_empty()
            && h.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b".-:[]_".contains(&b))
    };
    let text = |name| {
        headers
            .get(name)
            .and_then(|h: &HeaderValue| h.to_str().ok())
    };
    let trusted = public.is_some_and(|p| p.trust_proxy);
    let forwarded = text(header::FORWARDED.as_str()).filter(|_| trusted);
    let forwarded_host = text("x-forwarded-host")
        .filter(|_| trusted)
        .and_then(|h| h.split(',').next())
        .map(str::trim)
        .or_else(|| forwarded.and_then(|f| forwarded_param(f, "host")));
    let proxied = trusted
        && (forwarded_host.is_some()
            || headers.contains_key("x-forwarded-proto")
            || headers.contains_key(header::FORWARDED));
    // Behind a proxy, Host is often the upstream address (nginx's default), which
    // players cannot reach: use the forwarded host, or stay relative without one.
    let host = if proxied {
        forwarded_host
    } else {
        text(header::HOST.as_str())
    };
    let Some(host) = host.filter(valid) else {
        return String::new();
    };
    let forwarded_proto = text("x-forwarded-proto")
        .filter(|_| trusted)
        .or_else(|| forwarded.and_then(|f| forwarded_param(f, "proto")));
    let scheme = match forwarded_proto {
        Some(p) if p.eq_ignore_ascii_case("https") => "https",
        Some(p) if p.eq_ignore_ascii_case("http") => "http",
        _ => scheme.map_or("http", |s| s.0),
    };
    format!("{scheme}://{host}")
}

/// The `name` parameter (`host`, `proto`) of the first element of an RFC 7239
/// `Forwarded` header, unquoted: the hop nearest the client, as the proxy that
/// set it saw it.
fn forwarded_param<'a>(value: &'a str, name: &str) -> Option<&'a str> {
    value
        .split(',')
        .next()?
        .split(';')
        .filter_map(|pair| pair.split_once('='))
        .find(|(key, _)| key.trim().eq_ignore_ascii_case(name))
        .map(|(_, v)| v.trim().trim_matches('"'))
        .filter(|v| !v.is_empty())
}

/// The primary language of the first `Accept-Language` range (`en-US,en;q=0.9`
/// gives `en`), in lower case; `None` without one or for `*`.
fn accept_language(headers: &HeaderMap) -> Option<String> {
    let first = headers
        .get(header::ACCEPT_LANGUAGE)?
        .to_str()
        .ok()?
        .split(',')
        .next()?;
    let primary = first.split([';', '-', '_']).next()?.trim();
    (!primary.is_empty() && primary.len() <= 8 && primary.bytes().all(|b| b.is_ascii_alphabetic()))
        .then(|| primary.to_ascii_lowercase())
}

/// `GET /playlist/{ih}.m3u`: entries are absolute URLs on the host the request
/// named, relative (`/stream/...`) when it named none.
pub(crate) async fn playlist(
    State(engine): State<Engine>,
    Path(name): Path<String>,
    credential: Option<Extension<PlaybackQuery>>,
    scheme: Option<Extension<Scheme>>,
    public: Option<Extension<PublicOrigin>>,
    headers: HeaderMap,
) -> Response {
    let ih = name
        .strip_suffix(".m3u")
        .or(name.strip_suffix(".m3u8"))
        .unwrap_or(&name);
    let Some(t) = ih.parse::<Id20>().ok().and_then(|ih| engine.entry(&ih)) else {
        return (StatusCode::NOT_FOUND, "no such torrent\n").into_response();
    };
    let base = origin(
        &headers,
        scheme.map(|Extension(s)| s),
        public.as_ref().map(|Extension(p)| p),
    );
    let body = m3u(
        &t,
        &base,
        credential.as_ref().map(|query| query.0.0.as_str()),
        accept_language(&headers).as_deref(),
    );
    (
        [
            (header::CONTENT_TYPE, "audio/x-mpegurl; charset=utf-8"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        body,
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn natural_order() {
        let mut v = vec![
            "Show S01E10.mkv",
            "Show S01E2.mkv",
            "Show S01E01.mkv",
            "show s01e03.mkv",
            "Show S02E01.mkv",
        ];
        v.sort_by(|a, b| natural_cmp(a, b));
        assert_eq!(
            v,
            [
                "Show S01E01.mkv",
                "Show S01E2.mkv",
                "show s01e03.mkv",
                "Show S01E10.mkv",
                "Show S02E01.mkv"
            ]
        );
        assert_eq!(natural_cmp("a007", "a7"), Ordering::Equal);
        assert_eq!(natural_cmp("a9", "a10"), Ordering::Less);
    }

    #[test]
    fn playlist_origin() {
        let mut h = HeaderMap::new();
        assert_eq!(origin(&h, Some(Scheme("https")), None), "");
        h.insert(header::HOST, HeaderValue::from_static("tv.lan:7373"));
        assert_eq!(origin(&h, None, None), "http://tv.lan:7373");
        assert_eq!(
            origin(&h, Some(Scheme("https")), None),
            "https://tv.lan:7373"
        );
        h.insert(header::HOST, HeaderValue::from_static("[::1]:80"));
        assert_eq!(origin(&h, None, None), "http://[::1]:80");
        h.insert(header::HOST, HeaderValue::from_static("a.lan/x"));
        assert_eq!(origin(&h, None, None), "");
        // Behind a trusted proxy: the forwarded host, or relative entries without one.
        let trusted = PublicOrigin {
            origin: None,
            trust_proxy: true,
        };
        h.insert(header::HOST, HeaderValue::from_static("127.0.0.1:7373"));
        h.insert("x-forwarded-proto", HeaderValue::from_static("https"));
        assert_eq!(origin(&h, Some(Scheme("http")), Some(&trusted)), "");
        h.insert(
            "x-forwarded-host",
            HeaderValue::from_static("media.example, inner"),
        );
        assert_eq!(
            origin(&h, Some(Scheme("http")), Some(&trusted)),
            "https://media.example"
        );
        // Untrusted, the forwarded headers are ignored: the Host and the
        // connection's own scheme.
        let untrusted = PublicOrigin::default();
        for public in [None, Some(&untrusted)] {
            assert_eq!(
                origin(&h, Some(Scheme("http")), public),
                "http://127.0.0.1:7373"
            );
        }
        // RFC 7239 Forwarded, when the proxy sends no X-Forwarded-*.
        let mut standard = HeaderMap::new();
        standard.insert(header::HOST, HeaderValue::from_static("127.0.0.1:7373"));
        standard.insert(
            header::FORWARDED,
            HeaderValue::from_static(
                r#"for=10.0.0.2;Host="media.example:8443";proto=HTTPS, host=inner"#,
            ),
        );
        assert_eq!(
            origin(&standard, Some(Scheme("http")), Some(&trusted)),
            "https://media.example:8443"
        );
        assert_eq!(
            origin(&standard, Some(Scheme("http")), None),
            "http://127.0.0.1:7373"
        );
        standard.insert(header::FORWARDED, HeaderValue::from_static("for=10.0.0.2"));
        assert_eq!(origin(&standard, Some(Scheme("http")), Some(&trusted)), "");
        // A public origin wins over everything the request says.
        let fixed = PublicOrigin {
            origin: Some("https://tv.example:8443".into()),
            trust_proxy: true,
        };
        assert_eq!(origin(&h, None, Some(&fixed)), "https://tv.example:8443");
    }

    #[test]
    fn main_file_prefers_the_largest_media_file() {
        let file = |name: &str, len, padding| StoredFile {
            path: vec!["pack".into(), name.into()],
            len,
            padding,
        };
        let files = [
            file("sample.mkv", 10, false),
            file("extras.iso", 900, false),
            file(".pad", 2000, true),
            file("Movie.mkv", 500, false),
            file("Movie.cut.mkv", 500, false),
        ];
        assert_eq!(main_file(&files), Some(FileIdx(3)));
        let files = [
            file("a.txt", 5, false),
            file(".pad", 50, true),
            file("b.nfo", 9, false),
        ];
        assert_eq!(main_file(&files), Some(FileIdx(2)));
        assert_eq!(main_file(&[file(".pad", 1, true)]), None);
    }

    #[test]
    fn media_detection() {
        for name in [
            "a.wmv", "a.VOB", "a.mts", "a.m4b", "a.aac", "a.ogv", "a.flv", "a.wma", "a.3gp",
        ] {
            assert!(is_media(name), "{name}");
        }
        assert!(!is_media("subs.ass"));
        assert!(is_media("Ep 1.mkv"));
        assert!(is_media("track.FLAC"));
        assert!(!is_media("sample.txt"));
        assert!(!is_media("cover.jpg"));
        assert!(!is_media("subs.srt"));
    }
}
