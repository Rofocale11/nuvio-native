//! The update check: about once a day the daemon asks GitHub which seedpipe
//! release is the latest, so the web console, `GET /api/v1/status` and the TV
//! app can say when a newer one is out. Nothing is downloaded or installed:
//! the answer is a version number, and the link shown is built here from it.
//!
//! One request, `GET https://api.github.com/repos/lieranderl/seedpipe/releases/latest`,
//! a few minutes after start and then once a day (sooner after a failure). It
//! leaves through the engine's egress like tracker announces, with seedpipe's
//! User-Agent, and carries nothing about the library. `/releases/latest` skips
//! drafts and prereleases, so release candidates are never offered. The switch
//! is `EngineConfig::update_check` (`--no-update-check`, or the saved engine
//! setting); off, nothing is sent and nothing is reported as available.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::http::header;
use serde_json::{Value, json};

/// The GitHub repository releases are published to.
pub const REPOSITORY: &str = "lieranderl/seedpipe";

/// The latest-release endpoint (drafts and prereleases excluded).
const LATEST: &str = "https://api.github.com/repos/lieranderl/seedpipe/releases/latest";

/// The first check waits this long after start: short-lived daemons (tests,
/// one-off runs) send nothing, and a TV that just booted is not slowed down.
const FIRST_DELAY: Duration = Duration::from_secs(3 * 60);
/// Between successful checks.
const PERIOD: Duration = Duration::from_secs(24 * 60 * 60);
/// After a failed check, then doubled each failure up to [`PERIOD`].
const RETRY: Duration = Duration::from_secs(60 * 60);
/// How long one request may take.
const TIMEOUT: Duration = Duration::from_secs(20);
/// The most of an answer read: a release with long notes is tens of KiB.
const MAX_BODY: usize = 1 << 20;

/// A release newer than this build.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Release {
    /// Its version, such as `0.3.0`.
    pub version: String,
    /// Its page on GitHub, built from the version.
    pub url: String,
}

impl Release {
    fn of(version: &str) -> Self {
        Self {
            version: version.to_owned(),
            url: release_url(version),
        }
    }
}

/// The check's HTTP client for an engine configured as `cfg`: out through its
/// egress (`--proxy`, `--bind-*`), as tracker announces go, following no
/// redirects. An error when this build or system cannot send HTTP that way.
pub fn client(cfg: &seedpipe_engine::EngineConfig) -> std::io::Result<reqwest::Client> {
    seedpipe_engine::http_client_for(cfg)?
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(std::io::Error::other)
}

/// The GitHub page of release `version`.
pub fn release_url(version: &str) -> String {
    format!("https://github.com/{REPOSITORY}/releases/tag/v{version}")
}

#[derive(Default)]
struct State {
    /// The latest release GitHub named, valid and checked.
    latest: Option<String>,
    checked_at: Option<SystemTime>,
    /// Why the last check failed; cleared by a successful one.
    error: Option<String>,
}

struct Inner {
    enabled: AtomicBool,
    state: Mutex<State>,
    /// Wakes a checker that waits while the check is off.
    turned_on: tokio::sync::Notify,
}

/// The update check's state, shared by the checker task and every surface that
/// reports it. Cheap to clone. Lives as long as the daemon, across engine
/// restarts: [`set_enabled`](Self::set_enabled) follows the saved setting.
#[derive(Clone)]
pub struct UpdateCheck {
    inner: Arc<Inner>,
}

impl UpdateCheck {
    /// A check, on or off, that has not run yet.
    pub fn new(enabled: bool) -> Self {
        Self {
            inner: Arc::new(Inner {
                enabled: AtomicBool::new(enabled),
                state: Mutex::default(),
                turned_on: tokio::sync::Notify::new(),
            }),
        }
    }

    /// Turn the check on or off (the engine restarted with a changed setting).
    pub fn set_enabled(&self, enabled: bool) {
        if !self.inner.enabled.swap(enabled, Ordering::Relaxed) && enabled {
            self.inner.turned_on.notify_one();
        }
    }

    pub fn enabled(&self) -> bool {
        self.inner.enabled.load(Ordering::Relaxed)
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.inner
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The release to offer: the latest one, when the check is on and it is
    /// newer than this build.
    pub fn available(&self) -> Option<Release> {
        if !self.enabled() {
            return None;
        }
        let latest = self.state().latest.clone()?;
        newer(&latest, seedpipe_types::build::VERSION).then(|| Release::of(&latest))
    }

    /// The `update` object of `GET /api/v1/status`.
    pub fn status(&self) -> Value {
        let enabled = self.enabled();
        let state = self.state();
        let available = enabled
            && state
                .latest
                .as_deref()
                .is_some_and(|latest| newer(latest, seedpipe_types::build::VERSION));
        json!({
            "enabled": enabled,
            "latest": state.latest,
            "available": available,
            "url": state.latest.as_deref().map(release_url),
            "checked_at_unix_ms": state.checked_at.map(unix_ms),
            "error": state.error,
        })
    }

    /// Record a check that named `latest` (tests; the checker records its own).
    pub fn record(&self, latest: &str) {
        let mut state = self.state();
        state.latest = Some(latest.to_owned());
        state.checked_at = Some(SystemTime::now());
        state.error = None;
    }

    /// The check cannot run at all (no HTTP client over the configured
    /// network path): reported as its error, so it does not look pending.
    pub fn unavailable(&self, why: String) {
        self.failed(why);
    }

    fn failed(&self, why: String) {
        let mut state = self.state();
        state.checked_at = Some(SystemTime::now());
        state.error = Some(why);
    }

    /// Check with `client` now and then, for as long as the runtime runs.
    /// `client` must follow no redirects it was not asked to.
    pub fn spawn(&self, client: reqwest::Client) -> tokio::task::JoinHandle<()> {
        let check = self.clone();
        tokio::spawn(async move { check.run(client).await })
    }

    async fn run(self, client: reqwest::Client) {
        tokio::time::sleep(FIRST_DELAY).await;
        let mut retry = RETRY;
        loop {
            if !self.enabled() {
                self.inner.turned_on.notified().await;
                continue;
            }
            let wait = match latest(&client).await {
                Ok(version) => {
                    tracing::debug!(%version, "latest seedpipe release");
                    self.record(&version);
                    retry = RETRY;
                    PERIOD
                }
                Err(why) => {
                    tracing::info!(%why, "update check failed");
                    self.failed(why);
                    let wait = retry;
                    retry = (retry * 2).min(PERIOD);
                    wait
                }
            };
            tokio::time::sleep(wait).await;
        }
    }
}

fn unix_ms(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// Ask GitHub for the latest release's version.
async fn latest(client: &reqwest::Client) -> Result<String, String> {
    let mut response = client
        .get(LATEST)
        .timeout(TIMEOUT)
        .header(header::ACCEPT, "application/vnd.github+json")
        .header("x-github-api-version", "2022-11-28")
        .send()
        .await
        .map_err(|error| {
            if error.is_timeout() {
                "GitHub did not answer in time".to_owned()
            } else {
                "GitHub could not be reached".to_owned()
            }
        })?;
    if !response.status().is_success() {
        return Err(format!("GitHub answered {}", response.status().as_u16()));
    }
    if response
        .content_length()
        .is_some_and(|n| n > MAX_BODY as u64)
    {
        return Err("GitHub's answer is too large".to_owned());
    }
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| "GitHub's answer was cut off".to_owned())?
    {
        if body.len() + chunk.len() > MAX_BODY {
            return Err("GitHub's answer is too large".to_owned());
        }
        body.extend_from_slice(&chunk);
    }
    parse_latest(&body).ok_or_else(|| "GitHub's answer names no release".to_owned())
}

/// The version of a `/releases/latest` answer: its tag without the `v`, when
/// it is a published release with a version seedpipe uses.
fn parse_latest(body: &[u8]) -> Option<String> {
    let release: Value = serde_json::from_slice(body).ok()?;
    if release["draft"].as_bool() == Some(true) || release["prerelease"].as_bool() == Some(true) {
        return None;
    }
    let tag = release["tag_name"].as_str()?;
    let version = tag.strip_prefix('v').unwrap_or(tag);
    parse_version(version)?;
    Some(version.to_owned())
}

/// `MAJOR.MINOR.PATCH` or `MAJOR.MINOR.PATCH-rc.N` (the only versions
/// seedpipe releases, see docs/release.md), as a sortable key: a release sorts
/// after its candidates.
fn parse_version(version: &str) -> Option<(u32, u32, u32, u32)> {
    if version.len() > 32 {
        return None;
    }
    let (core, rc) = match version.split_once("-rc.") {
        Some((core, rc)) => (core, Some(number(rc)?)),
        None => (version, None),
    };
    let mut parts = core.split('.');
    let key = (
        number(parts.next()?)?,
        number(parts.next()?)?,
        number(parts.next()?)?,
        rc.unwrap_or(u32::MAX),
    );
    parts.next().is_none().then_some(key)
}

fn number(text: &str) -> Option<u32> {
    if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    text.parse().ok()
}

/// Whether `candidate` is a later version than `current`. Either one
/// unparseable: no.
pub fn newer(candidate: &str, current: &str) -> bool {
    matches!((parse_version(candidate), parse_version(current)), (Some(a), Some(b)) if a > b)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_order_as_releases_do() {
        assert!(newer("0.3.0", "0.1.0"));
        assert!(newer("0.10.0", "0.9.9"), "numerically, not as text");
        assert!(newer("1.0.0", "0.99.99"));
        assert!(
            newer("0.3.0", "0.3.0-rc.2"),
            "a release after its candidates"
        );
        assert!(newer("0.3.0-rc.2", "0.3.0-rc.1"));
        assert!(!newer("0.3.0", "0.3.0"));
        assert!(!newer("0.2.9", "0.3.0"));
        assert!(!newer("0.3.0-rc.1", "0.3.0"));
        for bad in [
            "",
            "0.3",
            "0.3.0.1",
            "v0.3.0",
            "0.3.0-beta",
            "0.3.x",
            "+1.0.0",
            "0.3.0-rc.",
        ] {
            assert!(!newer(bad, "0.1.0"), "{bad:?}");
            assert!(!newer("9.9.9", bad), "{bad:?}");
        }
    }

    #[test]
    fn answers_are_read_strictly() {
        let release = br#"{"tag_name":"v0.3.0","draft":false,"prerelease":false,"html_url":"https://evil.example/"}"#;
        assert_eq!(parse_latest(release).as_deref(), Some("0.3.0"));
        assert_eq!(
            parse_latest(br#"{"tag_name":"0.4.1"}"#).as_deref(),
            Some("0.4.1")
        );
        assert_eq!(
            parse_latest(br#"{"tag_name":"v0.3.0","prerelease":true}"#),
            None
        );
        assert_eq!(parse_latest(br#"{"tag_name":"v0.3.0","draft":true}"#), None);
        assert_eq!(parse_latest(br#"{"tag_name":"v0.3.0<script>"}"#), None);
        assert_eq!(parse_latest(br#"{"message":"Not Found"}"#), None);
        assert_eq!(parse_latest(b"not json"), None);
    }

    #[test]
    fn the_link_is_built_not_taken() {
        assert_eq!(
            Release::of("0.3.0").url,
            "https://github.com/lieranderl/seedpipe/releases/tag/v0.3.0"
        );
        assert!(LATEST.contains(REPOSITORY));
    }

    #[test]
    fn only_a_newer_release_is_offered_and_only_while_on() {
        let check = UpdateCheck::new(true);
        assert_eq!(check.available(), None, "not checked yet");
        assert_eq!(check.status()["checked_at_unix_ms"], Value::Null);
        check.record(seedpipe_types::build::VERSION);
        assert_eq!(check.available(), None, "this very version");
        assert_eq!(check.status()["available"], false);
        check.record("999.0.0");
        assert_eq!(check.available(), Some(Release::of("999.0.0")));
        let status = check.status();
        assert_eq!(status["available"], true);
        assert_eq!(status["latest"], "999.0.0");
        assert_eq!(status["url"], release_url("999.0.0"));
        assert!(
            status["checked_at_unix_ms"]
                .as_u64()
                .is_some_and(|ms| ms > 0)
        );
        check.set_enabled(false);
        assert_eq!(check.available(), None);
        assert_eq!(check.status()["available"], false);
        assert_eq!(check.status()["enabled"], false);
        check.failed("GitHub answered 403".to_owned());
        check.set_enabled(true);
        assert_eq!(check.status()["error"], "GitHub answered 403");
        assert_eq!(
            check.available(),
            Some(Release::of("999.0.0")),
            "a failure keeps the last answer"
        );
    }

    /// The checker sends nothing while off, and checks once turned on.
    #[tokio::test(start_paused = true)]
    async fn the_checker_waits_while_off() {
        let check = UpdateCheck::new(false);
        // A client that cannot connect anywhere: a check records a failure.
        let client = seedpipe_engine::http_client()
            .proxy(reqwest::Proxy::all("http://127.0.0.1:9").unwrap_or_else(|_| unreachable!()))
            .build()
            .unwrap_or_default();
        let task = check.spawn(client);
        tokio::time::sleep(FIRST_DELAY + Duration::from_secs(60)).await;
        assert_eq!(
            check.status()["checked_at_unix_ms"],
            Value::Null,
            "nothing sent while off"
        );
        check.set_enabled(true);
        // Longer than TIMEOUT: on Windows a refused connection takes a while,
        // and the request may end by timing out.
        let deadline = tokio::time::Instant::now() + TIMEOUT * 3;
        while tokio::time::Instant::now() < deadline {
            if !check.status()["error"].is_null() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(!check.status()["error"].is_null(), "{}", check.status());
        task.abort();
    }
}
