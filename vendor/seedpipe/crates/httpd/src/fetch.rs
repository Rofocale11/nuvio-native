//! `.torrent` links fetched by the server: an add or play whose `link` is an
//! `http(s)` URL (an indexer's download link, as search apps such as Lampa,
//! Jackett and Prowlarr hand out). The page that holds such a link usually
//! cannot fetch it itself: indexers send no CORS headers.
//!
//! Only requests the API admitted reach this (a token, or a loopback client
//! of a tokenless server), so the URL is the caller's own. The answer is never
//! passed back: a fetch either yields a torrent or fails with the HTTP status
//! or a short reason, so the server cannot be used to read other hosts' pages.
//! Indexers often redirect a download link to a magnet; that redirect ends the
//! fetch and the magnet is used.
//!
//! Every hop may reach only public addresses unless the server was started
//! with `--fetch-private` (NEW-API-2): the engine's client checks the
//! addresses a name resolves to as it connects, and each URL's own host is
//! checked here, since an address written in a URL is never resolved.

use std::time::Duration;

use axum::http::{StatusCode, header};
use seedpipe_engine::fetch_guard::{PrivateAddress, allowed_host};
use seedpipe_engine::{Engine, Link};
use tokio::sync::Semaphore;

use crate::problem::Problem;

/// Largest `.torrent` accepted: the CLI's limit for one it fetches.
const MAX_TORRENT: usize = 16 << 20;

/// How long a fetch may take in all (a wait for a turn included), before the
/// add waits for metadata.
const FETCH_TIMEOUT: Duration = Duration::from_secs(20);

/// Redirects followed before giving up (a magnet ends the chain at once).
const MAX_REDIRECTS: usize = 5;

/// Fetches at once: each holds up to [`MAX_TORRENT`] while it downloads, so on
/// a TV with a small cache two is the most worth paying for. Others wait.
static FETCHES: Semaphore = Semaphore::const_new(2);

/// Whether `link` is an `http(s)` URL the server would fetch.
pub(crate) fn is_url(link: &str) -> bool {
    let lower = link.get(..8).unwrap_or(link).to_ascii_lowercase();
    lower.starts_with("http://") || lower.starts_with("https://")
}

const fn failed(detail: &'static str) -> Problem {
    Problem::new(StatusCode::BAD_GATEWAY, "torrent-fetch-failed", detail)
}

const PRIVATE: Problem = failed(
    "the .torrent link leads to a loopback or LAN address, which this server fetches only when started with --fetch-private",
);

/// Whether `error` came from refusing a non-public address.
fn refused(error: &reqwest::Error) -> bool {
    let mut source: Option<&(dyn std::error::Error + 'static)> = Some(error);
    while let Some(error) = source {
        if error.is::<PrivateAddress>() {
            return true;
        }
        source = error.source();
    }
    false
}

/// Whether `url`'s host may be fetched (any, with `private`).
fn allowed(url: &url::Url, private: bool) -> bool {
    private || url.host().is_some_and(|host| allowed_host(&host))
}

/// Where the `redirects`th redirect, to `location`, leads from `url`: an
/// HTTP(S) URL whose host may be fetched, within [`MAX_REDIRECTS`].
fn next_hop(
    url: &url::Url,
    location: &str,
    redirects: usize,
    private: bool,
) -> Result<url::Url, Problem> {
    let next = url
        .join(location)
        .ok()
        .filter(|next| matches!(next.scheme(), "http" | "https") && redirects <= MAX_REDIRECTS)
        .ok_or(failed(
            "the .torrent link made too many redirects, or one off HTTP",
        ))?;
    if allowed(&next, private) {
        Ok(next)
    } else {
        Err(PRIVATE)
    }
}

/// GET `url` and read it as a `.torrent`, or as the magnet it redirects to.
/// The request leaves through the engine's HTTP client, so only as its egress
/// allows (`--proxy`, `--bind-interface`, `--bind-address`), or not at all.
pub(crate) async fn fetch(engine: &Engine, url: &str) -> Result<Link, Problem> {
    let mut url = url::Url::parse(url).map_err(|_| crate::api::BAD_LINK)?;
    if !matches!(url.scheme(), "http" | "https") || url.host().is_none() {
        return Err(crate::api::BAD_LINK);
    }
    // Credentials in the URL would be sent on; a link from a search result
    // never needs them.
    if !url.username().is_empty() || url.password().is_some() {
        return Err(crate::api::BAD_LINK);
    }
    let private = engine.config().fetch_private;
    if !allowed(&url, private) {
        return Err(PRIVATE);
    }
    let deadline = tokio::time::Instant::now() + FETCH_TIMEOUT;
    let _permit = tokio::time::timeout_at(deadline, FETCHES.acquire())
        .await
        .map_err(|_| failed("too many .torrent fetches at once; try again"))?
        .map_err(|_| failed("fetching .torrent files is shut down"))?;
    let client = engine.http_client().map_err(|error| {
        tracing::warn!(%error, "no HTTP client for .torrent links");
        failed("this server cannot fetch .torrent links over its configured network path")
    })?;
    // The client follows no redirects: each is checked here, so the chain
    // stays on HTTP(S) and a magnet ends it.
    let mut redirects = 0;
    let mut response = loop {
        let response = client
            .get(url.clone())
            .timeout(deadline.saturating_duration_since(tokio::time::Instant::now()))
            .header(header::ACCEPT, "application/x-bittorrent, */*;q=0.1")
            .send()
            .await
            .map_err(|error| {
                if refused(&error) {
                    return PRIVATE;
                }
                failed(if error.is_timeout() {
                    "the .torrent link did not answer in time"
                } else {
                    "the .torrent link could not be reached"
                })
            })?;
        if !response.status().is_redirection() {
            break response;
        }
        let location = response
            .headers()
            .get(header::LOCATION)
            .and_then(|value| value.to_str().ok())
            .ok_or(failed("the .torrent link redirected nowhere"))?;
        if location.starts_with("magnet:") {
            return crate::api::remote_link(location);
        }
        redirects += 1;
        url = next_hop(&url, location, redirects, private)?;
    };
    if !response.status().is_success() {
        return Err(failed("the .torrent link answered with an error status"));
    }
    let too_large = || failed("the .torrent link is larger than a .torrent file can be (16 MiB)");
    let length = response.content_length();
    if length.is_some_and(|n| n > MAX_TORRENT as u64) {
        return Err(too_large());
    }
    // Sized up front when the length is known, so the buffer never doubles
    // past the limit.
    let mut bytes = Vec::with_capacity(length.map_or(0, |n| n as usize));
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| failed("the .torrent download was cut short"))?
    {
        if bytes.len() + chunk.len() > MAX_TORRENT {
            return Err(too_large());
        }
        bytes.extend_from_slice(&chunk);
    }
    // A bencoded dictionary; an HTML login or error page is not one.
    if bytes.first() != Some(&b'd') {
        return Err(failed(
            "the .torrent link did not answer with a .torrent file",
        ));
    }
    Ok(Link::Torrent(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urls_are_recognised_by_scheme() {
        assert!(is_url("http://indexer.example/dl/1.torrent"));
        assert!(is_url("HTTPS://indexer.example/dl?id=1"));
        assert!(!is_url("magnet:?xt=urn:btih:00"));
        assert!(!is_url("ftp://indexer.example/a.torrent"));
        assert!(!is_url("http"));
    }

    /// Each redirect is checked as the first URL is: an indexer cannot send
    /// the fetch to loopback, the LAN or cloud metadata unless allowed.
    #[test]
    fn redirects_to_private_hosts_are_refused() {
        let from = url::Url::parse("https://indexer.example/dl/1").unwrap();
        for to in [
            "http://127.0.0.1:9117/api",
            "http://localhost/x",
            "http://169.254.169.254/latest/meta-data/",
            "http://[::ffff:192.168.1.1]/",
            "//10.0.0.1/a.torrent",
        ] {
            assert_eq!(next_hop(&from, to, 1, false), Err(PRIVATE), "{to}");
            assert!(
                next_hop(&from, to, 1, true).is_ok(),
                "allowed with --fetch-private: {to}"
            );
        }
        assert!(next_hop(&from, "/dl/2", 1, false).is_ok());
        assert!(next_hop(&from, "https://mirror.example/1", MAX_REDIRECTS, false).is_ok());
        assert!(next_hop(&from, "/dl/2", MAX_REDIRECTS + 1, true).is_err());
        assert!(next_hop(&from, "ftp://mirror.example/1", 1, true).is_err());
    }
}
