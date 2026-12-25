//! HLS policy for addon-backed streams.
//!
//! The `hls` module is written for exactly one shape: a PMS transcode. Its master carries the
//! route's `X-Plex-Token` and has a single variant, and every media playlist names its
//! `#EXT-X-MEDIA-SEQUENCE`. A Nuvio stream is a third-party addon's URL instead: the master is a
//! full ABR ladder, there is no Plex credential at all (or the shim's loopback credential, which
//! must never leave the loopback origin), and a plain CDN VOD playlist usually omits the media
//! sequence, which RFC 8216 §4.3.3.2 makes zero.
//!
//! Only those decisions live here. The strict line parsers and the transport stay upstream; the
//! parent module calls in at the three points where an addon stream differs, so an upstream merge
//! reconciles a branch and not a second parser.

use super::{Error, InheritedAuth, Resource, Variant};

/// Capture the route credential when the master has one.
///
/// Upstream refuses a master with no `X-Plex-Token` because its only master is a PMS transcode and
/// the token is mandatory there. An addon master is a third-party URL where no Plex credential is
/// expected, so "no token" is a normal state: the returned [`InheritedAuth`] then adds nothing to a
/// request path. Multiple or changed credentials are still refused, unchanged.
pub(crate) fn capture(master: &Resource) -> Result<InheritedAuth, Error> {
    match InheritedAuth::capture(master) {
        Ok(auth) => Ok(auth),
        Err(Error::MissingCredential) => Ok(InheritedAuth {
            token_pair: None,
            origin: master.origin.clone(),
        }),
        Err(error) => Err(error),
    }
}

/// Whether a later `#EXT-X-STREAM-INF` replaces the variant already chosen.
///
/// Upstream's PMS master lists one variant and refuses a second outright. An addon master lists the
/// whole ladder, so the highest `BANDWIDTH` wins — the same rule the probe applies
/// (`plx_nuvio_probe::hls`), which keeps the stream the decision was labelled from the stream the
/// demuxer opens.
pub(crate) fn prefers(current: Option<&Variant>, bandwidth: u64) -> bool {
    current.is_none_or(|best| bandwidth > best.bandwidth)
}

#[cfg(test)]
mod tests {
    use super::*;
    use plx_net::net::origin::Origin;

    fn source(path: &str) -> Resource {
        Resource::new(Origin::http("192.0.2.10", 32400), path).unwrap()
    }

    #[test]
    fn a_credentialless_master_is_captured_without_a_token() {
        let master = source("/x36xhzz/x36xhzz.m3u8");
        let auth = capture(&master).unwrap();
        let child = master.resolve("url_0/hd.m3u8").unwrap();
        assert_eq!(
            auth.request_path(&child).unwrap(),
            "/x36xhzz/url_0/hd.m3u8",
            "a public playlist must be asked for exactly as written"
        );
    }

    #[test]
    fn a_plex_credential_still_reaches_only_its_own_origin() {
        let master = source("/start.m3u8?X-Plex-Token=top-secret");
        let auth = capture(&master).unwrap();
        let child = master.resolve("session/index.m3u8").unwrap();
        assert_eq!(
            auth.request_path(&child).unwrap(),
            "/session/index.m3u8?X-Plex-Token=top-secret"
        );
        // A `302` from the shim's loopback Part lands on a third-party CDN: the token must not
        // follow the playlist there.
        let external = Resource::new(
            Origin::parse("https://cdn.example/a/b.m3u8").unwrap(),
            "/a/b.m3u8",
        )
        .unwrap();
        assert_eq!(auth.request_path(&external).unwrap(), "/a/b.m3u8");
    }

    #[test]
    fn conflicting_credentials_are_refused() {
        let repeated = source("/start.m3u8?X-Plex-Token=one&X-Plex-Token=two");
        assert!(matches!(capture(&repeated), Err(Error::MultipleCredentials)));
        let master = source("/start.m3u8?X-Plex-Token=one");
        let auth = capture(&master).unwrap();
        let changed = master.resolve("child.m3u8?X-Plex-Token=two").unwrap();
        assert!(matches!(auth.request_path(&changed), Err(Error::CredentialChanged)));
        let repeated_child = master.resolve("child.m3u8?X-Plex-Token=one&x-Plex-Token=one").unwrap();
        assert!(matches!(auth.request_path(&repeated_child), Err(Error::MultipleCredentials)));
        let same = master.resolve("child.m3u8?X-Plex-Token=one").unwrap();
        assert!(auth.request_path(&same).is_ok());
    }

    #[test]
    fn the_highest_bandwidth_variant_wins() {
        let low = Variant {
            resource: source("/low.m3u8"),
            bandwidth: 800_000,
        };
        assert!(prefers(None, 1));
        assert!(prefers(Some(&low), 3_000_000));
        assert!(!prefers(Some(&low), 800_000), "a tie keeps the first");
        assert!(!prefers(Some(&low), 100));
    }
}
