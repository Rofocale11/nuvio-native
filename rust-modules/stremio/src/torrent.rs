//! Torrent (`infoHash`) streams, played the way Nuvio's webOS app plays them: through a
//! Stremio-compatible streaming server ("EngineFS", the `server.js` Stremio ships).
//!
//! On the TV, Nuvio's companion service `space.nuvio.webos.service` (Luna `ping` starts it) runs
//! that server as `media-http.cjs` on the first free port of `127.0.0.1:2710..=2714`; Nuvio then
//! talks plain HTTP to it (`js/core/p2p/webOsEngineFsResolver*.js`):
//!
//! * `POST {server}/{infoHash}/create` with `{"torrent":{"infoHash"},"peerSearch":{"sources",
//!   "min":40,"max":200},"guessFileIdx":{season,episode}|false}` — skipped when the stream names its
//!   `fileIdx` and carries no tracker sources;
//! * then plays `GET {server}/{infoHash}/{fileIdx}[?tr=<source>…]`.
//!
//! A desktop Stremio's server (`http://<lan-ip>:11470`) speaks the same API. P2P is OFF by
//! default in Nuvio (`torrentSettings.p2pEnabled`); debrid-resolved links from Torrentio /
//! AIOStreams are plain HTTPS `url`s and need none of this.

use serde_json::{json, Value};

use crate::addon_http as http;
use crate::model::{Error, Result, Stream};

/// The ports Nuvio's companion service tries, in order (`services/webos/src/constants.js`).
pub const NUVIO_ENGINEFS_PORTS: [u16; 5] = [2710, 2711, 2712, 2713, 2714];

fn normalize_hash(s: &str) -> Option<String> {
    let h = s.trim().to_ascii_lowercase();
    (h.len() == 40 && h.bytes().all(|b| b.is_ascii_hexdigit())).then_some(h)
}

/// Decode a 32-character RFC 4648 base32 info hash into the canonical 40-character lowercase hex.
fn base32_hash(s: &str) -> Option<String> {
    if s.len() != 32 {
        return None;
    }
    let mut out = Vec::with_capacity(20);
    let mut acc: u32 = 0;
    let mut bits = 0u32;
    for b in s.bytes() {
        let value = match b {
            b'A'..=b'Z' => u32::from(b - b'A'),
            b'a'..=b'z' => u32::from(b - b'a'),
            b'2'..=b'7' => u32::from(b - b'2') + 26,
            _ => return None,
        };
        acc = (acc << 5) | value;
        bits += 5;
        if bits >= 8 {
            bits -= 8;
            out.push(((acc >> bits) & 0xff) as u8);
        }
    }
    if bits != 0 || acc & ((1 << bits) - 1) != 0 || out.len() != 20 {
        return None;
    }
    Some(out.iter().map(|b| format!("{b:02x}")).collect())
}

fn hash_from_magnet(m: &str) -> Option<String> {
    let lower = m.to_ascii_lowercase();
    let pos = lower.find("xt=urn:btih:")?;
    let tail = &lower[pos + 12..];
    let token = tail.split(['&', '?', '#']).next().unwrap_or(tail);
    normalize_hash(token).or_else(|| base32_hash(token))
}

fn is_magnet(s: &str) -> bool {
    s.trim().to_ascii_lowercase().starts_with("magnet:")
}

/// The stream's info hash: `infoHash`, else one in a magnet `url`/`externalUrl`.
pub fn info_hash(stream: &Stream) -> Option<String> {
    stream
        .info_hash
        .as_deref()
        .and_then(normalize_hash)
        .or_else(|| stream.url.as_deref().filter(|u| is_magnet(u)).and_then(hash_from_magnet))
        .or_else(|| stream.external_url.as_deref().filter(|u| is_magnet(u)).and_then(hash_from_magnet))
}

/// A direct HTTP(S) URL the player can open as is: `url`, else (Nuvio's `getStreamUrl`) a
/// non-magnet `externalUrl` when the stream is not a torrent.
pub fn direct_url(stream: &Stream) -> Option<&str> {
    let is_http = |u: &&str| {
        let l = u.trim().to_ascii_lowercase();
        l.starts_with("http://") || l.starts_with("https://")
    };
    stream.url.as_deref().filter(is_http).or_else(|| {
        stream.external_url.as_deref().filter(is_http).filter(|_| stream.info_hash.is_none() && stream.url.is_none())
    })
}

/// Tracker/DHT peer sources in the `tracker:…`/`dht:…` form the server's `peerSearch` takes,
/// `dht:<hash>` first (Nuvio's `buildNuvioPeerSearchSources`). Empty when the stream names none.
pub fn peer_sources(stream: &Stream, hash: &str) -> Vec<String> {
    let mut trackers: Vec<String> = Vec::new();
    for m in [stream.url.as_deref(), stream.external_url.as_deref()]
        .into_iter()
        .flatten()
        .filter(|u| is_magnet(u))
    {
        for part in m.split(['?', '&']) {
            if let Some(tr) = part.strip_prefix("tr=") {
                trackers.push(percent_decode(tr));
            }
        }
    }
    trackers.extend(stream.sources.iter().cloned());
    if trackers.iter().all(|s| s.trim().is_empty()) {
        return Vec::new();
    }
    let mut out: Vec<String> = Vec::new();
    let mut add = |raw: &str| {
        let raw = raw.trim();
        if raw.is_empty() {
            return;
        }
        let l = raw.to_ascii_lowercase();
        let s = if l.starts_with("tracker:") || l.starts_with("dht:") { raw.to_string() } else { format!("tracker:{raw}") };
        if !out.iter().any(|x| x.eq_ignore_ascii_case(&s)) {
            out.push(s);
        }
    };
    add(&format!("dht:{hash}"));
    for t in &trackers {
        add(t);
    }
    out
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(if b[i] == b'+' { b' ' } else { b[i] });
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn server_root(server: &str) -> String {
    server.trim().trim_end_matches('/').to_string()
}

fn playback_url(server: &str, hash: &str, file_idx: u32, sources: &[String]) -> String {
    let mut url = format!("{}/{}/{}", server_root(server), hash, file_idx);
    if !sources.is_empty() {
        let q: Vec<String> = sources.iter().map(|s| format!("tr={}", http::encode_component(s))).collect();
        url.push('?');
        url.push_str(&q.join("&"));
    }
    url
}

/// What to hand the player for this stream, without network: its direct URL, or — for a torrent
/// whose `fileIdx` is known — the streaming-server URL. `None` for a torrent with no server, or
/// with no `fileIdx` (use [`resolve`], which asks the server to pick the file), and for YouTube /
/// external-app streams.
pub fn playable_url(stream: &Stream, streaming_server: Option<&str>) -> Option<String> {
    if let Some(u) = direct_url(stream) {
        return Some(u.to_string());
    }
    let hash = info_hash(stream)?;
    let server = streaming_server.filter(|s| !s.trim().is_empty())?;
    let idx = stream.file_idx?;
    Some(playback_url(server, &hash, idx, &peer_sources(stream, &hash)))
}

/// Lowercased ASCII bytes for the filename scan below. Non-ASCII bytes pass
/// through unchanged (they are never ASCII digits or pattern letters), so a
/// UTF-8 path is scanned byte-wise without a lossy decode.
fn ascii_lower_bytes(path: &str) -> Vec<u8> {
    path.bytes().map(|b| b.to_ascii_lowercase()).collect()
}

/// Parse the ASCII digits at `start`, returning `(value, next_index)`. At most
/// six digits: a longer run is a year/resolution-shaped number, not a season
/// or episode a caller asks for, and capping the length keeps the value far
/// from overflow.
fn parse_digits(b: &[u8], start: usize) -> Option<(i64, usize)> {
    let mut value: i64 = 0;
    let mut i = start;
    while i < b.len() && b[i].is_ascii_digit() {
        value = value.checked_mul(10)?.checked_add(i64::from(b[i] - b'0'))?;
        i += 1;
    }
    if i == start || i - start > 6 {
        return None;
    }
    Some((value, i))
}

/// Skip the separators scene names put around a season/episode marker (`.`,
/// `_`, `-`, space).
fn skip_seps(b: &[u8], mut i: usize) -> usize {
    while i < b.len() && matches!(b[i], b'.' | b'_' | b'-' | b' ') {
        i += 1;
    }
    i
}

/// A pattern may start at `i` only at a token boundary: the byte before it is
/// not alphanumeric, so the `s` of "Shows" or a digit inside "1080p" cannot
/// start a match.
fn at_boundary(b: &[u8], i: usize) -> bool {
    i == 0 || !b[i - 1].is_ascii_alphanumeric()
}

/// Does `path` name exactly this season and episode? The shared filename
/// patterns for both torrent paths: the Node streaming server gets the pair
/// as `guessFileIdx` (see [`resolve`]) and guesses on its side, while the
/// in-process engine applies these same spellings locally via
/// `torrentengine::pick_file` — one implementation so the two paths cannot drift
/// on what counts as the wanted episode. Recognised spellings:
///
/// * `S01E02` / `s1e2` (separators around the `e` allowed, e.g. `S01 E02`),
/// * `Season 1 Episode 2` (and `Season 1 E2`),
/// * `1x02`.
///
/// A negative season or episode never matches.
pub fn file_matches_season_episode(path: &str, season: i64, episode: i64) -> bool {
    if season < 0 || episode < 0 {
        return false;
    }
    let b = ascii_lower_bytes(path);
    for i in 0..b.len() {
        if !at_boundary(&b, i) {
            continue;
        }
        // `S<season><sep*><e><episode>`, and the `Season <n> Episode <n>` wording.
        if b[i] == b's' {
            if let Some((s, j)) = parse_digits(&b, skip_seps(&b, i + 1)) {
                if s == season {
                    let k = skip_seps(&b, j);
                    if k < b.len() && b[k] == b'e' {
                        if let Some((e, _)) = parse_digits(&b, skip_seps(&b, k + 1)) {
                            if e == episode {
                                return true;
                            }
                        }
                    }
                }
            }
            if b[i..].starts_with(b"season") {
                if let Some((s, j)) = parse_digits(&b, skip_seps(&b, i + 6)) {
                    if s == season {
                        let mut k = skip_seps(&b, j);
                        if b[k..].starts_with(b"episode") {
                            k += 7;
                        } else if k < b.len() && b[k] == b'e' {
                            k += 1;
                        } else {
                            continue;
                        }
                        if let Some((e, _)) = parse_digits(&b, skip_seps(&b, k)) {
                            if e == episode {
                                return true;
                            }
                        }
                    }
                }
            }
        }
        // `<season>x<episode>`.
        if b[i].is_ascii_digit() {
            if let Some((s, j)) = parse_digits(&b, i) {
                if s == season && j < b.len() && b[j] == b'x' {
                    if let Some((e, _)) = parse_digits(&b, j + 1) {
                        if e == episode {
                            return true;
                        }
                    }
                }
            }
        }
    }
    false
}

/// Does `path` name this episode without a season (the `E02`, `EP02` or
/// `Episode 2` spellings)? The fallback tier for a pack whose files name no
/// season at all: [`file_matches_season_episode`] is tried first, so an
/// `S01E02` in the same pack still wins over this looser reading. A negative
/// episode never matches.
pub fn file_matches_episode(path: &str, episode: i64) -> bool {
    if episode < 0 {
        return false;
    }
    let b = ascii_lower_bytes(path);
    for i in 0..b.len() {
        if b[i] != b'e' || !at_boundary(&b, i) {
            continue;
        }
        let digits_at = if b[i..].starts_with(b"episode") {
            i + 7
        } else if b[i..].starts_with(b"ep") {
            i + 2
        } else {
            i + 1
        };
        if let Some((e, _)) = parse_digits(&b, skip_seps(&b, digits_at)) {
            if e == episode {
                return true;
            }
        }
    }
    false
}

/// Resolve a torrent stream on a streaming server: always `POST /{hash}/create` first (the engine
/// must exist before `GET /{hash}/{idx}` can stream), then the playback URL. `season`/`episode`
/// let the server guess the episode file in a season pack. This is the only path that yields a
/// playable torrent URL: `playable_url` alone skips creation and the GET errors.
pub fn resolve(server: &str, stream: &Stream, season: Option<u32>, episode: Option<u32>) -> Result<String> {
    if let Some(u) = direct_url(stream) {
        return Ok(u.to_string());
    }
    let hash = info_hash(stream).ok_or(Error::NoAddon)?;
    let sources = peer_sources(stream, &hash);
    let mut guess = serde_json::Map::new();
    if let Some(s) = season {
        guess.insert("season".into(), json!(s));
    }
    if let Some(e) = episode {
        guess.insert("episode".into(), json!(e));
    }
    let mut body = json!({"torrent": {"infoHash": hash}});
    if !sources.is_empty() {
        body["peerSearch"] = json!({"sources": sources, "min": 40, "max": 200});
    }
    body["guessFileIdx"] = if stream.file_idx.is_some() { Value::Bool(false) } else { Value::Object(guess) };
    let url = format!("{}/{}/create", server_root(server), http::encode_component(&hash));
    let created = http::post_json(&url, &[], &body, http::within_ms(30_000))?;
    let idx = stream
        .file_idx
        .or_else(|| {
            ["fileIdx", "fileIndex", "idx", "index", "guessedFileIdx"]
                .iter()
                .find_map(|k| created.get(*k).and_then(Value::as_i64).filter(|n| *n >= 0).map(|n| n as u32))
        })
        .ok_or_else(|| Error::Parse("streaming server could not pick a file".into()))?;
    Ok(playback_url(server, &hash, idx, &sources))
}

/// Find a running Stremio-compatible streaming server on this device (Nuvio's companion, once its
/// Luna service has started it): the first `127.0.0.1:{2710..2714}` answering `/settings`.
pub fn probe_local_server() -> Option<String> {
    for port in NUVIO_ENGINEFS_PORTS {
        let base = format!("http://127.0.0.1:{port}");
        let t = plx_net::net::Timeouts { connect_s: 1, total_s: 2, total_ms: 0, low_speed_bps: 0, low_speed_s: 0 };
        if http::request_status(&format!("{base}/settings"), "GET", &[], None, t).is_ok_and(|(s, _)| (200..300).contains(&s)) {
            return Some(base);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    const H: &str = "0123456789abcdef0123456789abcdef01234567";

    #[test]
    fn direct_links_pass_through() {
        let s = Stream { url: Some("https://x/y.mkv".into()), ..Default::default() };
        assert_eq!(playable_url(&s, None).as_deref(), Some("https://x/y.mkv"));
    }

    #[test]
    fn torrents_need_a_server_and_a_file() {
        let mut s = Stream { info_hash: Some(H.to_uppercase()), file_idx: Some(3), ..Default::default() };
        assert_eq!(playable_url(&s, None), None);
        assert_eq!(playable_url(&s, Some("http://127.0.0.1:2710/")).as_deref(), Some(&*format!("http://127.0.0.1:2710/{H}/3")));
        s.sources = vec!["tracker:udp://t.example:80/announce".into()];
        assert_eq!(
            playable_url(&s, Some("http://s")).as_deref(),
            Some(&*format!("http://s/{H}/3?tr=dht%3A{H}&tr=tracker%3Audp%3A%2F%2Ft.example%3A80%2Fannounce"))
        );
        s.file_idx = None;
        assert_eq!(playable_url(&s, Some("http://s")), None);
    }

    #[test]
    fn magnets() {
        let s = Stream { url: Some(format!("magnet:?xt=urn:btih:{}&tr=udp%3A%2F%2Fa%3A1", H.to_uppercase())), ..Default::default() };
        assert_eq!(info_hash(&s).as_deref(), Some(H));
        assert!(direct_url(&s).is_none());
        assert_eq!(peer_sources(&s, H), vec![format!("dht:{H}"), "tracker:udp://a:1".to_string()]);
    }

    #[test]
    fn magnet_variants_and_external_trackers_are_understood() {
        let b32 = "AERUKZ4JVPG66AJDIVTYTK6N54ASGRLH";
        let s = Stream { url: Some(format!("magnet:?xt=urn:btih:{b32}&tr=udp%3A%2F%2Fb%3A2")), ..Default::default() };
        assert_eq!(info_hash(&s).as_deref(), Some(H), "base32 btih decodes to the same hex hash");
        assert_eq!(peer_sources(&s, H), vec![format!("dht:{H}"), "tracker:udp://b:2".to_string()]);

        let ext = Stream {
            external_url: Some(format!("magnet:?xt=urn:btih:{}&tr=https%3A%2F%2Ftracker.example%2Fannounce", H.to_uppercase())),
            ..Default::default()
        };
        assert_eq!(info_hash(&ext).as_deref(), Some(H));
        assert_eq!(peer_sources(&ext, H), vec![format!("dht:{H}"), "tracker:https://tracker.example/announce".to_string()]);

        for bad in [
            "magnet:?xt=urn:btih:nothex",
            "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef0123456",
            "magnet:?xt=urn:btih:AERUKZ4JVPG66AJDIVTYTK6N54ASGRL0",
            "magnet:?xt=urn:btih:",
            "https://example.com/file.mkv",
        ] {
            assert_eq!(info_hash(&Stream { url: Some(bad.into()), ..Default::default() }), None, "{bad}");
        }
        let dup = Stream { url: Some("https://x".into()), ..Default::default() };
        assert!(peer_sources(&dup, H).is_empty());
    }

    /// One `POST /{hash}/create` against a loopback server, recording the request line and body.
    fn create_against(reply_body: &str, stream: &Stream) -> (String, String) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("a loopback listener");
        let port = listener.local_addr().unwrap().port();
        let reply = reply_body.to_string();
        let server = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().expect("a connection");
            let mut raw = Vec::new();
            let mut chunk = [0u8; 1024];
            loop {
                let n = socket.read(&mut chunk).expect("a request");
                if n == 0 {
                    break;
                }
                raw.extend_from_slice(&chunk[..n]);
                if let Some(head_end) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                    let head = String::from_utf8_lossy(&raw[..head_end]).to_string();
                    let content_length: usize = head
                        .lines()
                        .find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:").and_then(|v| v.trim().parse().ok()))
                        .unwrap_or(0);
                    if raw.len() >= head_end + 4 + content_length {
                        break;
                    }
                }
            }
            let request = String::from_utf8_lossy(&raw).to_string();
            let resp = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", reply.len(), reply);
            let _ = socket.write_all(resp.as_bytes());
            let _ = socket.flush();
            request
        });
        let server_url = format!("http://127.0.0.1:{port}");
        let url = resolve(&server_url, stream, None, None).expect("resolve");
        let request = server.join().expect("the server");
        assert_eq!(url, format!("{server_url}/{H}/3"), "playback is GET /{{hash}}/{{idx}} after create");
        let head = request.lines().next().unwrap_or("");
        assert!(head.starts_with(&format!("POST /{H}/create")), "the create was POSTed: {head}");
        (url, request)
    }

    #[test]
    fn resolve_always_creates_even_when_fileidx_is_known() {
        // Regression: the old early return handed the player GET /{hash}/{idx} with no engine
        // behind it, and the first try failed. Even with a known fileIdx and no sources, /create
        // must be POSTed first.
        let s = Stream { info_hash: Some(H.into()), file_idx: Some(3), ..Default::default() };
        let (_, request) = create_against("{}", &s);
        assert!(request.contains("\"infoHash\""), "the create names the torrent: {request}");
        assert!(request.contains("\"guessFileIdx\":false"), "a known idx guesses nothing: {request}");
    }

    #[test]
    fn season_episode_filename_patterns_are_the_shared_spellings() {
        // The spellings torrentengine::pick_file and this module's Node-side guess agree on.
        for p in [
            "Show.S01E02.1080p.mkv",
            "show.s1e2.mkv",
            "Show.S01 E02.mkv",
            "Show.1x02.mkv",
            "Season 1/Show Season 1 Episode 2.mkv",
            "Show Season 01 E02.mkv",
        ] {
            assert!(file_matches_season_episode(p, 1, 2), "S1E2 spelling: {p}");
            assert!(!file_matches_season_episode(p, 1, 3), "wrong episode: {p}");
            assert!(!file_matches_season_episode(p, 2, 2), "wrong season: {p}");
        }
        assert!(!file_matches_season_episode("Show.S02E02.mkv", 1, 2));
        assert!(!file_matches_season_episode("movie.2024.1080p.mkv", 1, 2));
        assert!(!file_matches_season_episode("Show.S01E02.mkv", -1, 2));
        assert!(!file_matches_season_episode("Show.S01E02.mkv", 1, -2));
        // Episode-only spellings, for packs whose files name no season.
        assert!(file_matches_episode("Show.E02.mkv", 2));
        assert!(file_matches_episode("Show.EP02.mkv", 2));
        assert!(file_matches_episode("Show Episode 2.mkv", 2));
        assert!(!file_matches_episode("Show.E03.mkv", 2));
        assert!(!file_matches_episode("Show.E02.mkv", -2));
    }

    #[test]
    fn resolve_picks_the_file_the_server_answered() {
        let s = Stream { info_hash: Some(H.into()), ..Default::default() };
        let (_, request) = create_against(r#"{"fileIdx":3}"#, &s);
        assert!(request.contains("\"guessFileIdx\":{}"), "an unknown idx guesses: {request}");
    }
}
