//! Engine settings on the console's Settings page: cache, peers, port, DHT, UPnP,
//! NAT-PMP, stall timeout and rate limits. They are saved in the store and take
//! effect when the engine next starts; the rate limits apply at once. A host
//! that can restart its engine in place (`seedpipe serve`, the Android TV app)
//! passes a [`Restart`] hook, and the form offers "Save and restart".

use std::fmt::Write;

use axum::{
    Form,
    extract::{Query, State, rejection::FormRejection},
    response::Response,
};
use seedpipe_engine::{
    CACHE_MIB_RANGE, Engine, EngineConfig, EngineSettings, Locked, PEERS_RANGE, RATE_KIB_RANGE,
    STALL_TIMEOUT_RANGE,
};
use serde::Deserialize;

use super::{Ui, actions, views};
use crate::settings_api::SaveError;

/// Raw form fields: blank numbers mean "default"; an unchecked box is absent.
#[derive(Default, Deserialize)]
pub(super) struct EngineInput {
    #[serde(default)]
    cache_mib: String,
    #[serde(default)]
    cache_burst_mib: String,
    #[serde(default)]
    peers: String,
    #[serde(default)]
    bt_port: String,
    #[serde(default)]
    stall_timeout_secs: String,
    #[serde(default)]
    download_limit_kib: String,
    #[serde(default)]
    upload_limit_kib: String,
    #[serde(default)]
    dht: Option<String>,
    #[serde(default)]
    public_trackers: Option<String>,
    #[serde(default)]
    upnp: Option<String>,
    #[serde(default)]
    natpmp: Option<String>,
    #[serde(default)]
    update_check: Option<String>,
}

#[derive(Deserialize)]
pub(super) struct SaveQuery {
    #[serde(default)]
    restart: bool,
}

impl EngineInput {
    fn from_saved(saved: &EngineSettings, defaults: &EngineConfig) -> Self {
        let text = |value: Option<String>| value.unwrap_or_default();
        let on = |value: bool| value.then(|| "on".to_owned());
        Self {
            cache_mib: text(saved.cache_mib.map(|v| v.to_string())),
            cache_burst_mib: text(saved.cache_burst_mib.map(|v| v.to_string())),
            peers: text(saved.peers.map(|v| v.to_string())),
            bt_port: text(saved.bt_port.map(|v| v.to_string())),
            stall_timeout_secs: text(saved.stall_timeout_secs.map(|v| v.to_string())),
            download_limit_kib: text(saved.download_limit_kib.map(|v| v.to_string())),
            upload_limit_kib: text(saved.upload_limit_kib.map(|v| v.to_string())),
            dht: on(saved.dht.unwrap_or(defaults.dht)),
            public_trackers: on(saved.public_trackers.unwrap_or(defaults.public_trackers)),
            upnp: on(saved.upnp.unwrap_or(defaults.upnp)),
            natpmp: on(saved.natpmp.unwrap_or(defaults.natpmp)),
            update_check: on(saved.update_check.unwrap_or(defaults.update_check)),
        }
    }

    /// The settings to save. Fields that launch options lock keep their saved value.
    fn parse(&self, previous: &EngineSettings, locked: Locked) -> Result<EngineSettings, String> {
        fn number<T: std::str::FromStr>(text: &str, what: &str) -> Result<Option<T>, String> {
            match text.trim() {
                "" => Ok(None),
                value => value
                    .parse()
                    .map(Some)
                    .map_err(|_| format!("{what} must be a whole number.")),
            }
        }
        // Locked fields never apply; the service drops them on save.
        fn keep<T>(locked: bool, _previous: Option<T>, new: Option<T>) -> Option<T> {
            if locked { None } else { new }
        }
        let settings = EngineSettings {
            cache_mib: keep(
                locked.cache,
                previous.cache_mib,
                number(&self.cache_mib, "Memory cache")?,
            ),
            cache_burst_mib: keep(
                locked.cache_burst,
                previous.cache_burst_mib,
                number(&self.cache_burst_mib, "Cache burst")?,
            ),
            peers: keep(
                locked.peers,
                previous.peers,
                number(&self.peers, "Peers per torrent")?,
            ),
            bt_port: keep(
                locked.bt_port,
                previous.bt_port,
                number(&self.bt_port, "BitTorrent port (0 to 65535)")?,
            ),
            stall_timeout_secs: keep(
                locked.stall_timeout,
                previous.stall_timeout_secs,
                number(&self.stall_timeout_secs, "Stall timeout")?,
            ),
            dht: keep(locked.dht, previous.dht, Some(self.dht.is_some())),
            public_trackers: keep(
                locked.public_trackers,
                previous.public_trackers,
                Some(self.public_trackers.is_some()),
            ),
            upnp: keep(locked.upnp, previous.upnp, Some(self.upnp.is_some())),
            natpmp: keep(locked.natpmp, previous.natpmp, Some(self.natpmp.is_some())),
            update_check: keep(
                locked.update_check,
                previous.update_check,
                Some(self.update_check.is_some()),
            ),
            download_limit_kib: keep(
                locked.download_limit,
                previous.download_limit_kib,
                number(&self.download_limit_kib, "Download limit")?,
            ),
            upload_limit_kib: keep(
                locked.upload_limit,
                previous.upload_limit_kib,
                number(&self.upload_limit_kib, "Upload limit")?,
            ),
        };
        settings.validate()?;
        Ok(settings)
    }
}

pub(super) async fn section(ui: &Ui, profile: Option<&str>) -> String {
    let saved = ui.engine_settings.saved().await;
    let input = EngineInput::from_saved(&saved, ui.engine_settings.defaults());
    form(ui, profile, &input, &saved, "", false)
}

pub(super) async fn save(
    State(ui): State<Ui>,
    Query(query): Query<SaveQuery>,
    profile: Option<axum::Extension<crate::telemetry::ProfileName>>,
    input: Result<Form<EngineInput>, FormRejection>,
) -> Response {
    let profile = profile.map(|axum::Extension(name)| name.0);
    let settings = &ui.engine_settings;
    let saved = settings.saved().await;
    let Ok(Form(input)) = input else {
        let input = EngineInput::from_saved(&saved, settings.defaults());
        return patch(form(
            &ui,
            profile,
            &input,
            &saved,
            "Could not read the settings form.",
            true,
        ));
    };
    let new = match input.parse(&saved, settings.locked()) {
        Ok(new) => new,
        Err(error) => return patch(form(&ui, profile, &input, &saved, &error, true)),
    };
    let failure = match settings.save(new).await {
        Ok(()) => None,
        Err(SaveError::NoStore) => {
            Some("Persistence is off, so engine settings cannot be saved.".to_owned())
        }
        Err(SaveError::Invalid(error)) => Some(error),
        Err(SaveError::Store(error)) => {
            tracing::warn!(%error, "could not save engine settings");
            Some("Could not save the settings. Try again.".to_owned())
        }
    };
    if let Some(message) = failure {
        return patch(form(&ui, profile, &input, &saved, &message, true));
    }
    settings.apply_now(&ui.engine, &settings.saved().await);
    let input = EngineInput::from_saved(&new, settings.defaults());
    let message = match (settings.can_restart(), query.restart) {
        (true, true) => {
            // A repeated click must not tear the engine down again as it comes up.
            if ui.claim_restart() {
                settings.restart();
                "Saved. Restarting the engine; this page reloads in a few seconds."
            } else {
                "Saved. A restart is already under way; restart again in a few seconds to apply this change."
            }
        }
        (true, false) => "Saved. Restart the engine to apply.",
        (false, _) => "Saved. Restart seedpipe to apply.",
    };
    patch(form(&ui, profile, &input, &new, message, false))
}

fn patch(html: String) -> Response {
    actions::patches(html, None)
}

/// What the engine runs with now, for the "Running" hints.
struct Running {
    cache_bytes: u64,
    cache_burst_bytes: u64,
    peers: usize,
    bt_port: u16,
    dht: bool,
    public_trackers: bool,
    upnp: bool,
    natpmp: bool,
    update_check: bool,
    stall_secs: u64,
    download_limit: u64,
    upload_limit: u64,
}

impl Running {
    fn of(engine: &Engine) -> Self {
        let config = engine.config();
        let (download_limit, upload_limit) = engine.rate_limits();
        Self {
            download_limit,
            upload_limit,
            cache_bytes: config.cache_bytes,
            cache_burst_bytes: config.cache_burst_bytes,
            peers: config.peer_target,
            bt_port: engine.peer_port(),
            dht: config.dht,
            public_trackers: config.public_trackers,
            upnp: config.upnp,
            natpmp: config.natpmp,
            update_check: config.update_check,
            stall_secs: config.sched.stall_ladder[3] / 1_000_000,
        }
    }
}

fn form(
    ui: &Ui,
    profile: Option<&str>,
    input: &EngineInput,
    saved: &EngineSettings,
    message: &str,
    failed: bool,
) -> String {
    let settings = &ui.engine_settings;
    let defaults = settings.defaults();
    let locked = settings.locked();
    let running = Running {
        update_check: settings.update_check_running(&ui.engine),
        ..Running::of(&ui.engine)
    };
    // The peer port could not be bound at start: the engine runs outbound-only.
    let listen_error = ui.engine.listen_error();
    let failed_port = ui.engine.config().listen.map(|a| a.port());
    // What the next start will use, to flag rows that are saved but not running yet.
    let next = settings.next_config(saved);
    let persisted = settings.persisted();
    let disabled = |locked: bool| {
        if locked || !persisted {
            " disabled"
        } else {
            ""
        }
    };
    let pending = |differs: bool| {
        if differs {
            r#" <span class="badge badge-xs badge-info badge-soft">Saved · restart to apply</span>"#
        } else {
            ""
        }
    };
    let lock_note = |locked: bool, flag: &str| {
        if locked {
            format!(
                r#" Set by <kbd class="kbd kbd-xs">{flag}</kbd> at launch, so it cannot be changed here."#
            )
        } else {
            String::new()
        }
    };
    // A locked field cannot change here, so its badge says so instead of "Restart".
    let badge = |locked: bool, live: bool| {
        if locked {
            r#"<span class="badge badge-xs badge-ghost border-base-300">Set at launch</span>"#
        } else if live {
            r#"<span class="badge badge-xs badge-success badge-soft">Applies at once</span>"#
        } else {
            r#"<span class="badge badge-xs badge-warning badge-soft">Restart</span>"#
        }
    };
    // The default and running values, as text under the field rather than a faint
    // placeholder. A locked field's default is the launch value, so it shows only
    // what runs.
    let values = |locked: bool, default: &str, running: &str| {
        let default = if locked {
            String::new()
        } else {
            format!("Default: {} · ", views::escape(default))
        };
        format!(
            r#"<span class="block">{default}Running: {}</span>"#,
            views::escape(running)
        )
    };
    let number = |id: &str,
                  label: &str,
                  value: &str,
                  default: String,
                  range: (u64, u64),
                  unit: &str,
                  hint: String,
                  running: String,
                  is_locked: bool,
                  differs: bool,
                  live: bool| {
        format!(
            r#"<fieldset class="fieldset min-w-0">
  <label class="fieldset-legend" for="engine-{id}">{label} {badge}{pending}</label>
  <label class="input w-full">
    <input id="engine-{id}" name="{id}" class="grow" type="number" inputmode="numeric" min="{min}" max="{max}" step="1"
           value="{value}" placeholder="{placeholder}" aria-describedby="engine-{id}-hint"{disabled}>
    <span class="text-base-content/70">{unit}</span>
  </label>
  <p id="engine-{id}-hint" class="text-xs/normal text-base-content/72">{hint}{values}</p>
</fieldset>"#,
            badge = badge(is_locked, live),
            pending = pending(differs),
            min = range.0,
            max = range.1,
            value = views::escape(value),
            values = values(is_locked, &default, &running),
            disabled = disabled(is_locked),
            // A locked field is empty and disabled: show what runs, not "Default".
            placeholder = if is_locked {
                views::escape(&running)
            } else {
                "Default".to_owned()
            },
        )
    };
    // The On/Off text follows the switch through a signal; it is hidden from
    // screen readers, which announce the switch's own state.
    let toggle = |id: &str,
                  signal: &str,
                  label: &str,
                  checked: bool,
                  hint: String,
                  is_locked: bool,
                  differs: bool,
                  live: bool| {
        format!(
            r#"<fieldset class="fieldset min-w-0">
  <span class="fieldset-legend" id="engine-{id}-label">{label} {badge}{pending}</span>
  <label class="label cursor-pointer justify-start gap-3 text-base-content" for="engine-{id}">
    <input id="engine-{id}" name="{id}" type="checkbox" class="toggle toggle-primary"{checked}{disabled} aria-labelledby="engine-{id}-label" aria-describedby="engine-{id}-hint" data-bind="{signal}">
    <span aria-hidden="true" data-text="${signal} ? 'On' : 'Off'">{state}</span>
  </label>
  <p id="engine-{id}-hint" class="text-xs/normal text-base-content/72">{hint}</p>
</fieldset>"#,
            badge = badge(is_locked, live),
            pending = pending(differs),
            checked = if checked { " checked" } else { "" },
            disabled = disabled(is_locked),
            state = if checked { "On" } else { "Off" },
        )
    };
    let mut fields = String::new();
    fields.push_str(&number(
        "cache_mib",
        "Memory cache for video data",
        &input.cache_mib,
        format!("{} MiB (auto)", defaults.cache_bytes >> 20),
        (
            u64::from(*CACHE_MIB_RANGE.start()),
            u64::from(*CACHE_MIB_RANGE.end()),
        ),
        "MiB",
        format!(
            "How far ahead seedpipe can buffer. More smooths out slow peers but uses more RAM.{}",
            lock_note(locked.cache, "--cache")
        ),
        views::bytes(running.cache_bytes),
        locked.cache,
        next.cache_bytes != running.cache_bytes,
        false,
    ));
    // At or under the cache it never grows: off.
    let burst = |total: u64, cache: u64| {
        if total > cache {
            views::bytes(total)
        } else {
            "off".to_owned()
        }
    };
    fields.push_str(&number(
        "cache_burst_mib",
        "Cache burst while downloading flat out",
        &input.cache_burst_mib,
        burst(defaults.cache_burst_bytes, defaults.cache_bytes),
        (0, u64::from(*CACHE_MIB_RANGE.end())),
        "MiB",
        format!(
            "While a stream downloads as fast as peers send, the cache may grow to this in total, then shrinks back about 10 seconds after. Only as far as free memory allows. 0 turns it off.{}",
            lock_note(locked.cache_burst, "--cache-burst")
        ),
        burst(running.cache_burst_bytes, running.cache_bytes),
        locked.cache_burst,
        next.cache_burst_bytes != running.cache_burst_bytes,
        false,
    ));
    fields.push_str(&number(
        "peers",
        "Peers per torrent",
        &input.peers,
        defaults.peer_target.to_string(),
        (
            u64::from(*PEERS_RANGE.start()),
            u64::from(*PEERS_RANGE.end()),
        ),
        "peers",
        format!(
            "Connected peers to aim for.{}",
            lock_note(locked.peers, "--peers")
        ),
        running.peers.to_string(),
        locked.peers,
        next.peer_target != running.peers && !locked.peers,
        false,
    ));
    let default_port = defaults.listen.map_or(0, |a| a.port());
    fields.push_str(&number(
        "bt_port",
        "BitTorrent port",
        &input.bt_port,
        if default_port == 0 {
            "a free port".to_owned()
        } else {
            default_port.to_string()
        },
        (0, u64::from(u16::MAX)),
        "",
        format!(
            "Port peers connect to. 0 or blank picks a free port{}.{}",
            if persisted {
                " and keeps it across restarts while it stays free"
            } else {
                " at every start"
            },
            lock_note(locked.bt_port, "--bt-port")
        ),
        if running.bt_port == 0 {
            "not listening".to_owned()
        } else {
            running.bt_port.to_string()
        },
        locked.bt_port,
        // Restarting on the port that just failed would fail the same way.
        saved.bt_port.is_some_and(|p| {
            p != 0 && p != running.bt_port && !(listen_error.is_some() && Some(p) == failed_port)
        }) && !locked.bt_port,
        false,
    ));
    fields.push_str(&number(
        "stall_timeout_secs",
        "Stall timeout",
        &input.stall_timeout_secs,
        format!("{} seconds", defaults.sched.stall_ladder[3] / 1_000_000),
        (
            u64::from(*STALL_TIMEOUT_RANGE.start()),
            u64::from(*STALL_TIMEOUT_RANGE.end()),
        ),
        "seconds",
        format!(
            "A stream fails after waiting this long for data.{}",
            lock_note(locked.stall_timeout, "--stall-timeout")
        ),
        format!("{} seconds", running.stall_secs),
        locked.stall_timeout,
        next.sched.stall_ladder[3] / 1_000_000 != running.stall_secs,
        false,
    ));
    let rate = |bytes: u64| {
        if bytes == 0 {
            "none".to_owned()
        } else {
            format!("{} KiB/s", bytes.div_ceil(1024))
        }
    };
    for (id, label, value, default, running, is_locked, flag, what) in [
        (
            "download_limit_kib",
            "Download limit",
            &input.download_limit_kib,
            defaults.download_limit,
            running.download_limit,
            locked.download_limit,
            "--download-limit",
            "Most seedpipe downloads per second, over all torrents. Blocks a stream needs right away are let through first.",
        ),
        (
            "upload_limit_kib",
            "Upload limit",
            &input.upload_limit_kib,
            defaults.upload_limit,
            running.upload_limit,
            locked.upload_limit,
            "--upload-limit",
            "Most seedpipe uploads per second, over all torrents.",
        ),
    ] {
        fields.push_str(&number(
            id,
            label,
            value,
            rate(default),
            (0, u64::from(*RATE_KIB_RANGE.end())),
            "KiB/s",
            format!(
                "{what} 0 for none, else at least {} KiB/s.{}",
                RATE_KIB_RANGE.start(),
                lock_note(is_locked, flag)
            ),
            rate(running),
            is_locked,
            false,
            true,
        ));
    }
    let on_off = |on: bool| if on { "on" } else { "off" };
    fields.push_str(&toggle(
        "dht",
        "_engineDht",
        "DHT peer discovery",
        input.dht.is_some(),
        format!(
            "Find peers without trackers.{}{}",
            lock_note(locked.dht, "--no-dht"),
            values(locked.dht, on_off(defaults.dht), on_off(running.dht)),
        ),
        locked.dht,
        next.dht != running.dht,
        false,
    ));
    fields.push_str(&toggle(
        "public_trackers",
        "_enginePublicTrackers",
        "Public trackers",
        input.public_trackers.is_some(),
        format!(
            "Also ask a built-in list of public trackers for peers. Not while DHT is off, nor for private torrents once their file list is known.{}{}",
            lock_note(locked.public_trackers, "--no-public-trackers"),
            values(
                locked.public_trackers,
                on_off(defaults.public_trackers),
                on_off(running.public_trackers)
            ),
        ),
        locked.public_trackers,
        next.public_trackers != running.public_trackers,
        false,
    ));
    fields.push_str(&toggle(
        "upnp",
        "_engineUpnp",
        "UPnP port mapping",
        input.upnp.is_some(),
        format!(
            "Ask the router to forward the BitTorrent port so more peers can connect to you.{}{}",
            lock_note(locked.upnp, "--no-upnp"),
            values(locked.upnp, on_off(defaults.upnp), on_off(running.upnp)),
        ),
        locked.upnp,
        next.upnp != running.upnp,
        false,
    ));
    fields.push_str(&toggle(
        "natpmp",
        "_engineNatpmp",
        "NAT-PMP and PCP port mapping",
        input.natpmp.is_some(),
        format!(
            "Ask the router to forward the BitTorrent port over NAT-PMP or PCP: one small message per hour.{}{}",
            lock_note(locked.natpmp, "--no-natpmp"),
            values(locked.natpmp, on_off(defaults.natpmp), on_off(running.natpmp)),
        ),
        locked.natpmp,
        next.natpmp != running.natpmp,
        false,
    ));
    fields.push_str(&toggle(
        "update_check",
        "_engineUpdateCheck",
        "Check for updates",
        input.update_check.is_some(),
        format!(
            "Ask GitHub once a day whether a newer seedpipe is out, and say so here and on the TV. Nothing is downloaded or installed.{}{}",
            lock_note(locked.update_check, "--no-update-check"),
            values(
                locked.update_check,
                on_off(defaults.update_check),
                on_off(running.update_check)
            ),
        ),
        locked.update_check,
        // Applied as soon as it is saved: never waiting for a restart.
        false,
        true,
    ));
    let hint = match (persisted, settings.can_restart()) {
        (false, _) => {
            "Persistence is off, so these settings cannot be saved. Use launch options instead."
        }
        (true, true) => {
            "Saved on this device. They apply when the engine restarts; restarting stops playback for a few seconds."
        }
        (true, false) => {
            "Saved with the library. Launch options win over saved values. Restart seedpipe to apply."
        }
    };
    let not_listening = listen_error.map_or_else(String::new, |error| {
        // A port set at launch is locked here; only the launch option can change it.
        let fix = if locked.bt_port {
            r#"The port was set by <kbd class="kbd kbd-xs">--bt-port</kbd> at launch: change it there, or use 0 for a free one, and restart seedpipe."#
        } else {
            "Choose another port, or 0 for a free one, and restart."
        };
        let port = failed_port.unwrap_or_default();
        let error = views::escape(error);
        if running.bt_port == 0 {
            format!(
                r#"<div id="engine-not-listening" role="status" class="alert alert-warning alert-soft text-sm"><span>Not listening for peers: BitTorrent port {port} could not be bound ({error}), nor any other. Other peers cannot connect to seedpipe. It still connects out over TCP and asks trackers for peers (announcing port 0){dht}. {fix}</span></div>"#,
                dht = if running.dht { " and the DHT" } else { "" },
            )
        } else {
            format!(
                r#"<div id="engine-port-fallback" role="status" class="alert alert-warning alert-soft text-sm"><span>BitTorrent port {port} could not be bound ({error}), so seedpipe listens on port {fallback} until it restarts. Peers can still connect in, but a router forward or firewall rule for port {port} does not reach it. {fix}</span></div>"#,
                fallback = running.bt_port,
            )
        }
    });
    let mut buttons = String::new();
    if persisted {
        buttons.push_str(
            r#"<button type="submit" class="btn btn-primary" data-attr:disabled="$_engineSaving"
            data-text="$_engineSaving ? 'Saving…' : 'Save for next start'">Save for next start</button>"#,
        );
        if settings.can_restart() {
            buttons.push_str(
                // Its own fetch, so it needs its own indicator to disable both buttons.
                r#"<button type="button" class="btn btn-outline" data-indicator:_engine-saving data-attr:disabled="$_engineSaving"
            data-on:click="@post('/ui/settings/engine?restart=true', {contentType: 'form', selector: '#engine-settings', retryMaxCount: 0})">Save and restart</button>"#,
            );
        }
    }
    let message = if message.is_empty() {
        String::new()
    } else {
        let class = if failed { "text-error" } else { "text-success" };
        let reload = if !failed && message.starts_with("Saved. Restarting") {
            r#" data-init="setTimeout(() => location.reload(), 6000)""#
        } else {
            ""
        };
        format!(
            r#"<p id="engine-message" role="status" class="text-sm {class}"{reload}>{}</p>"#,
            views::escape(message)
        )
    };
    let mut html = String::new();
    let _ = write!(
        html,
        r#"<form id="engine-settings" class="flex flex-col gap-4" method="post" action="/ui/settings/engine"
      data-indicator:_engine-saving data-on:submit__prevent="@post('/ui/settings/engine', {{contentType: 'form', retryMaxCount: 0}})">
  <p class="text-sm text-base-content/75">Profile: <strong>{profile}</strong>. Leave a number blank to use the default.</p>
  {not_listening}<div class="grid gap-x-6 gap-y-2 sm:grid-cols-2">{fields}</div>
  <p class="text-sm text-base-content/75">{hint}</p>
  <div class="flex flex-wrap items-center gap-3">{buttons}{message}</div>
</form>"#,
        profile = views::escape(profile.unwrap_or("custom")),
    );
    html
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_keeps_locked_fields_and_reads_blanks_as_default() {
        let previous = EngineSettings {
            peers: Some(70),
            ..EngineSettings::default()
        };
        let input = EngineInput {
            cache_mib: " 96 ".into(),
            cache_burst_mib: "0".into(),
            peers: "10".into(),
            bt_port: String::new(),
            stall_timeout_secs: String::new(),
            download_limit_kib: "512".into(),
            upload_limit_kib: "64".into(),
            dht: Some("on".into()),
            public_trackers: None,
            upnp: None,
            natpmp: Some("on".into()),
            update_check: None,
        };
        let locked = Locked {
            peers: true,
            upload_limit: true,
            ..Locked::default()
        };
        let parsed = input.parse(&previous, locked).unwrap();
        assert_eq!(parsed.download_limit_kib, Some(512));
        assert_eq!(parsed.upload_limit_kib, None, "locked: never saved");
        assert_eq!(parsed.cache_mib, Some(96));
        assert_eq!(parsed.cache_burst_mib, Some(0), "0 turns the burst off");
        assert_eq!(parsed.peers, None, "locked: never saved");
        assert_eq!(parsed.bt_port, None);
        assert_eq!(parsed.dht, Some(true));
        assert_eq!(parsed.public_trackers, Some(false));
        assert_eq!(parsed.upnp, Some(false));
        assert_eq!(parsed.natpmp, Some(true));
    }

    #[test]
    fn parse_rejects_bad_numbers() {
        let bad = |field: fn(&mut EngineInput)| {
            let mut input = EngineInput::default();
            field(&mut input);
            input.parse(&EngineSettings::default(), Locked::default())
        };
        assert!(bad(|i| i.cache_mib = "lots".into()).is_err());
        assert!(bad(|i| i.cache_mib = "8".into()).is_err());
        assert!(bad(|i| i.cache_burst_mib = "8".into()).is_err());
        assert!(bad(|i| i.bt_port = "70000".into()).is_err());
        assert!(bad(|i| i.stall_timeout_secs = "5".into()).is_err());
        assert!(bad(|i| i.peers = "0".into()).is_err());
        assert!(bad(|i| i.download_limit_kib = "8".into()).is_err());
        assert!(bad(|i| i.upload_limit_kib = "-1".into()).is_err());
    }
}
