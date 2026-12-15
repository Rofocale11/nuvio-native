//! Settings for the embedded server's additional, authenticated HTTPS listener.

use std::{
    net::Ipv4Addr,
    sync::{Arc, OnceLock, Weak},
};

use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Request, State, rejection::JsonRejection},
    http::{StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::get,
};
use seedpipe_engine::MetaStore;
use serde::{Deserialize, Serialize};
use tokio::{
    net::TcpListener,
    sync::{Mutex, oneshot, watch},
    task::JoinHandle,
};
use tokio_rustls::{
    TlsAcceptor,
    rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName, pem::PemObject},
};
use webpki::EndEntityCert;

use crate::{Authenticator, CorsOrigins, auth::LoopbackPeer, settings_api::problem};

const STORE_KEY: &str = "network_access_v1";
/// Never readable by other origins (see `cors::covered`).
const API_PATH: &str = "/api/v1/network-access";
pub(crate) const MAX_PEM: usize = 64 * 1024;
const MAX_ORIGINS: usize = 32;
const EXPIRED: &str = "The certificate has expired. Import a new one.";
const HOSTNAME_REQUIRED: &str =
    "Enter the hostname if the certificate does not have a single non-wildcard DNS name.";

#[derive(Clone, Deserialize, Serialize)]
pub(crate) struct NetworkAccessUpdate {
    pub enabled: bool,
    pub hostname: String,
    pub port: u16,
    pub origins: Vec<String>,
    #[serde(default)]
    pub certificate: String,
    #[serde(default)]
    pub key: String,
}

impl Default for NetworkAccessUpdate {
    fn default() -> Self {
        Self {
            enabled: false,
            hostname: String::new(),
            port: 7374,
            origins: Vec::new(),
            certificate: String::new(),
            key: String::new(),
        }
    }
}

#[derive(Serialize)]
pub(crate) struct View {
    pub enabled: bool,
    pub hostname: String,
    pub port: u16,
    pub origins: Vec<String>,
    pub https_url: Option<String>,
    pub certificate_expires: Option<String>,
    pub error: Option<String>,
}

struct Listener {
    port: u16,
    tls: watch::Sender<TlsAcceptor>,
    #[cfg(feature = "api-docs")]
    docs_host: watch::Sender<String>,
    task: JoinHandle<()>,
    // Dropping the sender stops accepting connections and lets the active
    // response finish, including the form submit that moved this listener.
    stop: oneshot::Sender<()>,
}

#[derive(Default)]
struct Current {
    settings: NetworkAccessUpdate,
    listener: Option<Listener>,
    /// When the served certificate expires, in Unix seconds.
    expiry: Option<u64>,
    error: Option<String>,
}

impl Current {
    fn view(&self) -> View {
        let settings = &self.settings;
        View {
            enabled: settings.enabled,
            hostname: settings.hostname.clone(),
            port: settings.port,
            origins: settings.origins.clone(),
            https_url: self
                .listener
                .as_ref()
                .filter(|listener| !listener.task.is_finished())
                .map(|_| endpoint(&settings.hostname, settings.port)),
            certificate_expires: self.expiry.map(date),
            error: self.error.clone().or_else(|| {
                let now = crate::auth::unix_seconds()?;
                self.expiry
                    .filter(|&expiry| expiry <= now)
                    .map(|_| EXPIRED.to_owned())
            }),
        }
    }
}

/// Owned by the embedded server. Route handlers hold weak references so the
/// HTTPS router and listener cannot keep this service alive on shutdown.
pub struct NetworkAccess {
    store: Arc<dyn MetaStore>,
    router: OnceLock<Router>,
    current: Mutex<Current>,
    origins: watch::Sender<CorsOrigins>,
}

impl NetworkAccess {
    pub fn new(store: Arc<dyn MetaStore>) -> Arc<Self> {
        Arc::new(Self {
            store,
            router: OnceLock::new(),
            current: Mutex::default(),
            origins: watch::channel(CorsOrigins::default()).0,
        })
    }

    /// The HTTPS router has token authentication and no plain-HTTP LAN
    /// control restriction. Network settings themselves use the signed-in
    /// console or the app's local management API.
    pub async fn start(&self, router: Router) {
        let router = crate::cors::with_live_cors(router, self.origins.subscribe());
        if self.router.set(router).is_err() {
            return;
        }
        let store = self.store.clone();
        let saved = tokio::task::spawn_blocking(move || {
            store
                .get_value(STORE_KEY)
                .map_err(|error| error.to_string())?
                .map(|bytes| {
                    serde_json::from_slice::<NetworkAccessUpdate>(&bytes)
                        .map_err(|_| "Could not read the saved network settings.".to_owned())
                })
                .transpose()
        })
        .await;
        match saved {
            Ok(Ok(Some(settings))) => {
                if let Err(error) = self.apply(settings.clone(), false).await {
                    let mut current = self.current.lock().await;
                    current.settings = settings;
                    current.error = Some(error);
                }
            }
            Ok(Ok(None)) => {}
            _ => {
                self.current.lock().await.error =
                    Some("Could not read the saved network settings.".into())
            }
        }
    }

    /// Stop accepting connections and let the open ones finish (a few seconds at most).
    pub async fn stop(&self) {
        let listener = self.current.lock().await.listener.take();
        if let Some(Listener { task, stop, .. }) = listener {
            drop(stop);
            let _ = task.await;
        }
    }

    pub(crate) async fn view(&self) -> View {
        self.current.lock().await.view()
    }

    pub(crate) async fn update(
        self: Arc<Self>,
        settings: NetworkAccessUpdate,
    ) -> Result<View, String> {
        // A client disconnect cannot cancel between the disk and listener updates.
        tokio::spawn(async move { self.apply(settings, true).await })
            .await
            .map_err(|_| "Could not apply the network settings.".to_owned())?
    }

    async fn apply(&self, mut settings: NetworkAccessUpdate, save: bool) -> Result<View, String> {
        let mut current = self.current.lock().await;
        settings.validate(&current.settings)?;
        let origins = CorsOrigins::new(settings.origins.iter().cloned())?;
        // An imported pair is checked even while HTTPS stays off. Its dates are
        // checked only then: a TV can boot with a wrong clock, which must not
        // keep a saved certificate from being served.
        let imported = save
            && (settings.certificate != current.settings.certificate
                || settings.key != current.settings.key);
        let tls = if settings.enabled || imported {
            Some(settings.tls(imported)?)
        } else {
            None
        };
        let tls = tls.filter(|_| settings.enabled);
        let same_port = current
            .listener
            .as_ref()
            .is_some_and(|listener| listener.port == settings.port && !listener.task.is_finished());
        let router = self.router.get().ok_or("HTTPS is still starting.")?;
        // Reserve a new port before committing any changes. Rotation on the
        // same port reuses the listener and only affects new connections.
        let bound = if tls.is_some() && !same_port {
            Some(
                TcpListener::bind((Ipv4Addr::UNSPECIFIED, settings.port))
                    .await
                    .map_err(|error| {
                        format!(
                            "Could not listen on HTTPS port {} ({error}).",
                            settings.port
                        )
                    })?,
            )
        } else {
            None
        };
        if save {
            let bytes = serde_json::to_vec(&settings)
                .map_err(|_| "Could not encode the network settings.")?;
            let store = self.store.clone();
            tokio::task::spawn_blocking(move || store.put_value(STORE_KEY, &bytes))
                .await
                .map_err(|_| "Could not save the network settings.")?
                .map_err(|_| "Could not save the network settings.")?;
        }
        self.origins.send_replace(origins);
        current.expiry = match tls {
            Some((acceptor, expiry)) => {
                if let Some(listener) = bound {
                    let (tls, configs) = watch::channel(acceptor);
                    let (stop, stopped) = oneshot::channel();
                    let router = router.clone();
                    #[cfg(feature = "api-docs")]
                    let (router, docs_host) = {
                        let (sender, receiver) = watch::channel(settings.hostname.clone());
                        let router =
                            router.layer(axum::Extension(crate::api_docs::HttpsDocsHost(receiver)));
                        (router, sender)
                    };
                    let task = tokio::spawn(async move {
                        let stopped = Box::pin(async {
                            let _ = stopped.await;
                        });
                        if let Err(error) =
                            crate::serve_with(router, listener, stopped, Some(configs)).await
                        {
                            tracing::warn!(%error, "embedded HTTPS listener stopped");
                        }
                    });
                    current.listener = Some(Listener {
                        port: settings.port,
                        tls,
                        #[cfg(feature = "api-docs")]
                        docs_host,
                        task,
                        stop,
                    });
                } else if let Some(listener) = &current.listener {
                    listener.tls.send_replace(acceptor);
                    #[cfg(feature = "api-docs")]
                    listener.docs_host.send_replace(settings.hostname.clone());
                }
                Some(expiry)
            }
            None => {
                current.listener = None;
                None
            }
        };
        current.settings = settings;
        current.error = None;
        Ok(current.view())
    }
}

impl NetworkAccessUpdate {
    fn validate(&mut self, previous: &Self) -> Result<(), String> {
        if self.port == 0 {
            return Err("Enter an HTTPS port from 1 to 65535.".into());
        }
        self.hostname = self.hostname.trim().to_ascii_lowercase();
        if !self.hostname.is_empty() {
            let bare = self
                .hostname
                .strip_prefix('[')
                .and_then(|host| host.strip_suffix(']'))
                .unwrap_or(&self.hostname);
            ServerName::try_from(bare)
                .map_err(|_| "Enter a hostname or IP address without a port.")?;
            self.hostname = bare.to_owned();
        }
        if self.origins.len() > MAX_ORIGINS {
            return Err(format!("Enter at most {MAX_ORIGINS} web origins."));
        }
        let mut origins = Vec::new();
        for entry in &self.origins {
            let origin = crate::parse_cors_origin(entry)?;
            if origin == "*" {
                return Err("Enter exact web origins for HTTPS. Wildcards are unavailable.".into());
            }
            if !origins.contains(&origin) {
                origins.push(origin);
            }
        }
        self.origins = origins;
        if self.certificate.is_empty() && self.key.is_empty() {
            self.certificate.clone_from(&previous.certificate);
            self.key.clone_from(&previous.key);
        } else if self.certificate.is_empty() || self.key.is_empty() {
            return Err("Import both the certificate chain and its private key.".into());
        }
        if self.certificate.len() > MAX_PEM || self.key.len() > MAX_PEM {
            return Err("Each PEM file must be at most 64 KiB.".into());
        }
        Ok(())
    }

    fn tls(&mut self, check_dates: bool) -> Result<(TlsAcceptor, u64), String> {
        let certs = CertificateDer::pem_slice_iter(self.certificate.as_bytes())
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| "Could not read the PEM certificate chain.")?;
        let leaf = certs
            .first()
            .ok_or("Import a PEM certificate chain to enable HTTPS.")?;
        let parsed =
            EndEntityCert::try_from(leaf).map_err(|_| "Could not read the leaf certificate.")?;
        if self.hostname.is_empty() {
            let mut names = parsed.valid_dns_names();
            let first = names.next().ok_or(HOSTNAME_REQUIRED)?;
            if first.starts_with("*.") || names.any(|name| !name.eq_ignore_ascii_case(first)) {
                return Err(HOSTNAME_REQUIRED.into());
            }
            self.hostname = first.to_ascii_lowercase();
        }
        let name = ServerName::try_from(self.hostname.as_str())
            .map_err(|_| "Enter a valid HTTPS hostname.")?;
        parsed
            .verify_is_valid_for_subject_name(&name)
            .map_err(|_| "The certificate does not cover this hostname.")?;
        let (start, expiry) =
            crate::self_signed::validity(leaf).ok_or("Could not read the leaf certificate.")?;
        if check_dates && let Some(now) = crate::auth::unix_seconds() {
            if now < start {
                return Err(
                    "The certificate is not valid yet. Check the date on this device.".into(),
                );
            }
            if expiry <= now {
                return Err(EXPIRED.into());
            }
        }
        let key = PrivateKeyDer::from_pem_slice(self.key.as_bytes())
            .map_err(|_| "Import an unencrypted PEM private key.")?;
        let config = crate::tls_acceptor_der(certs, key).map_err(
            |_| "The private key does not match the certificate or uses an unsupported algorithm.",
        )?;
        Ok((config, expiry))
    }
}

/// The UTC date of `unix_secs` as `YYYY-MM-DD`.
fn date(unix_secs: u64) -> String {
    let (year, month, day) = crate::self_signed::civil_from_days(unix_secs / 86_400);
    format!("{year:04}-{month:02}-{day:02}")
}

fn endpoint(host: &str, port: u16) -> String {
    let host = match host.parse::<std::net::Ipv6Addr>() {
        Ok(ip) => format!("[{ip}]"),
        Err(_) => host.to_owned(),
    };
    if port == 443 {
        format!("https://{host}")
    } else {
        format!("https://{host}:{port}")
    }
}

/// The TV client uses its private loopback connection with the management token.
pub fn with_network_access_api(
    router: Router,
    access: Weak<NetworkAccess>,
    auth: Arc<dyn Authenticator>,
) -> Router {
    let routes = Router::new()
        .route("/api/v1/network-access", get(show).put(update))
        .layer(DefaultBodyLimit::max(3 * MAX_PEM))
        .with_state(access);
    router.merge(crate::protect(routes, auth).layer(middleware::from_fn(local_app)))
}

pub(crate) fn is_configuration_path(path: &str) -> bool {
    path == API_PATH
}

async fn local_app(request: Request, next: Next) -> Response {
    if !request
        .extensions()
        .get::<LoopbackPeer>()
        .is_some_and(|peer| peer.0)
        || crate::auth::cross_site(request.headers())
    {
        return problem(
            StatusCode::FORBIDDEN,
            "local-app-only",
            "Network access settings are open only to apps on this device.".into(),
        );
    }
    next.run(request).await
}

async fn show(State(access): State<Weak<NetworkAccess>>) -> Response {
    match access.upgrade() {
        Some(access) => (
            [(header::CACHE_CONTROL, "no-store")],
            Json(access.view().await),
        )
            .into_response(),
        None => unavailable(),
    }
}

async fn update(
    State(access): State<Weak<NetworkAccess>>,
    body: Result<Json<NetworkAccessUpdate>, JsonRejection>,
) -> Response {
    let Some(access) = access.upgrade() else {
        return unavailable();
    };
    let Ok(Json(settings)) = body else {
        return problem(
            StatusCode::BAD_REQUEST,
            "invalid-network-access",
            "send a JSON object with enabled, hostname, port and origins, and optionally certificate and key".into(),
        );
    };
    match access.update(settings).await {
        Ok(view) => ([(header::CACHE_CONTROL, "no-store")], Json(view)).into_response(),
        Err(detail) => problem(
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid-network-access",
            detail,
        ),
    }
}

pub(crate) fn unavailable() -> Response {
    problem(
        StatusCode::SERVICE_UNAVAILABLE,
        "network-access-unavailable",
        "Network access settings are unavailable.".into(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, SystemTime};

    fn update(made: SystemTime) -> NetworkAccessUpdate {
        let (certificate, key) = crate::self_signed::pem_pair(made);
        NetworkAccessUpdate {
            enabled: true,
            hostname: "localhost".into(),
            port: std::net::TcpListener::bind("0.0.0.0:0")
                .and_then(|s| s.local_addr())
                .map_or(0, |a| a.port()),
            origins: Vec::new(),
            certificate,
            key,
        }
    }

    /// An expired certificate is refused on import, but a saved one is still
    /// served at start, since the clock may be what is wrong; the view says so.
    #[tokio::test]
    async fn dates_are_checked_on_import_and_reported_after() {
        let now = SystemTime::now();
        let expired = update(now - Duration::from_secs(900 * 86_400));
        let early = update(now + Duration::from_secs(30 * 86_400));
        let store: Arc<dyn MetaStore> = Arc::new(seedpipe_engine::MemStore::default());
        let access = NetworkAccess::new(store.clone());
        access.start(Router::new()).await;
        let refused = |result: Result<View, String>| result.err().unwrap_or_default();
        assert_eq!(
            refused(access.clone().update(expired.clone()).await),
            EXPIRED
        );
        assert!(refused(access.clone().update(early).await).contains("not valid yet"));
        let off = NetworkAccessUpdate {
            enabled: false,
            ..expired.clone()
        };
        assert_eq!(
            refused(access.clone().update(off).await),
            EXPIRED,
            "imports are checked while off too"
        );
        assert!(
            store
                .get_value(STORE_KEY)
                .is_ok_and(|saved| saved.is_none()),
            "nothing was saved"
        );

        let saved = serde_json::to_vec(&expired).unwrap_or_default();
        assert!(store.put_value(STORE_KEY, &saved).is_ok());
        let access = NetworkAccess::new(store);
        access.start(Router::new()).await;
        let view = access.view().await;
        assert!(view.https_url.is_some());
        assert_eq!(view.error.as_deref(), Some(EXPIRED));
        access.stop().await;
    }

    #[test]
    fn endpoints_and_dates_read_as_people_write_them() {
        assert_eq!(endpoint("tv.example.net", 443), "https://tv.example.net");
        assert_eq!(endpoint("fd00::1", 8443), "https://[fd00::1]:8443");
        assert_eq!(date(2_524_608_000), "2050-01-01");
    }

    #[test]
    fn new_https_settings_use_port_7374() {
        assert_eq!(NetworkAccessUpdate::default().port, 7374);
    }

    #[cfg(feature = "api-docs")]
    #[tokio::test]
    async fn api_docs_follow_the_configured_https_hostname()
    -> Result<(), Box<dyn std::error::Error>> {
        use axum::http::Request;
        use tower::ServiceExt;

        let host = "tv.example.net";
        let replacement = "new-tv.example.net";
        let now = SystemTime::now();
        let (certificate, key) = crate::self_signed::pem_pair_for_name(now, host);
        let (new_certificate, new_key) = crate::self_signed::pem_pair_for_name(now, replacement);
        let client = seedpipe_engine::http_client()
            .no_proxy()
            .tls_certs_only([
                reqwest::Certificate::from_pem(certificate.as_bytes())?,
                reqwest::Certificate::from_pem(new_certificate.as_bytes())?,
            ])
            .build()?;
        let port = std::net::TcpListener::bind("127.0.0.1:0")?
            .local_addr()?
            .port();
        let settings = NetworkAccessUpdate {
            enabled: true,
            hostname: String::new(),
            port,
            origins: Vec::new(),
            certificate,
            key,
        };
        let docs = crate::api_docs::routes();
        let access = NetworkAccess::new(Arc::new(seedpipe_engine::MemStore::default()));
        access.start(docs.clone()).await;
        let view = access.clone().update(settings.clone()).await?;
        assert_eq!(view.hostname, host);

        let status = async |name: &str, path: &str| {
            client
                .get(format!("https://127.0.0.1:{port}{path}"))
                .header(header::HOST, format!("{name}:{port}"))
                .send()
                .await
                .map(|response| response.status())
        };
        assert_eq!(status(host, "/api/docs").await?, StatusCode::OK);
        assert_eq!(
            status("TV.example.net.", "/api/docs/try.js").await?,
            StatusCode::OK
        );
        assert_eq!(
            status("unconfigured.example.net", "/api/docs").await?,
            StatusCode::FORBIDDEN
        );
        let plain = docs
            .oneshot(
                Request::builder()
                    .uri("/api/docs")
                    .header(header::HOST, host)
                    .body(axum::body::Body::empty())?,
            )
            .await?;
        assert_eq!(plain.status(), StatusCode::FORBIDDEN);

        let view = access
            .clone()
            .update(NetworkAccessUpdate {
                certificate: new_certificate,
                key: new_key,
                ..settings
            })
            .await?;
        assert_eq!(view.hostname, replacement);
        assert_eq!(status(replacement, "/api/docs").await?, StatusCode::OK);
        assert_eq!(
            status(host, "/api/docs/try.js").await?,
            StatusCode::FORBIDDEN
        );
        access.stop().await;
        Ok(())
    }
}
