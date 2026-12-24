//! Engine settings on the console's Settings page: cache, peers, port, DHT, UPnP,
//! NAT-PMP, stall timeout and rate limits. They are saved in the store and take
//! effect when the engine next starts; the rate limits apply at once. A host
//! that can restart its engine in place (`seedpipe serve`, the Android TV app)
//! passes a [`Restart`] hook, and the form offers "Save and restart".
//!
//! The form carries the values it showed as hidden `orig_*` inputs, and a save
//! changes only the fields edited since: one the TV app or the API changed
//! meanwhile keeps its new value.

use std::fmt::Write;

use axum::{
    Form,
    extract::{Query, State, rejection::FormRejection},
    response::Response,
};
use seedpipe_engine::{
    CACHE_MIB_RANGE, EngineConfig, EngineSettings, Locked, PEERS_RANGE, RATE_KIB_RANGE,
    STALL_TIMEOUT_RANGE,
};
use serde::Deserialize;

use crate::settings_api::SettingsPatch;

use super::{Ui, actions, views};

/// Raw form fields: blank numbers mean "default"; an unchecked box is absent.
#[derive(Clone, Default)]
pub(super) struct EngineInput {
    cache_mib: String,
    cache_burst_mib: String,
    peers: String,
    bt_port: String,
    stall_timeout_secs: String,
    download_limit_kib: String,
    upload_limit_kib: String,
    dht: Option<String>,
    public_trackers: Option<String>,
    upnp: Option<String>,
    natpmp: Option<String>,
    update_check: Option<String>,
}

#[derive(Deserialize)]
pub(super) struct SaveQuery {
    #[serde(default)]
    restart: bool,
}

impl EngineInput {
    /// The fields of a submitted form whose names start with `prefix`, and
    /// whether there was any. A box is on when sent with a value: a checked
    /// one sends "on", its hidden `orig_*` twin "on" or "".
    fn from_pairs(pairs: &[(String, String)], prefix: &str) -> (Self, bool) {
        let mut input = Self::default();
        let mut any = false;
        for (name, value) in pairs {
            let Some(name) = name.strip_prefix(prefix) else {
                continue;
            };
            let text = value.clone();
            let on = (!value.is_empty()).then(|| value.clone());
            match name {
                "cache_mib" => input.cache_mib = text,
                "cache_burst_mib" => input.cache_burst_mib = text,
                "peers" => input.peers = text,
                "bt_port" => input.bt_port = text,
                "stall_timeout_secs" => input.stall_timeout_secs = text,
                "download_limit_kib" => input.download_limit_kib = text,
                "upload_limit_kib" => input.upload_limit_kib = text,
                "dht" => input.dht = on,
                "public_trackers" => input.public_trackers = on,
                "upnp" => input.upnp = on,
                "natpmp" => input.natpmp = on,
                "update_check" => input.update_check = on,
                _ => continue,
            }
            any = true;
        }
        (input, any)
    }

    /// Every field by its API name, as the form sends it: a number's text
    /// (trimmed), a box's "on" or "".
    fn fields(&self) -> [(&'static str, &str); 12] {
        let on = |value: &Option<String>| if value.is_some() { "on" } else { "" };
        [
            ("cache_mib", self.cache_mib.trim()),
            ("cache_burst_mib", self.cache_burst_mib.trim()),
            ("peers", self.peers.trim()),
            ("bt_port", self.bt_port.trim()),
            ("dht", on(&self.dht)),
            ("public_trackers", on(&self.public_trackers)),
            ("upnp", on(&self.upnp)),
            ("natpmp", on(&self.natpmp)),
            ("stall_timeout_secs", self.stall_timeout_secs.trim()),
            ("download_limit_kib", self.download_limit_kib.trim()),
            ("upload_limit_kib", self.upload_limit_kib.trim()),
            ("update_check", on(&self.update_check)),
        ]
    }

    /// The fields that differ from `shown`, by API name.
    fn changed_from(&self, shown: &Self) -> Vec<&'static str> {
        self.fields()
            .into_iter()
            .zip(shown.fields())
            .filter(|(new, old)| new.1 != old.1)
            .map(|((name, _), _)| name)
            .collect()
    }

    /// What the form shows for `saved`. A field a launch option fixes shows
    /// that value (`defaults` has it), not one saved before it was fixed.
    fn from_saved(saved: &EngineSettings, defaults: &EngineConfig, locked: Locked) -> Self {
        let mut saved = *saved;
        saved.drop_locked(locked);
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

    /// The settings to save. The numbers launch options lock are not even read:
    /// they never apply. Saving drops the locked switches and checks the ranges
    /// ([`SettingsService::update_blocking`](crate::SettingsService::update_blocking)).
    fn parse(&self, locked: Locked) -> Result<EngineSettings, String> {
        fn number<T: std::str::FromStr>(
            locked: bool,
            text: &str,
            what: &str,
        ) -> Result<Option<T>, String> {
            match text.trim() {
                "" => Ok(None),
                _ if locked => Ok(None),
                value => value
                    .parse()
                    .map(Some)
                    .map_err(|_| format!("{what} must be a whole number.")),
            }
        }
        Ok(EngineSettings {
            cache_mib: number(locked.cache, &self.cache_mib, "Memory cache")?,
            cache_burst_mib: number(locked.cache_burst, &self.cache_burst_mib, "Cache burst")?,
            peers: number(locked.peers, &self.peers, "Peers per torrent")?,
            bt_port: number(
                locked.bt_port,
                &self.bt_port,
                "BitTorrent port (0 to 65535)",
            )?,
            stall_timeout_secs: number(
                locked.stall_timeout,
                &self.stall_timeout_secs,
                "Stall timeout",
            )?,
            download_limit_kib: number(
                locked.download_limit,
                &self.download_limit_kib,
                "Download limit",
            )?,
            upload_limit_kib: number(locked.upload_limit, &self.upload_limit_kib, "Upload limit")?,
            dht: Some(self.dht.is_some()),
            public_trackers: Some(self.public_trackers.is_some()),
            upnp: Some(self.upnp.is_some()),
            natpmp: Some(self.natpmp.is_some()),
            update_check: Some(self.update_check.is_some()),
        })
    }
}

pub(super) async fn section(ui: &Ui, profile: Option<&str>) -> String {
    let saved = ui.engine_settings.saved().await;
    let settings = &ui.engine_settings;
    let input = EngineInput::from_saved(&saved, settings.defaults(), settings.locked());
    form(ui, profile, &input, &input, &saved, "", false)
}

pub(super) async fn save(
    State(ui): State<Ui>,
    Query(query): Query<SaveQuery>,
    profile: Option<axum::Extension<crate::telemetry::ProfileName>>,
    pairs: Result<Form<Vec<(String, String)>>, FormRejection>,
) -> Response {
    let profile = profile.map(|axum::Extension(name)| name.0);
    let settings = &ui.engine_settings;
    let saved = settings.saved().await;
    let Ok(Form(pairs)) = pairs else {
        let input = EngineInput::from_saved(&saved, settings.defaults(), settings.locked());
        return patch(form(
            &ui,
            profile,
            &input,
            &input,
            &saved,
            "Could not read the settings form.",
            true,
        ));
    };
    let (input, _) = EngineInput::from_pairs(&pairs, "");
    // A form without the values it showed (one posted by a script) replaces
    // every field, as it always did.
    let (shown, has_shown) = EngineInput::from_pairs(&pairs, "orig_");
    let new = match input.parse(settings.locked()) {
        Ok(new) => new,
        Err(error) => return patch(form(&ui, profile, &input, &shown, &saved, &error, true)),
    };
    let changed = if has_shown {
        input.changed_from(&shown)
    } else {
        EngineSettings::names().to_vec()
    };
    let new = SettingsPatch::of(new, |field| changed.contains(&field));
    let new = match settings.merge(&ui.engine, new).await {
        Ok(new) => new,
        Err(error) => {
            return patch(form(
                &ui,
                profile,
                &input,
                &shown,
                &saved,
                &error.message(),
                true,
            ));
        }
    };
    let input = EngineInput::from_saved(&new, settings.defaults(), settings.locked());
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
    patch(form(&ui, profile, &input, &input, &new, message, false))
}

fn patch(html: String) -> Response {
    actions::patches(html, None)
}

/// The form with `input` in its fields and `shown` as the values they started
/// from: after an error, the user's edits stay edits.
fn form(
    ui: &Ui,
    profile: Option<&str>,
    input: &EngineInput,
    shown: &EngineInput,
    saved: &EngineSettings,
    message: &str,
    failed: bool,
) -> String {
    let settings = &ui.engine_settings;
    let defaults = settings.defaults();
    let locked = settings.locked();
    // What the engine runs with now, for the "Running" hints: every field is set.
    let running = settings.running(&ui.engine);
    let mib = |value: Option<u32>| u64::from(value.unwrap_or_default()) << 20;
    let running_port = running.bt_port.unwrap_or_default();
    // The most this host allows: a start clamps larger saved values to it.
    let limits = settings.limits();
    // The peer port could not be bound at start: the engine runs outbound-only.
    let listen_error = ui.engine.listen_error();
    let failed_port = ui.engine.config().listen.map(|a| a.port());
    // The rows that are saved but not running yet.
    let pending = settings.pending(&ui.engine, saved);
    let persisted = settings.persisted();
    let disabled = |locked: bool| {
        if locked || !persisted {
            " disabled"
        } else {
            ""
        }
    };
    let pending = |id: &str, live: bool| {
        // A live field applied as it was saved: never waiting for a restart.
        if !live && pending.contains(&id) {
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
            pending = pending(id, live),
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
            pending = pending(id, live),
            checked = if checked { " checked" } else { "" },
            disabled = disabled(is_locked),
            state = if checked { "On" } else { "Off" },
        )
    };
    let in_field = |value: &str| value.trim().parse::<u64>().unwrap_or(0);
    let mut fields = String::new();
    fields.push_str(&number(
        "cache_mib",
        "Memory cache for video data",
        &input.cache_mib,
        format!("{} MiB (auto)", defaults.cache_bytes >> 20),
        (
            u64::from(*CACHE_MIB_RANGE.start()),
            // Never below a value already saved, so the form still submits.
            u64::from(limits.cache_mib.max(*CACHE_MIB_RANGE.start()))
                .max(in_field(&input.cache_mib)),
        ),
        "MiB",
        format!(
            "How far ahead seedpipe can buffer. More smooths out slow peers but uses more RAM.{}",
            lock_note(locked.cache, "--cache")
        ),
        views::bytes(mib(running.cache_mib)),
        locked.cache,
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
        burst(mib(running.cache_burst_mib), mib(running.cache_mib)),
        locked.cache_burst,
        false,
    ));
    fields.push_str(&number(
        "peers",
        "Peers per torrent",
        &input.peers,
        defaults.peer_target.to_string(),
        (
            u64::from(*PEERS_RANGE.start()),
            // Never below a value already saved, so the form still submits.
            u64::from(limits.peers.max(*PEERS_RANGE.start())).max(in_field(&input.peers)),
        ),
        "peers",
        format!(
            "Connected peers to aim for.{}",
            lock_note(locked.peers, "--peers")
        ),
        running.peers.unwrap_or_default().to_string(),
        locked.peers,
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
        if running_port == 0 {
            "not listening".to_owned()
        } else {
            running_port.to_string()
        },
        locked.bt_port,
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
        format!("{} seconds", running.stall_timeout_secs.unwrap_or_default()),
        locked.stall_timeout,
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
            u64::from(running.download_limit_kib.unwrap_or_default()) << 10,
            locked.download_limit,
            "--download-limit",
            "Most seedpipe downloads per second, over all torrents. Blocks a stream needs right away are let through first.",
        ),
        (
            "upload_limit_kib",
            "Upload limit",
            &input.upload_limit_kib,
            defaults.upload_limit,
            u64::from(running.upload_limit_kib.unwrap_or_default()) << 10,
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
            values(
                locked.dht,
                on_off(defaults.dht),
                on_off(running.dht.unwrap_or_default())
            ),
        ),
        locked.dht,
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
                on_off(running.public_trackers.unwrap_or_default())
            ),
        ),
        locked.public_trackers,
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
            values(
                locked.upnp,
                on_off(defaults.upnp),
                on_off(running.upnp.unwrap_or_default())
            ),
        ),
        locked.upnp,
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
            values(locked.natpmp, on_off(defaults.natpmp), on_off(running.natpmp.unwrap_or_default())),
        ),
        locked.natpmp,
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
                on_off(running.update_check.unwrap_or_default())
            ),
        ),
        locked.update_check,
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
        if running_port == 0 {
            format!(
                r#"<div id="engine-not-listening" role="status" class="alert alert-warning alert-soft text-sm"><span>Not listening for peers: BitTorrent port {port} could not be bound ({error}), nor any other. Other peers cannot connect to seedpipe. It still connects out over TCP and asks trackers for peers (announcing port 0){dht}. {fix}</span></div>"#,
                dht = if running.dht == Some(true) { " and the DHT" } else { "" },
            )
        } else {
            format!(
                r#"<div id="engine-port-fallback" role="status" class="alert alert-warning alert-soft text-sm"><span>BitTorrent port {port} could not be bound ({error}), so seedpipe listens on port {fallback} until it restarts. Peers can still connect in, but a router forward or firewall rule for port {port} does not reach it. {fix}</span></div>"#,
                fallback = running_port,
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
    let mut shown_fields = String::new();
    for (id, value) in shown.fields() {
        let _ = write!(
            shown_fields,
            r#"<input type="hidden" name="orig_{id}" value="{}">"#,
            views::escape(value)
        );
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
  {shown_fields}{not_listening}<div class="grid gap-x-6 gap-y-2 sm:grid-cols-2">{fields}</div>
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
    fn parse_drops_locked_fields_and_reads_blanks_as_default() {
        let input = EngineInput {
            cache_mib: " 96 ".into(),
            cache_burst_mib: "0".into(),
            peers: "0".into(),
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
        let parsed = input.parse(locked).unwrap();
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

    /// A value saved before a launch option fixed the field is not shown: the
    /// disabled control then says what runs.
    #[test]
    fn a_locked_field_shows_the_launch_value() {
        let saved = EngineSettings {
            upload_limit_kib: Some(256),
            download_limit_kib: Some(128),
            dht: Some(true),
            ..EngineSettings::default()
        };
        let launched = EngineConfig {
            dht: false,
            upload_limit: 512 << 10,
            ..EngineConfig::default()
        };
        let locked = Locked {
            dht: true,
            upload_limit: true,
            ..Locked::default()
        };
        let input = EngineInput::from_saved(&saved, &launched, locked);
        assert_eq!(input.upload_limit_kib, "", "its placeholder is what runs");
        assert!(input.dht.is_none(), "off at launch");
        assert_eq!(input.download_limit_kib, "128", "not locked");
    }

    fn pairs(form: &str) -> Vec<(String, String)> {
        form.split('&')
            .filter_map(|pair| pair.split_once('='))
            .map(|(name, value)| (name.to_owned(), value.to_owned()))
            .collect()
    }

    /// A save changes only what was edited since the form was rendered, so a
    /// field another client saved meanwhile keeps its value.
    #[test]
    fn only_fields_edited_since_render_change() {
        let shown = EngineInput::from_saved(
            &EngineSettings {
                cache_mib: Some(96),
                upload_limit_kib: Some(64),
                ..EngineSettings::default()
            },
            &EngineConfig {
                dht: true,
                upnp: false,
                ..EngineConfig::default()
            },
            Locked::default(),
        );
        let mut form = String::new();
        for (id, value) in shown.fields() {
            let _ = write!(form, "orig_{id}={value}&");
        }
        // Peers typed, the cache's text padded, DHT switched off, UPnP on.
        form.push_str("cache_mib= 96 &peers=40&upload_limit_kib=64&upnp=on&public_trackers=on&natpmp=on&update_check=on");
        let pairs = pairs(&form);
        let (input, _) = EngineInput::from_pairs(&pairs, "");
        let (orig, has_orig) = EngineInput::from_pairs(&pairs, "orig_");
        assert!(has_orig);
        assert_eq!(input.changed_from(&orig), ["peers", "dht", "upnp"]);
        let new = SettingsPatch::of(input.parse(Locked::default()).unwrap(), |field| {
            input.changed_from(&orig).contains(&field)
        });
        // Since the form was rendered, another client set the upload limit and the cache.
        let saved = EngineSettings {
            cache_mib: Some(128),
            upload_limit_kib: Some(256),
            ..EngineSettings::default()
        };
        let merged = new.onto(saved);
        assert_eq!(merged.cache_mib, Some(128), "not edited here");
        assert_eq!(merged.upload_limit_kib, Some(256), "not edited here");
        assert_eq!(merged.peers, Some(40));
        assert_eq!(merged.dht, Some(false));
        assert_eq!(merged.upnp, Some(true));
        assert_eq!(merged.natpmp, None, "unchanged: still the default");
    }

    #[test]
    fn a_form_without_orig_fields_says_so() {
        let (input, any) = EngineInput::from_pairs(&pairs("cache_mib=96&dht=on"), "orig_");
        assert!(!any);
        assert!(input.dht.is_none());
        let (input, any) = EngineInput::from_pairs(&pairs("orig_dht=&colour=red"), "");
        assert!(!any, "orig_ fields and unknown names are not form fields");
        assert!(input.dht.is_none());
    }

    #[test]
    fn parse_rejects_bad_numbers() {
        let bad = |field: fn(&mut EngineInput)| {
            let mut input = EngineInput::default();
            field(&mut input);
            input.parse(Locked::default())
        };
        assert!(bad(|i| i.cache_mib = "lots".into()).is_err());
        assert!(bad(|i| i.peers = "1.5".into()).is_err());
        assert!(bad(|i| i.bt_port = "70000".into()).is_err());
        assert!(bad(|i| i.upload_limit_kib = "-1".into()).is_err());
        // Ranges are checked as every client's are, when saved.
        assert!(bad(|i| i.cache_mib = "8".into()).is_ok());
    }
}
