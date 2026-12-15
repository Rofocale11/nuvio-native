//! Magnet links, read with librqbit's parser but without its `so` handling.

use librqbit_core::magnet::Magnet;
use url::Url;

/// Parse a magnet link, ignoring its BEP 53 file selection (`so=`).
///
/// Always use this, never [`Magnet::parse`]: that one expands every `so` range
/// into a list of indices, so a short link with a huge range aborts the process
/// on the failed allocation. seedpipe has no use for the selection. The error is
/// the parser's message.
pub fn parse_magnet(link: &str) -> Result<Magnet, String> {
    // Not a URL: a bare info hash, or an error worded by the parser below.
    let Ok(mut url) = Url::parse(link) else {
        return Magnet::parse(link).map_err(|e| e.to_string());
    };
    // Compare decoded keys, as the parser does: `s%6f`, or a tab inside the key
    // (which URL parsing drops), also reads as `so`.
    let kept: Vec<(String, String)> = url
        .query_pairs()
        .filter(|(key, _)| key != "so")
        .map(|(key, value)| (key.into_owned(), value.into_owned()))
        .collect();
    url.query_pairs_mut().clear().extend_pairs(kept);
    Magnet::parse(url.as_str()).map_err(|e| e.to_string())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    const HASH: &str = "cfe1119f0123456789abcdef0123456789abcdef";

    /// The link parses to its info hash, with no selection left.
    fn assert_ignored(params: &str) {
        let magnet = parse_magnet(&format!("magnet:?xt=urn:btih:{HASH}&{params}")).unwrap();
        assert_eq!(magnet.as_id20().unwrap().as_string(), HASH, "{params:?}");
        assert_eq!(magnet.get_select_only(), None, "{params:?}");
    }

    #[test]
    fn huge_file_selections_are_ignored() {
        // Failed allocation (process abort), then a capacity overflow panic.
        assert_ignored("so=0-11111111111110000");
        assert_ignored("so=0-18446744073709551615");
    }

    #[test]
    fn disguised_and_repeated_selections_are_ignored() {
        for key in ["s%6f", "s%6F", "%73o", "%73%6f", "s\to", "s\no"] {
            assert_ignored(&format!("{key}=0-18446744073709551615"));
        }
        assert_ignored("so=1&so=0-18446744073709551615&s%6f=0-18446744073709551615");
        assert_ignored("so=1,0%2D18446744073709551615");
    }

    #[test]
    fn the_rest_of_the_link_is_kept() {
        let magnet = parse_magnet(&format!(
            "magnet:?so=0,2-4&xt=urn:btih:{HASH}&dn=A+%26+B%2BC\
             &tr=udp%3A%2F%2Ft.example%3A6969&so=7\
             &tr=https%3A%2F%2Ft.example%2Fannounce%3Fkey%3Da%252Fb%26x%3D1"
        ))
        .unwrap();
        assert_eq!(magnet.as_id20().unwrap().as_string(), HASH);
        assert_eq!(magnet.get_select_only(), None);
        assert_eq!(magnet.name.as_deref(), Some("A & B+C"));
        assert_eq!(
            magnet.trackers,
            [
                "udp://t.example:6969",
                "https://t.example/announce?key=a%2Fb&x=1"
            ]
        );
    }

    #[test]
    fn bare_hashes_parse_and_bad_links_fail() {
        assert_eq!(
            parse_magnet(HASH).unwrap().as_id20().unwrap().as_string(),
            HASH
        );
        for bad in ["", "magnet:", "magnet:?so=1", "http://t.example/?so=1"] {
            assert!(parse_magnet(bad).is_err(), "{bad:?}");
        }
    }
}
