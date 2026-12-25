//! Reading an HLS playlist with the probe's own transport.
//!
//! The bundled FFmpeg is built with `--disable-everything` and a demuxer list of
//! matroska/mov/mpegts/h264/hevc: there is no HLS demuxer and no network protocol for it to open a
//! child URL. The app's HLS path lives in `play-feed`, which reads playlists itself; the probe is
//! the one place that asks libavformat "what is this URL" before a play is allowed, and it cannot
//! ask about an `.m3u8` at all. Live addon streams (Nuvio Live Sports and friends) are all HLS, so
//! that refusal is what a viewer sees as "No playable stream was found".
//!
//! This module closes that gap without changing the FFmpeg build: parse the small playlist with
//! pure Rust, hand the first media segment — an MPEG-TS the bundled demuxer already knows — to the
//! ordinary probe path, and label the result `hls`. All bytes still come from the private curl
//! source, so redirects, TLS fallback and the credential-origin grant are the same as for any
//! other probe.

/// What to open next after reading one playlist. A master names another playlist; a media
/// playlist names the segment whose streams describe the feed.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum PlaylistNext {
    Segment {
        url: String,
        /// The `#EXT-X-MAP` initialization segment, when this is CMAF/fMP4 HLS. The probe
        /// prepends its bytes to the first media segment so libavformat can open the pair.
        init_url: Option<String>,
        duration_ms: i64,
    },
    Playlist(String),
}

/// The addon proxies address their HLS manifests by suffix, with the real source in the query.
pub(crate) fn is_hls(url: &str) -> bool {
    let path = url.split(['?', '#']).next().unwrap_or(url);
    path.to_ascii_lowercase().ends_with(".m3u8")
}

/// Resolve a playlist URI the way the HLS player does: absolute URIs keep their own query,
/// relative ones inherit the playlist's query (addon tokens often live there) and its directory.
fn resolve(uri: &str, base: &str) -> String {
    // A fragment is a client-side hint (some feeds spell ".ts" as one), never sent on the wire.
    let uri = uri.split('#').next().unwrap_or(uri);
    if uri.contains("://") {
        return uri.to_string();
    }
    let (plain, query) = match base.split_once('?') {
        Some((p, q)) => (p, Some(q.split('#').next().unwrap_or(q))),
        None => (base, None),
    };
    let Some((scheme, rest)) = plain.split_once("://") else {
        return uri.to_string();
    };
    // Protocol-relative: inherit the base scheme (handing the transport a scheme-less
    // `//cdn/…` refuses a playable stream).
    if let Some(stripped) = uri.strip_prefix("//") {
        return format!("{scheme}://{stripped}");
    }
    // Root-relative: origin + path. (Directory-joining it lost the host entirely.)
    let dir = rest.rfind('/').map_or("/", |i| &rest[..=i]);
    let host = rest.split('/').next().unwrap_or("");
    let mut out = if let Some(rooted) = uri.strip_prefix('/') {
        format!("{scheme}://{host}/{rooted}")
    } else {
        format!("{scheme}://{dir}{uri}")
    };
    if let Some(q) = query.filter(|q| !q.is_empty()) {
        if !out.contains('?') {
            out.push('?');
            out.push_str(q);
        }
    }
    out
}

/// Choose the segment that describes this stream. A master playlist resolves its highest
/// bandwidth variant (there is no ABR decision to make at probe time); a media playlist uses its
/// first segment. Both are bounded: a playlist is a few KB, never a media file.
pub(crate) fn parse(text: &str, base: &str) -> Result<PlaylistNext, String> {
    let text = text.trim_start_matches('\u{feff}');
    let mut lines = text.lines().map(str::trim).filter(|l| !l.is_empty());
    if lines.next() != Some("#EXTM3U") {
        return Err("not an HLS playlist".into());
    }
    let mut variant: Option<(u64, String)> = None;
    let mut bandwidth = 0u64;
    let mut segment = None;
    let mut init_url = None;
    let mut duration_ms = 0i64;
    let mut master = false;
    let mut ended = false;
    for line in lines {
        if let Some(attrs) = line.strip_prefix("#EXT-X-STREAM-INF:") {
            master = true;
            bandwidth = attrs
                .split(',')
                .find_map(|a| a.trim().strip_prefix("BANDWIDTH="))
                .and_then(|v| v.parse::<u64>().ok())
                .unwrap_or(0);
            continue;
        }
        if line.starts_with("#EXT-X-KEY:") {
            return Err("encrypted HLS is not supported".into());
        }
        if let Some(attrs) = line.strip_prefix("#EXT-X-MAP:") {
            // CMAF/fMP4 HLS. Resolve the init segment against the playlist that
            // named it, exactly like a media URI; byte-range maps are refused by name.
            let mut uri = None;
            for part in attrs.split(',') {
                if let Some((name, value)) = part.trim().split_once('=') {
                    if name.eq_ignore_ascii_case("BYTERANGE") {
                        return Err("byte-range HLS is not supported".into());
                    }
                    if name.eq_ignore_ascii_case("URI") {
                        uri = Some(value.trim().trim_matches('"').to_owned());
                    }
                }
            }
            let uri = uri.ok_or_else(|| "EXT-X-MAP has no URI".to_string())?;
            init_url = Some(resolve(&uri, base));
            continue;
        }
        if line.starts_with("#EXT-X-BYTERANGE:") {
            return Err("byte-range HLS is not supported".into());
        }
        if let Some(secs) = line.strip_prefix("#EXTINF:") {
            let secs = secs
                .split(',')
                .next()
                .unwrap_or("")
                .trim()
                .parse::<f64>()
                .unwrap_or(0.0);
            if secs.is_finite() && secs > 0.0 {
                duration_ms = duration_ms.saturating_add((secs * 1000.0).round() as i64);
            }
            continue;
        }
        if line == "#EXT-X-ENDLIST" {
            ended = true;
            continue;
        }
        if line.starts_with('#') {
            continue;
        }
        let next = resolve(line, base);
        if master {
            if variant.as_ref().is_none_or(|(best, _)| bandwidth > *best) {
                variant = Some((bandwidth, next));
            }
            bandwidth = 0;
        } else if segment.is_none() {
            segment = Some(next);
        }
    }
    if let Some((_, url)) = variant {
        return Ok(PlaylistNext::Playlist(url));
    }
    let url = segment.ok_or_else(|| "HLS playlist has no segment".to_string())?;
    // A live playlist has no ENDLIST: its EXTINF sum is a sliding window, not a file duration.
    if !ended {
        duration_ms = 0;
    }
    Ok(PlaylistNext::Segment { url, init_url, duration_ms })
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE: &str = "https://addon.example/api/manifest.m3u8?url=a%2Fb&rck=x";

    #[test]
    fn a_manifest_query_is_a_playlist_not_a_codec() {
        assert!(is_hls(BASE));
        assert!(is_hls("https://x/A.M3U8?a=1"));
        assert!(!is_hls("https://x/v.ts?name=a.m3u8"));
        assert!(!is_hls("https://x/v.mkv"));
    }

    #[test]
    fn a_media_playlist_names_its_first_segment_with_the_manifests_query() {
        let text = "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:5\n\
                    #EXTINF:4.004,\nseg/1.ts\n#EXTINF:4.0,\nseg/2.ts\n#EXT-X-ENDLIST\n";
        assert_eq!(
            parse(text, BASE),
            Ok(PlaylistNext::Segment {
                url: "https://addon.example/api/seg/1.ts?url=a%2Fb&rck=x".into(),
                init_url: None,
                duration_ms: 8004,
            })
        );
    }

    #[test]
    fn a_live_playlist_has_no_file_duration() {
        let text = "#EXTM3U\n#EXTINF:4.0,\nhttps://cdn.example/one.ts#.ts\n";
        assert_eq!(
            parse(text, BASE),
            Ok(PlaylistNext::Segment {
                url: "https://cdn.example/one.ts".into(),
                init_url: None,
                duration_ms: 0,
            })
        );
    }

    #[test]
    fn a_master_playlist_hands_back_its_best_variant() {
        let text = "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=800000,RESOLUTION=640x360\nlow.m3u8\n\
                    #EXT-X-STREAM-INF:BANDWIDTH=3000000,RESOLUTION=1280x720\nhigh.m3u8\n";
        assert_eq!(
            parse(text, BASE),
            Ok(PlaylistNext::Playlist(
                "https://addon.example/api/high.m3u8?url=a%2Fb&rck=x".into()
            ))
        );
    }

    #[test]
    fn an_equal_bandwidth_tie_keeps_the_first_variant() {
        let text = "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=800000,RESOLUTION=640x360\nfirst.m3u8\n\
                    #EXT-X-STREAM-INF:BANDWIDTH=800000,RESOLUTION=1280x720\nsecond.m3u8\n";
        assert_eq!(
            parse(text, BASE),
            Ok(PlaylistNext::Playlist(
                "https://addon.example/api/first.m3u8?url=a%2Fb&rck=x".into()
            ))
        );
    }

    #[test]
    fn variants_and_segments_the_probe_cannot_open_are_refused_by_name() {
        let keyed = "#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=\"k\"\n#EXTINF:4,\none.ts\n";
        assert!(parse(keyed, BASE).unwrap_err().contains("encrypted"));
        let fmp4 = "#EXTM3U\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:4,\none.m4s\n";
        assert_eq!(
            parse(fmp4, BASE),
            Ok(PlaylistNext::Segment {
                url: "https://addon.example/api/one.m4s?url=a%2Fb&rck=x".into(),
                init_url: Some("https://addon.example/api/init.mp4?url=a%2Fb&rck=x".into()),
                duration_ms: 0,
            })
        );
        let byte_map = "#EXTM3U\n#EXT-X-MAP:URI=\"init.mp4\",BYTERANGE=\"720@0\"\n\
                        #EXTINF:4,\none.m4s\n";
        assert!(parse(byte_map, BASE).unwrap_err().contains("byte-range"));
        assert!(parse("not a playlist", BASE)
            .unwrap_err()
            .contains("not an HLS"));
        assert!(parse("#EXTM3U\n#EXT-X-ENDLIST\n", BASE)
            .unwrap_err()
            .contains("no segment"));
    }

    #[test]
    fn root_relative_and_protocol_relative_uris_resolve_against_the_base() {
        let media = "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXTINF:4,\n/seg/one.ts\n";
        assert_eq!(
            parse(media, BASE),
            Ok(PlaylistNext::Segment {
                url: "https://addon.example/seg/one.ts?url=a%2Fb&rck=x".into(),
                init_url: None,
                duration_ms: 0,
            }),
            "root-relative keeps the host, replaces the whole path, inherits the query"
        );
        let proto = "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXTINF:4,\n//cdn.example/s/one.ts\n";
        assert_eq!(
            parse(proto, BASE),
            Ok(PlaylistNext::Segment {
                url: "https://cdn.example/s/one.ts".into(),
                init_url: None,
                duration_ms: 0,
            }),
            "protocol-relative inherits the base scheme"
        );
    }
}
