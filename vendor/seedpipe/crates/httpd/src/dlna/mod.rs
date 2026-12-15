//! A read-only DLNA / UPnP AV MediaServer (the `dlna` feature, off at run
//! time until `serve --dlna`), so a smart TV (Samsung, LG, Sony), Kodi or VLC
//! can browse the library and play it with nothing installed.
//!
//! - [`start_ssdp`] answers discovery on UDP 1900 ([`ssdp`]).
//! - [`with_dlna`] adds the device and service descriptions, the
//!   ContentDirectory and ConnectionManager controls and the media URLs under
//!   `/dlna/` to the plain-HTTP listener.
//!
//! The ContentDirectory tree is: the root (`0`) holds "Continue watching"
//! (`c`, while anything is in progress) and then one folder per torrent
//! (`t/{ih}`), newest first; a torrent's folder holds its media files
//! (`f/{ih}/{file}`) in the natural order of their paths, so episodes come in
//! order; "Continue watching" holds the files in progress (`r/{ih}/{file}`),
//! most recent first. An SRT subtitle named like a video is offered with it
//! (a second `res` and Samsung's `CaptionInfoEx`, and `CaptionInfo.sec` on
//! the stream).
//!
//! DLNA has no authentication, so this surface is read-only (nothing can be
//! added, removed or changed through it), answers only LAN and link-local
//! peers ([`lan_peer`]; never loopback or this host's advertised address,
//! from which a local proxy or tunnel can front for anyone) and only requests whose `Host` is the address SSDP
//! advertises (a DNS-rebinding page can present only a name), and its media
//! URLs carry a signature under a DLNA-only key rather than the management
//! token or the playback key: a URL names one file and expires within two
//! days. Turning it on shows the library, and what is in progress, to every
//! device on the LAN (SECURITY.md).

mod ssdp;
mod xml;

use std::{
    cell::OnceCell,
    collections::HashMap,
    net::{IpAddr, SocketAddr, SocketAddrV4},
    str::FromStr,
    sync::{Arc, PoisonError, RwLock},
};

use axum::{
    Router,
    extract::{ConnectInfo, Request, State},
    http::{HeaderMap, HeaderValue, Method, StatusCode, header},
    response::{IntoResponse, Response},
    routing::any,
};
use ring::hmac;
use seedpipe_engine::{Engine, Entry, ResumeItem, StoredFile};
use seedpipe_wire::Id20;

pub use ssdp::{Ssdp, start_ssdp};
use xml::Node;

use crate::{Subtitle, content_type, is_media, media_files_of, percent_encode, subtitles_of};

/// Most "Continue watching" entries listed.
const CONTINUE_LIMIT: usize = 20;
/// Media URLs are signed to expire at the end of the day after next (UTC):
/// valid for one to two days, and the same all day, so a TV that compares
/// URLs sees the same item.
const DAY: u64 = 86_400;
/// SOAP requests are a few hundred bytes.
const MAX_REQUEST: usize = 16 << 10;
/// Most tags (`<`) a SOAP request may have: a Browse has about twenty.
const MAX_TAGS: usize = 128;
/// Most objects one Browse returns, whatever the TV asks for (0 is "all"):
/// TVs page through larger folders.
const PAGE: usize = 200;
/// Browses read the library on blocking threads, at most this many at once.
const BROWSING: usize = 2;

/// The DLNA server's identity and its media signing key.
pub struct DlnaServer {
    /// The friendly name TVs show.
    name: String,
    uuid: String,
    key: hmac::Key,
    /// Where SSDP advertises it, while it has an address.
    advertised: RwLock<Option<SocketAddrV4>>,
}

impl DlnaServer {
    /// A server TVs list as `friendly_name`. With `secret` (a stored random
    /// value) its UUID and signing key survive restarts, so a TV keeps one
    /// entry for it and its links keep working; without one the UUID comes
    /// from the name and the key is random. `None` when the system has no
    /// randomness to make a key from.
    pub fn new(friendly_name: &str, secret: Option<&[u8]>) -> Option<Self> {
        let (seed, key) = match secret {
            Some(secret) => {
                let root = hmac::Key::new(hmac::HMAC_SHA256, secret);
                let key = hmac::sign(&root, b"seedpipe dlna key v1");
                let seed = hmac::sign(&root, b"seedpipe dlna uuid v1");
                (
                    seed.as_ref().to_vec(),
                    hmac::Key::new(hmac::HMAC_SHA256, key.as_ref()),
                )
            }
            None => {
                let seed = ring::digest::digest(
                    &ring::digest::SHA256,
                    format!("seedpipe dlna uuid\0{friendly_name}").as_bytes(),
                );
                let key = crate::random_secret()?;
                (
                    seed.as_ref().to_vec(),
                    hmac::Key::new(hmac::HMAC_SHA256, &key),
                )
            }
        };
        Some(Self {
            name: friendly_name.to_owned(),
            uuid: uuid(&seed),
            key,
            advertised: RwLock::new(None),
        })
    }

    /// Set the address SSDP advertises (`None`: none, the routes refuse
    /// everything). Only requests with this `Host` are answered, and media
    /// URLs are built on it. [`start_ssdp`] keeps it current.
    #[doc(hidden)]
    pub fn advertise(&self, at: Option<SocketAddrV4>) {
        *self
            .advertised
            .write()
            .unwrap_or_else(PoisonError::into_inner) = at;
    }

    /// The address SSDP advertises, if any.
    pub fn advertised(&self) -> Option<SocketAddrV4> {
        *self
            .advertised
            .read()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// The device's UUID (without `uuid:`).
    pub fn uuid(&self) -> &str {
        &self.uuid
    }

    fn signed(hash: Id20, file: u32, expires: u64) -> String {
        format!("seedpipe-dlna-v1\n{}\n{file}\n{expires}", hash.as_string())
    }

    /// The credential segment of a media URL for `file` of `hash`.
    fn credential(&self, hash: Id20, file: u32, expires: u64) -> String {
        let tag = hmac::sign(&self.key, Self::signed(hash, file, expires).as_bytes());
        format!("{expires}.{}", hex::encode(tag.as_ref()))
    }

    fn verify(&self, hash: Id20, file: u32, credential: &str, now: u64) -> bool {
        let Some((expires, tag)) = credential.split_once('.') else {
            return false;
        };
        let Ok(expires) = expires.parse::<u64>() else {
            return false;
        };
        let mut signature = [0u8; 32];
        expires > now
            && hex::decode_to_slice(tag, &mut signature).is_ok()
            && hmac::verify(
                &self.key,
                Self::signed(hash, file, expires).as_bytes(),
                &signature,
            )
            .is_ok()
    }
}

/// A UUID (RFC 9562 layout, version 5 bits) from the first 16 bytes of `seed`.
fn uuid(seed: &[u8]) -> String {
    let mut b = [0u8; 16];
    b.copy_from_slice(&seed[..16]);
    b[6] = (b[6] & 0x0f) | 0x50;
    b[8] = (b[8] & 0x3f) | 0x80;
    let hex = hex::encode(b);
    format!(
        "{}-{}-{}-{}-{}",
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..]
    )
}

/// Whether `ip` is on a LAN or the link: private IPv4 (RFC 1918), IPv4 and
/// IPv6 link-local, and IPv6 unique local addresses. Not loopback: a reverse
/// proxy or tunnel on this host connects from there on behalf of anyone.
pub(crate) fn lan_peer(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(v4) => v4.is_private() || v4.is_link_local(),
        IpAddr::V6(v6) => {
            let first = v6.segments()[0];
            first & 0xfe00 == 0xfc00 || first & 0xffc0 == 0xfe80
        }
    }
}

#[derive(Clone)]
struct Ctx {
    engine: Engine,
    server: Arc<DlnaServer>,
    browsing: Arc<tokio::sync::Semaphore>,
}

/// Add the DLNA routes (`/dlna/...`) to `router`. Merge it last, after any
/// CORS layer: no web page should read these answers.
pub fn with_dlna(router: Router, engine: Engine, server: Arc<DlnaServer>) -> Router {
    router.merge(routes(Ctx {
        engine,
        server,
        browsing: Arc::new(tokio::sync::Semaphore::new(BROWSING)),
    }))
}

/// One route and one handler for the whole surface, dispatched by hand: each
/// axum route and extractor set is its own generic code, and this keeps the
/// feature small.
fn routes(ctx: Ctx) -> Router {
    Router::new()
        .route("/dlna/{*path}", any(dispatch))
        .with_state(ctx)
}

async fn dispatch(State(ctx): State<Ctx>, request: Request) -> Response {
    let (parts, body) = request.into_parts();
    // Refuse peers off the LAN (and loopback), and any `Host` but the address
    // SSDP advertises: TVs use the `LOCATION` URL, and a page that rebound
    // its own name to this server can present only that name.
    let peer = parts
        .extensions
        .get::<ConnectInfo<SocketAddr>>()
        .map(|info| info.0.ip());
    let at = ctx.server.advertised();
    let host_ok = at.is_some_and(|at| {
        parts
            .headers
            .get(header::HOST)
            .and_then(|host| host.to_str().ok())
            .is_some_and(|host| advertised_host(host, at))
    });
    // Nor this host's own advertised address: a proxy or tunnel here that
    // targets the LAN address rather than loopback connects from it.
    let peer_ok = at.is_some_and(|at| {
        peer.is_some_and(|peer| lan_peer(peer) && peer.to_canonical() != IpAddr::V4(*at.ip()))
    });
    let (Some(at), true, true) = (at, peer_ok, host_ok) else {
        return StatusCode::FORBIDDEN.into_response();
    };
    let base = format!("http://{at}");
    let path = parts.uri.path().strip_prefix("/dlna/").unwrap_or_default();
    let (get, post) = (
        matches!(parts.method, Method::GET | Method::HEAD),
        parts.method == Method::POST,
    );
    match path {
        "device.xml" if get => xml_response(xml::device(&ctx.server.name, &ctx.server.uuid)),
        "cds.xml" if get => xml_response(xml::cds_scpd()),
        "cms.xml" if get => xml_response(xml::cms_scpd()),
        "cds/control" | "cms/control" if post => {
            let Ok(body) = axum::body::to_bytes(body, MAX_REQUEST).await else {
                return StatusCode::PAYLOAD_TOO_LARGE.into_response();
            };
            if body.iter().filter(|&&b| b == b'<').count() > MAX_TAGS {
                fault(402, "Invalid Args")
            } else if path == "cds/control" {
                cds_control(&ctx, &parts.headers, &body, base).await
            } else {
                cms_control(&parts.headers)
            }
        }
        "cds/event" | "cms/event" => subscribe(&ctx, &parts.method),
        _ => match path.strip_prefix("media/") {
            Some(media_path) if get => {
                media(&ctx, media_path, &parts.method, &parts.headers, &base).await
            }
            _ => StatusCode::NOT_FOUND.into_response(),
        },
    }
}

fn xml_response(body: String) -> Response {
    (
        [
            (header::CONTENT_TYPE, "text/xml; charset=\"utf-8\""),
            (header::CACHE_CONTROL, "no-store"),
        ],
        body,
    )
        .into_response()
}

fn soap(status: StatusCode, body: String) -> Response {
    let mut response = xml_response(body);
    *response.status_mut() = status;
    response
        .headers_mut()
        .insert("ext", HeaderValue::from_static(""));
    response
}

fn fault(code: u16, description: &str) -> Response {
    soap(
        StatusCode::INTERNAL_SERVER_ERROR,
        xml::soap_fault(code, description),
    )
}

/// Event subscriptions: accepted so TVs that insist can carry on, but no
/// events are sent (the library is re-read on every Browse).
fn subscribe(ctx: &Ctx, method: &Method) -> Response {
    match method.as_str() {
        "SUBSCRIBE" => (
            [
                ("sid", format!("uuid:{}", ctx.server.uuid)),
                ("timeout", "Second-1800".to_owned()),
            ],
            "",
        )
            .into_response(),
        "UNSUBSCRIBE" => StatusCode::OK.into_response(),
        _ => StatusCode::METHOD_NOT_ALLOWED.into_response(),
    }
}

fn action(headers: &HeaderMap) -> &str {
    headers
        .get("soapaction")
        .and_then(|v| v.to_str().ok())
        .map(xml::soap_action)
        .unwrap_or_default()
}

/// Whether a `Host` header names `at`: `ip:port`, or the bare IP on port 80.
fn advertised_host(host: &str, at: SocketAddrV4) -> bool {
    match host.parse::<SocketAddr>() {
        Ok(addr) => addr == SocketAddr::V4(at),
        Err(_) => at.port() == 80 && host.parse() == Ok(*at.ip()),
    }
}

/// When the media URLs signed now expire (Unix seconds).
fn expires_now() -> u64 {
    let now = crate::auth::unix_seconds().unwrap_or_default();
    (now / DAY + 2) * DAY
}

fn cms_control(headers: &HeaderMap) -> Response {
    let ok = |action: &str, args: &[(&str, &str)]| {
        soap(StatusCode::OK, xml::soap_ok(xml::CMS, action, args))
    };
    match action(headers) {
        "GetProtocolInfo" => ok(
            "GetProtocolInfo",
            &[("Source", &xml::source_protocols()), ("Sink", "")],
        ),
        "GetCurrentConnectionIDs" => ok("GetCurrentConnectionIDs", &[("ConnectionIDs", "0")]),
        "GetCurrentConnectionInfo" => ok(
            "GetCurrentConnectionInfo",
            &[
                ("RcsID", "-1"),
                ("AVTransportID", "-1"),
                ("ProtocolInfo", ""),
                ("PeerConnectionManager", ""),
                ("PeerConnectionID", "-1"),
                ("Direction", "Output"),
                ("Status", "OK"),
            ],
        ),
        _ => fault(401, "Invalid Action"),
    }
}

async fn cds_control(ctx: &Ctx, headers: &HeaderMap, body: &[u8], base: String) -> Response {
    let ok = |action: &str, args: &[(&str, &str)]| {
        soap(StatusCode::OK, xml::soap_ok(xml::CDS, action, args))
    };
    match action(headers) {
        "Browse" => {
            let Ok(body) = std::str::from_utf8(body) else {
                return fault(402, "Invalid Args");
            };
            // Off the async workers, a few at a time: a library read is
            // bounded by the page size, but large torrents take a while.
            let Ok(permit) = ctx.browsing.clone().acquire_owned().await else {
                return fault(501, "Action Failed");
            };
            let (engine, server, body) = (ctx.engine.clone(), ctx.server.clone(), body.to_owned());
            let samsung = samsung(headers);
            let read = tokio::task::spawn_blocking(move || {
                let _permit = permit;
                let library = Library {
                    engine: &engine,
                    server: &server,
                    base: &base,
                    expires: expires_now(),
                    samsung,
                };
                browse(&library, &body)
            });
            match read.await {
                Ok(Ok(body)) => soap(StatusCode::OK, body),
                Ok(Err(response)) => response,
                Err(_) => fault(501, "Action Failed"),
            }
        }
        "GetSystemUpdateID" => ok(
            "GetSystemUpdateID",
            &[("Id", &update_id(&ctx.engine, expires_now()).to_string())],
        ),
        "GetSearchCapabilities" => ok("GetSearchCapabilities", &[("SearchCaps", "")]),
        "GetSortCapabilities" => ok("GetSortCapabilities", &[("SortCaps", "")]),
        "X_GetFeatureList" => ok(
            "X_GetFeatureList",
            &[("FeatureList", &xml::escape(xml::FEATURE_LIST))],
        ),
        _ => fault(401, "Invalid Action"),
    }
}

/// A number that changes when the library does (torrents added or removed,
/// something newly in progress) and when media URLs are signed anew (each
/// day), so TVs re-read cached folders and never keep an expired link.
fn update_id(engine: &Engine, expires: u64) -> u32 {
    let torrents = engine.summaries();
    let mut id = torrents.len() as u32;
    for summary in &torrents {
        let hash = summary.info_hash.0;
        id = id.wrapping_add(u32::from_be_bytes([hash[0], hash[1], hash[2], hash[3]]));
    }
    let latest = engine
        .continue_watching(1)
        .first()
        .map_or(0, |item| item.mark.at as u32);
    id.wrapping_add(latest).wrapping_add((expires / DAY) as u32)
}

/// An object of the ContentDirectory tree, by its ID.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Object {
    Root,
    Continue,
    Torrent(Id20),
    File(Id20, u32),
    /// A file in progress, as listed under "Continue watching".
    Resumed(Id20, u32),
}

impl Object {
    fn parse(id: &str) -> Option<Self> {
        match id {
            "0" => return Some(Self::Root),
            "c" => return Some(Self::Continue),
            _ => {}
        }
        let (kind, rest) = id.split_once('/')?;
        if kind == "t" {
            return Some(Self::Torrent(Id20::from_str(rest).ok()?));
        }
        let (hash, file) = rest.split_once('/')?;
        let (hash, file) = (Id20::from_str(hash).ok()?, file.parse().ok()?);
        match kind {
            "f" => Some(Self::File(hash, file)),
            "r" => Some(Self::Resumed(hash, file)),
            _ => None,
        }
    }

    fn id(self) -> String {
        match self {
            Self::Root => "0".to_owned(),
            Self::Continue => "c".to_owned(),
            Self::Torrent(ih) => format!("t/{}", ih.as_string()),
            Self::File(ih, file) => format!("f/{}/{file}", ih.as_string()),
            Self::Resumed(ih, file) => format!("r/{}/{file}", ih.as_string()),
        }
    }

    fn parent(self) -> String {
        match self {
            Self::Root => "-1".to_owned(),
            Self::Continue | Self::Torrent(_) => "0".to_owned(),
            Self::File(ih, _) => Self::Torrent(ih).id(),
            Self::Resumed(..) => "c".to_owned(),
        }
    }
}

// The error is the reply itself.
#[allow(clippy::result_large_err)]
fn browse(library: &Library<'_>, body: &str) -> Result<String, Response> {
    let invalid = || fault(402, "Invalid Args");
    let id = xml::arg(body, "ObjectID").ok_or_else(invalid)?;
    let flag = xml::arg(body, "BrowseFlag").ok_or_else(invalid)?;
    let number = |name| {
        xml::arg(body, name)
            .filter(|value| !value.is_empty())
            .map_or(Ok(0), |value| value.parse::<usize>())
            .map_err(|_| invalid())
    };
    let (start, count) = (number("StartingIndex")?, number("RequestedCount")?);
    let count = if count == 0 { PAGE } else { count.min(PAGE) };
    let no_object = || fault(701, "No such object");
    let object = Object::parse(&id).ok_or_else(no_object)?;
    let mut cache = Torrents::default();
    let (nodes, total) = match flag.as_str() {
        "BrowseMetadata" => {
            let node = library.node(object, &mut cache).ok_or_else(no_object)?;
            (vec![node], 1)
        }
        "BrowseDirectChildren" => {
            let children = library.children(object).ok_or_else(no_object)?;
            let total = children.len();
            let nodes = children
                .into_iter()
                .skip(start)
                .take(count)
                .filter_map(|child| library.node(child, &mut cache))
                .collect();
            (nodes, total)
        }
        _ => return Err(invalid()),
    };
    let result = xml::escape(&xml::didl(&nodes));
    Ok(xml::soap_ok(
        xml::CDS,
        "Browse",
        &[
            ("Result", &result),
            ("NumberReturned", &nodes.len().to_string()),
            ("TotalMatches", &total.to_string()),
            (
                "UpdateID",
                &update_id(library.engine, library.expires).to_string(),
            ),
        ],
    ))
}

/// A torrent's file list, read once per Browse, and its subtitles, found
/// when an item needs them.
struct Torrent {
    entry: Entry,
    files: Vec<StoredFile>,
    subtitles: OnceCell<Vec<Vec<Subtitle>>>,
}

impl Torrent {
    fn new(entry: Entry) -> Self {
        let files = entry.files();
        Self {
            entry,
            files,
            subtitles: OnceCell::new(),
        }
    }

    fn subtitles(&self) -> &[Vec<Subtitle>] {
        self.subtitles.get_or_init(|| subtitles_of(&self.files))
    }
}

#[derive(Default)]
struct Torrents(HashMap<Id20, Option<Torrent>>);

impl Torrents {
    fn get(&mut self, engine: &Engine, hash: Id20) -> Option<&Torrent> {
        self.0
            .entry(hash)
            .or_insert_with(|| engine.entry(&hash).map(Torrent::new))
            .as_ref()
    }
}

/// What a Browse reads from: the engine, and how to build media URLs.
struct Library<'a> {
    engine: &'a Engine,
    server: &'a DlnaServer,
    /// `http://host:port`.
    base: &'a str,
    /// When the media URLs it signs expire (Unix seconds).
    expires: u64,
    /// The TV is a Samsung, which plays Matroska listed as `video/x-mkv`.
    samsung: bool,
}

impl Library<'_> {
    fn children(&self, of: Object) -> Option<Vec<Object>> {
        match of {
            Object::Root => {
                // Names and times only: no file lists.
                let mut torrents = self.engine.summaries();
                torrents.sort_by(|a, b| {
                    b.added_at
                        .cmp(&a.added_at)
                        .then_with(|| crate::natural_cmp(&a.name, &b.name))
                });
                let resuming = !self.resuming().is_empty();
                Some(
                    resuming
                        .then_some(Object::Continue)
                        .into_iter()
                        .chain(torrents.iter().map(|t| Object::Torrent(t.info_hash)))
                        .collect(),
                )
            }
            Object::Continue => Some(
                self.resuming()
                    .into_iter()
                    .map(|item| Object::Resumed(item.info_hash, item.file))
                    .collect(),
            ),
            Object::Torrent(hash) => {
                let entry = self.engine.entry(&hash)?;
                Some(
                    media_files_of(&entry.files())
                        .into_iter()
                        .map(|(file, _)| Object::File(hash, file.0))
                        .collect(),
                )
            }
            // Items have no children.
            Object::File(..) | Object::Resumed(..) => {
                self.node(of, &mut Torrents::default()).map(|_| Vec::new())
            }
        }
    }

    /// The media files in progress, most recent first.
    fn resuming(&self) -> Vec<ResumeItem> {
        let mut items = self.engine.continue_watching(CONTINUE_LIMIT);
        items.retain(|item| item.path.last().is_some_and(|name| is_media(name)));
        items
    }

    fn node(&self, object: Object, cache: &mut Torrents) -> Option<Node> {
        let container = |title: String, children: usize| Node::Container {
            id: object.id(),
            parent: object.parent(),
            title,
            children,
        };
        match object {
            Object::Root => Some(container(
                "seedpipe".to_owned(),
                self.children(object)?.len(),
            )),
            Object::Continue => Some(container(
                "Continue watching".to_owned(),
                self.resuming().len(),
            )),
            // Counted without copying the torrent's file list.
            Object::Torrent(hash) => {
                let (title, media) = self.engine.file_summary(&hash, is_media)?;
                Some(container(title, media))
            }
            Object::File(hash, file) | Object::Resumed(hash, file) => {
                let torrent = cache.get(self.engine, hash)?;
                self.item(object, hash, file, torrent)
            }
        }
    }

    fn item(&self, object: Object, hash: Id20, file: u32, torrent: &Torrent) -> Option<Node> {
        let stored = torrent.files.get(file as usize).filter(|f| !f.padding)?;
        let name = stored.path.last()?;
        if !is_media(name) {
            return None;
        }
        let mime = matroska(content_type(name), self.samsung);
        let stem = name
            .rsplit_once('.')
            .map_or(name.as_str(), |(stem, _)| stem);
        let title = match object {
            Object::Resumed(..) if torrent.entry.file_count() > 1 => {
                format!("{} · {stem}", title_of(&torrent.entry))
            }
            Object::Resumed(..) => title_of(&torrent.entry),
            _ => stem.to_owned(),
        };
        let subtitle = srt_of(torrent, file).map(|sub| self.url(hash, sub, &torrent.files));
        Some(Node::Item {
            id: object.id(),
            parent: object.parent(),
            title,
            class: if mime.starts_with("audio/") {
                "object.item.audioItem.musicTrack"
            } else {
                "object.item.videoItem"
            },
            mime,
            size: stored.len,
            url: self.url(hash, file, &torrent.files),
            subtitle,
        })
    }

    fn url(&self, hash: Id20, file: u32, files: &[StoredFile]) -> String {
        let name = files
            .get(file as usize)
            .and_then(|f| f.path.last())
            .map(String::as_str)
            .unwrap_or_default();
        media_url(
            self.base,
            &self.server.credential(hash, file, self.expires),
            hash,
            file,
            name,
        )
    }
}

fn media_url(base: &str, credential: &str, hash: Id20, file: u32, name: &str) -> String {
    format!(
        "{base}/dlna/media/{credential}/{}/{file}/{}",
        hash.as_string(),
        percent_encode(name)
    )
}

/// The torrent's title as the user named it, else its own name.
fn title_of(entry: &Entry) -> String {
    entry
        .details()
        .title
        .unwrap_or_else(|| entry.name().to_owned())
}

/// The SRT subtitle TVs get for video `file`: the one named like it, else
/// the first (Samsung reads SRT only).
fn srt_of(torrent: &Torrent, file: u32) -> Option<u32> {
    let subs = torrent.subtitles().get(file as usize)?;
    subs.iter()
        .find(|sub| sub.format == "srt")
        .map(|sub| sub.file)
}

/// `GET`/`HEAD /dlna/media/{credential}/{ih}/{file}/{name}`: `path` is what
/// follows `media/`.
async fn media(
    ctx: &Ctx,
    path: &str,
    method: &Method,
    headers: &HeaderMap,
    base: &str,
) -> Response {
    let mut segments = path.splitn(4, '/');
    let (Some(credential), Some(ih), Some(file), Some(_name)) = (
        segments.next(),
        segments.next(),
        segments.next(),
        segments.next(),
    ) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let (Ok(hash), Ok(index)) = (Id20::from_str(ih), file.parse::<u32>()) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let now = crate::auth::unix_seconds().unwrap_or(u64::MAX);
    if !ctx.server.verify(hash, index, credential, now) {
        return StatusCode::FORBIDDEN.into_response();
    }
    // Samsung asks for the subtitle with `getcaptionInfo.sec: 1`.
    let caption = headers
        .get("getcaptioninfo.sec")
        .is_some_and(|v| v.as_bytes() == b"1")
        .then(|| caption_url(ctx, base, hash, index, credential))
        .flatten();
    let mut response = crate::serve_stream(ctx.engine.clone(), ih, file, method, headers).await;
    if response.status().is_success() {
        dlna_headers(&mut response, headers, caption);
    }
    response
}

/// The URL of video `file`'s SRT subtitle, signed to expire with the video's
/// own URL (`credential`).
fn caption_url(ctx: &Ctx, base: &str, hash: Id20, file: u32, credential: &str) -> Option<String> {
    let expires = credential.split_once('.')?.0.parse().ok()?;
    let torrent = Torrent::new(ctx.engine.entry(&hash)?);
    let sub = srt_of(&torrent, file)?;
    let name = torrent.files.get(sub as usize)?.path.last()?;
    Some(media_url(
        base,
        &ctx.server.credential(hash, sub, expires),
        hash,
        sub,
        name,
    ))
}

/// Whether a request comes from a Samsung TV (its DLNA client names itself
/// `SEC_HHP_...`, or in `X-AV-Client-Info`).
fn samsung(headers: &HeaderMap) -> bool {
    ["user-agent", "x-av-client-info"].iter().any(|name| {
        headers
            .get(*name)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| {
                let v = v.to_ascii_lowercase();
                v.contains("samsung") || v.contains("sec_hhp")
            })
    })
}

/// `mime`, with Matroska as Samsung names it for a Samsung TV.
fn matroska(mime: &'static str, samsung: bool) -> &'static str {
    if samsung && mime == "video/x-matroska" {
        "video/x-mkv"
    } else {
        mime
    }
}

/// The headers DLNA renderers look for on a stream.
fn dlna_headers(response: &mut Response, request: &HeaderMap, caption: Option<String>) {
    if samsung(request)
        && response
            .headers()
            .get(header::CONTENT_TYPE)
            .map(HeaderValue::as_bytes)
            == Some(b"video/x-matroska")
    {
        response.headers_mut().insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("video/x-mkv"),
        );
    }
    let kind = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    let av = kind.starts_with("video/") || kind.starts_with("audio/");
    let headers = response.headers_mut();
    if kind == "application/x-subrip" {
        headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("text/srt"));
    }
    headers.insert(
        "contentfeatures.dlna.org",
        HeaderValue::from_static(if av { xml::AV_FEATURES } else { "*" }),
    );
    // The mode the renderer asked for, if it is one of the three.
    let mode = request
        .get("transfermode.dlna.org")
        .and_then(|v| v.to_str().ok())
        .and_then(|mode| {
            ["Streaming", "Interactive", "Background"]
                .into_iter()
                .find(|known| known.eq_ignore_ascii_case(mode.trim()))
        })
        .unwrap_or(if av { "Streaming" } else { "Interactive" });
    headers.insert("transfermode.dlna.org", HeaderValue::from_static(mode));
    if let Some(caption) = caption.and_then(|url| HeaderValue::from_str(&url).ok()) {
        headers.insert("captioninfo.sec", caption);
    }
}

#[cfg(test)]
mod tests;
