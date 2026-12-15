use std::sync::Arc;

use axum::{
    Extension, Form,
    extract::{State, rejection::FormRejection},
    http::header,
    response::{Html, IntoResponse, Response},
};
use seedpipe_engine::{DEFAULT_PREBUFFER_SECS, MetaStore};
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;

use super::{BrowserSession, Ui, actions, views};
use crate::{MAX_PLAYBACK_TTL_SECS, telemetry::ProfileName};

const SETTINGS_KEY: &str = "web_ui_playback_settings_v1";
const MAX_MINUTES: u16 = (MAX_PLAYBACK_TTL_SECS / 60) as u16;
/// Upper bound of the console's buffer-before-play setting, in seconds.
pub(super) const MAX_PREBUFFER_SECS: u8 = 60;

#[derive(Clone, Deserialize, Serialize)]
struct PlaybackSettings {
    origin: Option<String>,
    ttl_minutes: u16,
    /// Seconds of video the console buffers before it offers the link; 0 turns
    /// buffering off. Absent in settings saved before it existed.
    #[serde(default = "default_prebuffer_secs")]
    prebuffer_secs: u8,
}

fn default_prebuffer_secs() -> u8 {
    DEFAULT_PREBUFFER_SECS as u8
}

impl Default for PlaybackSettings {
    fn default() -> Self {
        Self {
            origin: None,
            ttl_minutes: 240,
            prebuffer_secs: default_prebuffer_secs(),
        }
    }
}

/// What playback links from the console use.
pub(super) struct Playback {
    pub origin: String,
    pub ttl_secs: u64,
    /// Seconds to buffer before play; 0 means do not buffer.
    pub prebuffer_secs: u8,
}

#[derive(Deserialize)]
pub(super) struct SettingsInput {
    origin: String,
    ttl_minutes: String,
    /// Optional so older forms and API clients that only send the first two
    /// fields keep the saved value.
    #[serde(default)]
    prebuffer_secs: Option<String>,
}

impl SettingsInput {
    fn validate(&self, current: u8) -> Result<PlaybackSettings, String> {
        let origin = match self.origin.trim() {
            "" => None,
            value => Some(parse_web_playback_origin(value)?),
        };
        let ttl_minutes = self
            .ttl_minutes
            .parse::<u16>()
            .ok()
            .filter(|value| (1..=MAX_MINUTES).contains(value))
            .ok_or_else(|| format!("Link lifetime must be between 1 and {MAX_MINUTES} minutes."))?;
        let prebuffer_secs = match self.prebuffer_secs.as_deref().map(str::trim) {
            None => current,
            Some(value) => value
                .parse::<u8>()
                .ok()
                .filter(|value| *value <= MAX_PREBUFFER_SECS)
                .ok_or_else(|| {
                    format!(
                        "Buffer before play must be between 0 and {MAX_PREBUFFER_SECS} seconds."
                    )
                })?,
        };
        Ok(PlaybackSettings {
            origin,
            ttl_minutes,
            prebuffer_secs,
        })
    }
}

impl From<&PlaybackSettings> for SettingsInput {
    fn from(value: &PlaybackSettings) -> Self {
        Self {
            origin: value.origin.clone().unwrap_or_default(),
            ttl_minutes: value.ttl_minutes.to_string(),
            prebuffer_secs: Some(value.prebuffer_secs.to_string()),
        }
    }
}

pub fn parse_web_playback_origin(input: &str) -> Result<String, String> {
    let error = "Enter an HTTP(S) origin with no path, query, credentials or fragment.";
    let url = url::Url::parse(input).map_err(|_| error.to_owned())?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.path() != "/"
        || url.query().is_some()
        || url.fragment().is_some()
        || url.as_str().len() > 2048
    {
        return Err(error.to_owned());
    }
    Ok(url.origin().ascii_serialization())
}

#[derive(Clone)]
pub(super) struct Settings {
    values: Arc<Mutex<PlaybackSettings>>,
    default_origin: Option<Arc<str>>,
    store: Option<Arc<dyn MetaStore>>,
    /// Kept answering the playback origin's host without a token.
    hosts: crate::PlaybackHosts,
}

impl Settings {
    pub async fn load(
        default_origin: Option<String>,
        store: Option<Arc<dyn MetaStore>>,
        hosts: crate::PlaybackHosts,
    ) -> Self {
        let mut values = PlaybackSettings::default();
        if let Some(store) = store.clone() {
            match read_saved(store).await {
                Ok(Some(saved)) => values = saved,
                Ok(None) => {}
                Err(error) => {
                    tracing::warn!(%error, "could not load browser settings; using defaults")
                }
            }
        }
        let settings = Self {
            values: Arc::new(Mutex::new(values)),
            default_origin: default_origin.map(Arc::from),
            store,
            hosts,
        };
        settings.publish_origin(&*settings.values.lock().await);
        settings
    }

    /// Let tokenless playback answer the origin links are given under (the
    /// browser's own origin, when none is set, already passes the Host check).
    fn publish_origin(&self, values: &PlaybackSettings) {
        self.hosts
            .set_console_origin(values.origin.as_deref().or(self.default_origin.as_deref()));
    }

    pub async fn playback(&self, browser_origin: &str) -> Playback {
        let values = self.values.lock().await;
        let origin = values
            .origin
            .as_deref()
            .unwrap_or_else(|| self.fallback_origin(browser_origin));
        Playback {
            origin: origin.to_owned(),
            ttl_secs: u64::from(values.ttl_minutes) * 60,
            prebuffer_secs: values.prebuffer_secs,
        }
    }

    pub async fn prebuffer_secs(&self) -> u8 {
        self.values.lock().await.prebuffer_secs
    }

    fn fallback_origin<'a>(&'a self, browser_origin: &'a str) -> &'a str {
        self.default_origin.as_deref().unwrap_or(browser_origin)
    }

    async fn update(&self, values: PlaybackSettings) -> Result<(), String> {
        let settings = self.clone();
        // Once saving starts, finishing it must not depend on the request remaining open.
        tokio::spawn(async move {
            let mut current = settings.values.lock().await;
            if let Some(store) = settings.store.clone() {
                let bytes = serde_json::to_vec(&values).map_err(|error| error.to_string())?;
                tokio::task::spawn_blocking(move || store.put_value(SETTINGS_KEY, &bytes))
                    .await
                    .map_err(|error| error.to_string())?
                    .map_err(|error| error.to_string())?;
            }
            settings.publish_origin(&values);
            *current = values;
            Ok(())
        })
        .await
        .map_err(|error| error.to_string())?
    }
}

async fn read_saved(store: Arc<dyn MetaStore>) -> Result<Option<PlaybackSettings>, String> {
    let bytes = tokio::task::spawn_blocking(move || store.get_value(SETTINGS_KEY))
        .await
        .map_err(|error| error.to_string())?
        .map_err(|error| error.to_string())?;
    bytes
        .map(|bytes| {
            let saved = serde_json::from_slice::<PlaybackSettings>(&bytes)
                .map_err(|error| error.to_string())?;
            SettingsInput::from(&saved).validate(saved.prebuffer_secs)
        })
        .transpose()
}

pub(super) async fn page(
    State(ui): State<Ui>,
    Extension(session): Extension<BrowserSession>,
    profile: Option<Extension<ProfileName>>,
) -> Response {
    render_page(
        &ui,
        &session,
        profile,
        &super::network_access::Outcome::default(),
    )
    .await
}

pub(super) async fn render_page(
    ui: &Ui,
    session: &BrowserSession,
    profile: Option<Extension<ProfileName>>,
    network: &super::network_access::Outcome,
) -> Response {
    let input = SettingsInput::from(&*ui.settings.values.lock().await);
    let form = form(&ui.settings, &session.link_origin, &input, "", false);
    let effective =
        super::engine_settings::section(ui, profile.map(|Extension(name)| name.0)).await;
    let body = include_str!("assets/settings.html")
        .replace("{{form}}", &form)
        .replace("{{effective}}", &effective)
        .replace("{{access}}", &access(ui, ui.settings.store.is_some()))
        .replace(
            "{{network_access}}",
            &super::network_access::section(ui, session, network).await,
        )
        .replace(
            "{{about}}",
            &about(
                ui.update.as_ref(),
                ui.engine_settings.persisted() && !ui.engine_settings.locked().update_check,
            ),
        );
    (
        [(header::CACHE_CONTROL, "no-store")],
        Html(views::layout(
            views::Page::Settings,
            ui.session_key.is_some(),
            &body,
        )),
    )
        .into_response()
}

pub(super) async fn save(
    State(ui): State<Ui>,
    Extension(session): Extension<BrowserSession>,
    input: Result<Form<SettingsInput>, FormRejection>,
) -> Response {
    let current = ui.settings.values.lock().await.prebuffer_secs;
    let (input, message, failed) = match input {
        Ok(Form(input)) => match input.validate(current) {
            Ok(values) => match ui.settings.update(values.clone()).await {
                Ok(()) => (
                    SettingsInput::from(&values),
                    "Playback settings saved.".into(),
                    false,
                ),
                Err(error) => {
                    tracing::warn!(%error, "could not save browser settings");
                    (
                        input,
                        "Could not save the settings. Try again.".into(),
                        true,
                    )
                }
            },
            Err(error) => (input, error, true),
        },
        Err(_) => {
            let values = ui.settings.values.lock().await;
            (
                SettingsInput::from(&*values),
                "Could not read the settings form.".into(),
                true,
            )
        }
    };
    actions::patches(
        form(&ui.settings, &session.link_origin, &input, &message, failed),
        None,
    )
}

fn form(
    settings: &Settings,
    browser_origin: &str,
    input: &SettingsInput,
    message: &str,
    failed: bool,
) -> String {
    let hint = if settings.store.is_some() {
        "Changes apply to newly generated console links and are saved across restarts."
    } else {
        "Changes apply to newly generated console links and reset when the daemon restarts."
    };
    include_str!("assets/settings-form.html")
        .replace("{{hint}}", hint)
        .replace("{{maximum}}", &MAX_MINUTES.to_string())
        .replace("{{message}}", &views::message(message, failed))
        .replace(
            "{{fallback}}",
            &views::escape(settings.fallback_origin(browser_origin)),
        )
        .replace("{{origin}}", &views::escape(&input.origin))
        .replace("{{ttl}}", &views::escape(&input.ttl_minutes))
        .replace("{{prebuffer_max}}", &MAX_PREBUFFER_SECS.to_string())
        .replace(
            "{{prebuffer_default}}",
            &default_prebuffer_secs().to_string(),
        )
        .replace(
            "{{ttl_default}}",
            &PlaybackSettings::default().ttl_minutes.to_string(),
        )
        .replace("{{prebuffer}}", &prebuffer_value(input))
}

/// The slider's value: the submitted number when it is one (so a rejected form
/// keeps it), else the default. Only digits ever reach the page's signal JSON.
fn prebuffer_value(input: &SettingsInput) -> String {
    input
        .prebuffer_secs
        .as_deref()
        .and_then(|value| value.trim().parse::<u8>().ok())
        .unwrap_or_else(default_prebuffer_secs)
        .to_string()
}

/// The project's public home, for links to its license and privacy notice.
/// None until it is published; the About section then names them as text.
const REPOSITORY_URL: Option<&str> = Some("https://github.com/lieranderl/seedpipe");

/// The About section: this build, whether a newer one is out (with `update`,
/// the daemon's check; `changeable` when Network & cache can turn it on) and
/// the terms it ships under.
fn about(update: Option<&crate::update::UpdateCheck>, changeable: bool) -> String {
    use seedpipe_types::build;
    let value = |text: Option<&str>| match text {
        Some(text) => format!(
            r#"<span class="font-mono" translate="no">{}</span>"#,
            views::escape(text)
        ),
        None => "not recorded".to_owned(),
    };
    let document = |label: &str, file: &str| match REPOSITORY_URL {
        Some(url) => format!(
            r#"<a class="link" href="{}/blob/main/{file}" rel="noopener" translate="no">{}</a>"#,
            views::escape(url),
            views::escape(label)
        ),
        None => format!(r#"<span translate="no">{}</span>"#, views::escape(label)),
    };
    format!(
        r#"<dl class="grid gap-x-6 gap-y-3 text-sm sm:grid-cols-[max-content_1fr]">
  <dt class="text-base-content/75">Version</dt><dd>{version}</dd>{updates}
  <dt class="text-base-content/75">Commit</dt><dd>{commit}</dd>
  <dt class="text-base-content/75">Commit date</dt><dd>{date}</dd>
  <dt class="text-base-content/75">License</dt><dd>{license}</dd>
  <dt class="text-base-content/75">Privacy</dt><dd><span>The developers collect no personal data.</span> {privacy}</dd>
</dl>"#,
        version = value(Some(build::VERSION)),
        updates = update.map_or_else(String::new, |check| {
            format!(
                r#"
  <dt class="text-base-content/75">Updates</dt><dd>{}</dd>"#,
                updates(
                    &check.status(),
                    crate::auth::unix_seconds().unwrap_or_default(),
                    changeable
                )
            )
        }),
        commit = value(build::COMMIT),
        date = value(build::DATE),
        license = document("Apache-2.0", "LICENSE"),
        privacy = document("PRIVACY.md", "PRIVACY.md"),
    )
}

/// What the update check last found, from its `status` (as in
/// `GET /api/v1/status`) at `now` (Unix seconds): a newer release, a failed
/// check, up to date, not checked yet, or off. Off, it points to the switch
/// only when `changeable` (saved settings, and no launch option fixes it).
fn updates(status: &serde_json::Value, now: u64, changeable: bool) -> String {
    if status["enabled"] != true {
        return if changeable {
            r##"<span>Off. Turn it on in</span> <a class="link" href="#daemon-settings-heading">Network &amp; cache</a>."##
        } else {
            "<span>Off.</span>"
        }
        .to_owned();
    }
    if status["available"] == true
        && let (Some(latest), Some(url)) = (status["latest"].as_str(), status["url"].as_str())
    {
        return format!(
            r#"<span>seedpipe <span class="font-mono" translate="no">{}</span> is available.</span> <a class="link" href="{}" target="_blank" rel="noopener noreferrer">What's new</a>"#,
            views::escape(latest),
            views::escape(url)
        );
    }
    if let Some(error) = status["error"].as_str() {
        return format!(
            "<span>The last check failed: {}</span>",
            views::escape(error)
        );
    }
    match status["checked_at_unix_ms"].as_u64() {
        Some(checked) => format!(
            "<span>Up to date.</span> <span>{}</span>",
            checked_ago(now.saturating_sub(checked / 1000))
        ),
        None => "<span>Not checked yet.</span>".to_owned(),
    }
}

/// When a check `secs` ago ran, coarsely.
fn checked_ago(secs: u64) -> String {
    let (n, unit) = match secs {
        0..60 => return "Checked just now.".to_owned(),
        60..3600 => (secs / 60, "minute"),
        3600..86400 => (secs / 3600, "hour"),
        _ => (secs / 86400, "day"),
    };
    let plural = if n == 1 { "" } else { "s" };
    format!("Checked {n} {unit}{plural} ago.")
}

fn access(ui: &Ui, persisted: bool) -> String {
    let (token, token_text) = if ui.session_key.is_some() {
        (
            "alert-info",
            "Management token is <strong>on</strong>. Sign-in is required and playback links are signed and expire.",
        )
    } else {
        (
            "alert-warning",
            "Management token is <strong>off</strong>. Anyone who can reach this console can manage it; links do not expire. Start the daemon with <kbd class=\"kbd kbd-xs\">--token</kbd> to require sign-in.",
        )
    };
    // The session key is kept in the store, so sign-ins outlive a restart with
    // the same token; a new token ends them all.
    let sessions = if persisted {
        "Sign-ins survive restarts until the token changes."
    } else {
        "Sign-ins end when the daemon restarts."
    };
    let console = match (ui.lan, ui.session_key.is_some()) {
        (true, _) => format!(
            "Open to devices on your local network (IP addresses only), with sign-in. {sessions}"
        ),
        (false, true) => format!("This computer only (loopback), with sign-in. {sessions}"),
        (false, false) => "This computer only (loopback).".to_owned(),
    };
    let saved = if persisted {
        "Yes. Torrents, resume positions and these settings survive restarts."
    } else {
        "No. Persistence is off, so the library and these settings reset when the daemon restarts."
    };
    format!(
        r#"<div role="status" class="alert alert-soft {token}"><span>{token_text}</span></div>
<dl class="grid gap-x-6 gap-y-3 text-sm sm:grid-cols-[max-content_1fr]">
  <dt class="text-base-content/75">Web console</dt><dd>{console}</dd>
  <dt class="text-base-content/75">Saves library</dt><dd>{saved}</dd>
</dl>"#
    )
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    /// The About section's Updates row says what the check last found.
    #[test]
    fn the_updates_row_shows_each_state() {
        let status = |enabled: bool,
                      latest: Option<&str>,
                      available: bool,
                      checked: Option<u64>,
                      error: Option<&str>| {
            json!({
                "enabled": enabled,
                "latest": latest,
                "available": available,
                "url": latest.map(crate::update::release_url),
                "checked_at_unix_ms": checked,
                "error": error,
            })
        };
        let now = 1_000_000;
        // Every state reads in Russian too.
        let rows = [
            status(false, None, false, None, None),
            status(true, Some("9.0.0"), true, Some(now * 1000), None),
            status(
                true,
                None,
                false,
                Some(now * 1000),
                Some("GitHub's answer is too large"),
            ),
            status(
                true,
                None,
                false,
                Some(now * 1000),
                Some("GitHub answered 503"),
            ),
            status(true, None, false, None, None),
            status(true, Some("0.0.1"), false, Some(now * 1000), None),
            status(true, Some("0.0.1"), false, Some((now - 120) * 1000), None),
            status(true, Some("0.0.1"), false, Some((now - 3600) * 1000), None),
            status(
                true,
                Some("0.0.1"),
                false,
                Some((now - 5 * 86400) * 1000),
                None,
            ),
        ];
        for row in rows {
            let html = super::updates(&row, now, true);
            assert_eq!(
                crate::i18n::untranslated(&html, &["seedpipe"]),
                Vec::<String>::new(),
                "{html}"
            );
        }
        let failed = super::updates(
            &status(
                true,
                None,
                false,
                None,
                Some("GitHub's answer is too large"),
            ),
            now,
            true,
        );
        assert_eq!(
            crate::i18n::html(&failed),
            "<span>Последняя проверка не удалась: Ответ GitHub слишком большой</span>"
        );
        let ago = super::updates(
            &status(
                true,
                Some("0.0.1"),
                false,
                Some((now - 3 * 3600) * 1000),
                None,
            ),
            now,
            true,
        );
        assert!(
            crate::i18n::html(&ago).contains("Проверено 3 часа назад."),
            "{ago}"
        );
        assert_eq!(
            super::updates(
                &status(false, Some("9.0.0"), false, Some(now * 1000), None),
                now,
                true
            ),
            r##"<span>Off. Turn it on in</span> <a class="link" href="#daemon-settings-heading">Network &amp; cache</a>."##
        );
        assert_eq!(
            super::updates(
                &status(
                    true,
                    Some("9.0.0"),
                    true,
                    Some(now * 1000),
                    Some("GitHub answered 503")
                ),
                now,
                true
            ),
            r#"<span>seedpipe <span class="font-mono" translate="no">9.0.0</span> is available.</span> <a class="link" href="https://github.com/lieranderl/seedpipe/releases/tag/v9.0.0" target="_blank" rel="noopener noreferrer">What's new</a>"#
        );
        assert_eq!(
            super::updates(
                &status(
                    true,
                    None,
                    false,
                    Some(now * 1000),
                    Some("GitHub's <answer>")
                ),
                now,
                true
            ),
            "<span>The last check failed: GitHub&#39;s &lt;answer&gt;</span>"
        );
        assert_eq!(
            super::updates(&status(true, None, false, None, None), now, true),
            "<span>Not checked yet.</span>"
        );
        // Off, and set at launch or without saved settings: no pointer to a
        // switch that cannot turn it on.
        assert_eq!(
            super::updates(&status(false, None, false, None, None), now, false),
            "<span>Off.</span>"
        );
        let checked = |ago: u64| {
            super::updates(
                &status(true, Some("0.0.1"), false, Some((now - ago) * 1000), None),
                now,
                true,
            )
        };
        assert_eq!(
            checked(5),
            "<span>Up to date.</span> <span>Checked just now.</span>"
        );
        assert_eq!(
            checked(60),
            "<span>Up to date.</span> <span>Checked 1 minute ago.</span>"
        );
        assert_eq!(
            checked(3 * 3600 + 5),
            "<span>Up to date.</span> <span>Checked 3 hours ago.</span>"
        );
        assert_eq!(
            checked(2 * 86400),
            "<span>Up to date.</span> <span>Checked 2 days ago.</span>"
        );
    }
}
