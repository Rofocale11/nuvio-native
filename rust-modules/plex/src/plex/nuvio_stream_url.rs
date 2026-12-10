//! The origin a *third-party* playback URL names.
//!
//! `StreamUrl::parse` reads a URL the way every PMS-shaped caller has always read one: a missing
//! port means the PMS default, `origin::DEFAULT_PORT` (32400). That is right for a legacy
//! `/tmp/plxnative-url` override pointed at a server on the LAN, and wrong for every URL a Nuvio
//! addon names — an external HLS playlist, a CDN segment — where a missing port means the scheme's
//! own default. Dialling 32400 on `test-streams.mux.dev` connects to a port nobody advertises: the
//! request sits in SYN-SENT until the transport watchdog kills it, and the player reports a dead
//! stream.
//!
//! Only the POLICY lives here; the reading is `plx_net::net::origin::split`'s. An https URL that
//! WRITES a port is never overridden (a PMS https URL always writes one, via `StreamUrl::to_url`),
//! and a plaintext URL keeps the PMS default because that is the long-standing meaning of the
//! override and of every harness fixture.

use crate::plex::origin::{Origin, Scheme};
use plx_net::net::origin::DEFAULT_PORT;

/// The origin a playback URL names, with the scheme's default port when it wrote none.
pub(super) fn public_origin(url: &str, origin: Origin) -> Origin {
    if origin.is_tls() && origin.port() == DEFAULT_PORT && !writes_a_port(url) {
        return Origin::new(Scheme::Https, origin.host(), 443);
    }
    origin
}

/// Whether the URL's authority writes a `:port`. A bracketed v6 literal's own colons are part of
/// the address, so only a colon after the closing bracket counts.
fn writes_a_port(url: &str) -> bool {
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    let authority = rest.split(['/', '?']).next().unwrap_or(rest);
    match authority.strip_prefix('[') {
        Some(after) => after
            .split_once(']')
            .is_some_and(|(_, tail)| tail.starts_with(':')),
        None => authority.contains(':'),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plex::origin::split;

    fn origin_of(url: &str) -> Origin {
        let (origin, _) = split(url);
        public_origin(url, origin)
    }

    #[test]
    fn a_portless_public_https_playlist_takes_443() {
        let origin = origin_of("https://test-streams.mux.dev/x36xhzz/x36xhzz.m3u8");
        assert_eq!(origin.port(), 443);
        assert_eq!(origin.host(), "test-streams.mux.dev");
        assert!(origin.is_tls());
    }

    #[test]
    fn a_written_port_is_never_overridden() {
        assert_eq!(origin_of("https://plex.example.com:32400/x").port(), 32400);
        assert_eq!(origin_of("https://plex.example.com:8443/x").port(), 8443);
        assert_eq!(origin_of("http://192.0.2.10:8020/f.mkv").port(), 8020);
    }

    #[test]
    fn a_portless_plaintext_url_keeps_the_pms_default() {
        // The `/tmp/plxnative-url` override and the harness fixtures mean a LAN server here.
        assert_eq!(origin_of("http://192.0.2.10/f.mkv").port(), DEFAULT_PORT);
    }

    #[test]
    fn a_bracketed_v6_literal_reads_its_own_colons_as_address() {
        assert_eq!(origin_of("https://[2001:db8::1]/x").port(), 443);
        assert_eq!(origin_of("https://[2001:db8::1]:8443/x").port(), 8443);
    }
}
