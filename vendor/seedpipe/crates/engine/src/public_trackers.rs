//! Public trackers asked for every torrent that is not private, besides its own
//! ([`crate::EngineConfig::public_trackers`]). Many links carry dead trackers
//! or none, and the DHT alone can leave a small swarm with a handful of peers.

use url::Url;

/// Open trackers that answered an announce on 2026-12-14: those of
/// <https://github.com/ngosang/trackerslist> (its "best" list, by name), the
/// two live ones TorrServer adds besides it, and two open Russian ones. Built
/// in, so nothing is fetched to learn them.
const PUBLIC_TRACKERS: [&str; 24] = [
    "udp://tracker.opentrackr.org:1337/announce",
    "udp://open.stealth.si:80/announce",
    "udp://tracker.torrent.eu.org:451/announce",
    "udp://open.demonii.com:1337/announce",
    "udp://open.tracker.cl:1337/announce",
    "udp://exodus.desync.com:6969/announce",
    "udp://tracker.qu.ax:6969/announce",
    "udp://tracker.bittor.pw:1337/announce",
    "udp://tracker.startwork.cv:1337/announce",
    "udp://tracker-udp.gbitt.info:80/announce",
    "udp://tracker.corpscorp.online:80/announce",
    "http://tracker2.dler.org:80/announce",
    "http://tracker.dler.org:6969/announce",
    "http://tracker.dler.com:6969/announce",
    "udp://explodie.org:6969/announce",
    "udp://tracker.tryhackx.org:6969/announce",
    "udp://tracker.t-rb.org:6969/announce",
    "udp://tracker.ixuexi.click:6969/announce",
    "udp://tracker.edkj.club:6969/announce",
    "https://tracker.aburaya.live:443/announce",
    "http://tracker.internetwarriors.net:1337/announce",
    "http://bt4.t-ru.org/ann?magnet",
    "udp://opentor.net:6969",
    "udp://retracker01-msk-virt.corbina.net:80/announce",
];

/// The public trackers `own` does not name.
pub(crate) fn besides(own: &[Url]) -> Vec<Url> {
    PUBLIC_TRACKERS
        .iter()
        .filter_map(|t| t.parse().ok())
        .filter(|url| !own.iter().any(|o| same(o, url)))
        .collect()
}

/// Whether two URLs name one tracker. A UDP tracker is its host and port:
/// links write it with and without `/announce`.
fn same(a: &Url, b: &Url) -> bool {
    if a.scheme() == "udp" && b.scheme() == "udp" {
        return a.host_str() == b.host_str() && a.port() == b.port();
    }
    a == b
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_tracker_parses_and_none_is_asked_twice() {
        assert_eq!(besides(&[]).len(), PUBLIC_TRACKERS.len());
        let own: Vec<Url> = [
            "http://own.example/announce",
            "udp://tracker.opentrackr.org:1337",
            "http://tracker.dler.org:6969/announce",
        ]
        .iter()
        .map(|t| t.parse().unwrap())
        .collect();
        let rest = besides(&own);
        assert_eq!(rest.len(), PUBLIC_TRACKERS.len() - 2);
        assert!(rest.iter().all(|url| !own.iter().any(|o| same(o, url))));
    }
}
