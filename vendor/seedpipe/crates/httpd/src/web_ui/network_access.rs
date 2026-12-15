//! Network access on the console's Settings page: the embedded server's HTTPS
//! listener, its certificate and the web origins it answers. The form takes a
//! private key, so it is offered over HTTPS and on the device itself only.

use axum::{
    Extension,
    extract::{Multipart, State},
    http::{StatusCode, header},
    response::{Html, IntoResponse, Redirect, Response},
};

use crate::{
    network_access::{MAX_PEM, NetworkAccessUpdate, unavailable},
    telemetry::ProfileName,
};

use super::{BrowserSession, Ui, settings, views::escape};

/// What a submit left to show on the page.
#[derive(Default)]
pub(super) struct Outcome {
    message: String,
    /// The rejected input, to correct instead of typing it again.
    rejected: Option<NetworkAccessUpdate>,
    failed: bool,
}

pub(super) async fn section(ui: &Ui, session: &BrowserSession, outcome: &Outcome) -> String {
    let Some(access) = ui
        .network_access
        .as_ref()
        .and_then(std::sync::Weak::upgrade)
    else {
        return String::new();
    };
    let view = access.view().await;
    let alert = |class: &str, text: &str| {
        format!(
            r#"<p class="alert {class} alert-soft" role="status">{}</p>"#,
            escape(text)
        )
    };
    let mut status = match (outcome.message.as_str(), outcome.failed) {
        ("", _) => String::new(),
        (text, true) => alert("alert-error", text),
        (text, false) => alert("alert-success", text),
    };
    if let Some(error) = &view.error {
        status += &alert("alert-warning", error);
    }
    let connection = match &view.https_url {
        Some(url) => format!(
            r#"<p class="text-sm">Server URL for web apps: <code class="break-all" translate="no">{0}</code> · <a class="link" href="{0}/ui/settings#network-access">Open HTTPS settings</a></p>"#,
            escape(url),
        ),
        None => r#"<p class="text-sm">HTTPS is off.</p>"#.into(),
    };
    let expiry = view.certificate_expires.map_or_else(String::new, |date| {
        format!(
            r#"<p class="text-sm">Certificate expires {} (UTC).</p>"#,
            escape(&date)
        )
    });
    let form = if session.secure || session.loopback {
        let (enabled, hostname, port, origins) = match &outcome.rejected {
            Some(input) => (input.enabled, &input.hostname, input.port, &input.origins),
            None => (view.enabled, &view.hostname, view.port, &view.origins),
        };
        let checked = |on: bool| if on { " checked" } else { "" };
        // User text goes in last, so none of it is taken for a placeholder.
        include_str!("assets/network-access.html")
            .replace("{{enabled}}", checked(enabled))
            .replace("{{port}}", &port.to_string())
            .replace("{{hostname}}", &escape(hostname))
            .replace("{{origins}}", &escape(&origins.join("\n")))
    } else {
        r#"<p class="text-sm text-base-content/75">This page came over plain HTTP, so it does not take a private key. Use Network access in the TV app’s Settings, or open the HTTPS settings once HTTPS is on.</p>"#.into()
    };
    format!(
        r#"<div id="network-access" class="flex scroll-mt-6 flex-col gap-4 border-t border-base-300 pt-4">
        <h3 class="text-lg font-semibold">Network access</h3>{status}{connection}{expiry}{form}</div>"#,
    )
}

pub(super) async fn save(
    State(ui): State<Ui>,
    Extension(session): Extension<BrowserSession>,
    profile: Option<Extension<ProfileName>>,
    form: Multipart,
) -> Response {
    let Some(access) = ui
        .network_access
        .as_ref()
        .and_then(std::sync::Weak::upgrade)
    else {
        return unavailable();
    };
    if !session.secure && !session.loopback {
        return StatusCode::FORBIDDEN.into_response();
    }
    let (message, rejected) = match read_form(form).await {
        Ok(input) => {
            let typed = NetworkAccessUpdate {
                certificate: String::new(),
                key: String::new(),
                ..input.clone()
            };
            match access.update(input).await {
                Ok(view) if session.secure => return moved(view.https_url, &session.host),
                Ok(_) => {
                    let outcome = Outcome {
                        message: "Network settings saved.".into(),
                        ..Outcome::default()
                    };
                    return settings::render_page(&ui, &session, profile, &outcome).await;
                }
                Err(error) => (error, Some(typed)),
            }
        }
        Err(error) => (error, None),
    };
    let outcome = Outcome {
        message,
        rejected,
        failed: true,
    };
    let page = settings::render_page(&ui, &session, profile, &outcome).await;
    (StatusCode::UNPROCESSABLE_ENTITY, page).into_response()
}

/// The answer to a change made over HTTPS, which may have moved or closed the
/// listener it came through. The page's `form-action 'self'` blocks a redirect
/// to another origin, so a new address is a link.
fn moved(https_url: Option<String>, host: &str) -> Response {
    let body = match https_url {
        Some(url) if url.strip_prefix("https://") == Some(host) => {
            return Redirect::to("/ui/settings#network-access").into_response();
        }
        Some(url) => format!(
            r#"<p>Network settings saved.</p><p><a href="{}/ui/settings#network-access">Open HTTPS settings</a></p>"#,
            escape(&url),
        ),
        None => "<p>Network settings saved.</p><p>HTTPS is off. Open the console again from the TV’s Phone screen.</p>".into(),
    };
    let page = format!(
        r#"<!doctype html><html lang="en"><meta charset="utf-8"><meta name="viewport" content="width=device-width"><title>Settings · seedpipe</title>{body}</html>"#
    );
    ([(header::CACHE_CONTROL, "no-store")], Html(page)).into_response()
}

async fn read_form(mut form: Multipart) -> Result<NetworkAccessUpdate, String> {
    let bad_form = "Could not read the settings form.";
    let mut settings = NetworkAccessUpdate::default();
    while let Some(field) = form.next_field().await.map_err(|_| bad_form)? {
        let name = field.name().ok_or(bad_form)?.to_owned();
        let data = field.bytes().await.map_err(|_| bad_form)?;
        if data.len() > MAX_PEM {
            return Err("Each PEM file must be at most 64 KiB.".into());
        }
        let value =
            String::from_utf8(data.to_vec()).map_err(|_| "Use PEM files encoded as text.")?;
        match name.as_str() {
            "enabled" => settings.enabled = true,
            "hostname" => settings.hostname = value,
            "port" => {
                settings.port = value
                    .parse()
                    .map_err(|_| "Enter an HTTPS port from 1 to 65535.")?
            }
            "origins" => {
                settings.origins = value
                    .lines()
                    .map(str::trim)
                    .filter(|line| !line.is_empty())
                    .map(str::to_owned)
                    .collect();
            }
            "certificate" => settings.certificate = value,
            "key" => settings.key = value,
            _ => {}
        }
    }
    Ok(settings)
}
