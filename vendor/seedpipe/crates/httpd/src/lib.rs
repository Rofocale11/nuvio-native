//! The HTTP surface (DESIGN §9, §11): byte-range streams of torrent files.
//!
//! `GET/HEAD /stream/{info_hash}/{file}[/{name}]` serves file `file` of a torrent the
//! engine already has. HEAD is answered from metadata alone: it opens no reader and
//! sends no request. GET opens a reader for exactly the requested range; an error
//! after the headers aborts the body, so the connection is reset rather than ending
//! short and clean (players would take that as EOF).
//!
//! `GET /stream/{info_hash}/{file}.vtt` serves subtitle `file` (SRT or WebVTT)
//! as WebVTT ([`subtitles`]), authorised like the file's stream.

mod access;
mod api;
#[cfg(feature = "api-docs")]
mod api_docs;
mod auth;
mod conn;
mod conn_limit;
mod cors;
#[cfg(feature = "dlna")]
mod dlna;
mod events;
mod fetch;
mod hls;
mod http_metrics;
mod i18n;
#[cfg(feature = "lampa")]
mod lampa;
mod listing;
mod metrics;
mod pairing;
mod play;
mod playlist;
mod precompressed;
mod problem;
mod range;
pub mod recent;
#[cfg(test)]
mod routes;
mod self_signed;
mod settings_api;
mod start_file;
mod subtitles;
mod telemetry;
pub mod update;
#[cfg(feature = "web-ui")]
mod web_ui;

use std::str::FromStr;

use axum::{
    Router,
    body::Body,
    extract::{Path, State},
    http::{HeaderMap, HeaderValue, Method, StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use seedpipe_engine::{Engine, EngineError, Entry, StoredFile, TorrentHandle};
use seedpipe_types::FileIdx;
use seedpipe_wire::Id20;

pub use access::{
    ACCESS_REQUEST_TTL, AccessRequest, AccessRequests, with_access_requests, with_opening_surfaces,
};
pub use api::{fold, search_matches};
pub use auth::{
    Authenticator, DEFAULT_PLAYBACK_TTL_SECS, MAX_PLAYBACK_TTL_SECS, NoAuth, PlaybackHosts,
    TokenAuth, random_secret,
};
pub use cors::{CorsOrigins, parse_cors_origin, parse_public_origin, with_cors};
#[cfg(feature = "dlna")]
pub use dlna::{DlnaServer, Ssdp, start_ssdp, with_dlna};
#[cfg(all(feature = "hls", not(target_os = "android")))]
pub use hls::{Hls, with_hls};
mod network_access;
pub use i18n::Lang;
pub use metrics::{HostSample, HostSampler};
pub use network_access::{NetworkAccess, with_network_access_api};
pub use pairing::{IssuedCode, PAIRING_CODE_TTL, Pairing, random_short_token, with_pairing_api};
pub use playlist::{PublicOrigin, is_media, m3u, media_files, media_files_of, natural_cmp};
pub use range::{RangeReq, if_range_allows, parse as parse_range};
pub use self_signed::{
    SELF_SIGNED_CERT_FILE, SELF_SIGNED_KEY_FILE, SelfSigned, fingerprint_colons, fingerprint_hex,
    self_signed,
};
pub use settings_api::{
    Limits, Restart, SaveError, SettingsPatch, SettingsService, SettingsView, with_settings_api,
};
pub use start_file::{Playable, TorrentFile, first_file, next_up, start_file};
pub use subtitles::{
    Subtitle, decode as decode_subtitle, preferred as preferred_subtitle, srt_to_vtt,
    subtitle_path, subtitles_of, vtt_path,
};
#[cfg(feature = "web-ui")]
pub use web_ui::{WebUiOptions, parse_web_playback_origin, with_web_ui};

/// This API's OpenAPI description, served (gzipped at build time, see
/// [`precompressed::OPENAPI_YAML`]) at `/api/v1/openapi.yaml`; the text is
/// kept for the contract tests only.
#[cfg(test)]
pub(crate) const OPENAPI: &str = include_str!("../../../docs/openapi.yaml");

/// The router for an engine, open to anyone. Mount extra modules on it with `merge`.
pub fn router(engine: Engine) -> Router {
    router_with(engine, std::sync::Arc::new(NoAuth))
}

/// Put every route of `routes` behind `auth`. Apply it to module routes before
/// merging them: a layer covers only routes that exist when it is applied.
pub fn protect<S: Clone + Send + Sync + 'static>(
    routes: Router<S>,
    auth: std::sync::Arc<dyn Authenticator>,
) -> Router<S> {
    routes.route_layer(axum::middleware::from_fn_with_state(auth, auth::require))
}

/// The router with the stream routes behind `auth` and `/healthz` open (DESIGN
/// §11), and with the `api-docs` feature the `/api/docs` page, admitted like
/// the API but without a credential, and with `lampa` the open `/seedpipe.js`. Routes merged later are not covered:
/// wrap them with [`protect`] first.
pub fn router_with(engine: Engine, auth: std::sync::Arc<dyn Authenticator>) -> Router {
    let control = protect(api::routes().merge(hls::api_routes()), auth.clone())
        .layer(axum::Extension(auth.clone()));
    let router = playback_routes(auth.clone())
        .merge(hls::media_routes(auth))
        .merge(control)
        .route("/healthz", get(|| async { "ok" }))
        .with_state(engine);
    #[cfg(feature = "api-docs")]
    let router = router.merge(api_docs::routes());
    #[cfg(feature = "lampa")]
    let router = router.merge(lampa::routes());
    router
}

/// Restrict this listener's management routes to actual loopback peers.
pub fn local_control(router: Router) -> Router {
    router.layer(axum::Extension(auth::LocalControl))
}

fn playback_routes(auth: std::sync::Arc<dyn Authenticator>) -> Router<Engine> {
    Router::new()
        // HEAD (served by `get`) answers the same redirect without a body.
        .route("/stream", get(api::link_stream))
        .route("/stream/{ih}/{file}", get(stream).head(stream))
        .route(
            "/stream/{ih}/{file}/{*name}",
            get(stream_named).head(stream_named),
        )
        .route("/playlist/{name}", get(playlist::playlist))
        .layer(axum::Extension(auth.clone()))
        .route_layer(axum::middleware::from_fn_with_state(
            auth,
            auth::require_playback,
        ))
        .route_layer(axum::middleware::map_response(playback_headers))
}

/// Whether desktop HLS converts a file of this name: Matroska video.
#[cfg(all(feature = "hls", any(feature = "web-ui", not(target_os = "android"))))]
pub(crate) fn hls_candidate(name: &str) -> bool {
    name.rsplit_once('.')
        .is_some_and(|(_, ext)| ext.eq_ignore_ascii_case("mkv"))
}

/// Media and playlists are data, never a page: no type sniffing, and a
/// sandbox (no scripts, an opaque origin) if a browser renders one anyway.
async fn playback_headers(mut response: Response) -> Response {
    let headers = response.headers_mut();
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("sandbox"),
    );
    response
}

/// Also answer tokenless playback for requests addressed to `hosts`, besides
/// IP addresses, `localhost` and local-only names. Without a token, other names
/// are refused: a web page on a name its owner points at this server (DNS
/// rebinding) could otherwise read the library's media and playlists. Pass the
/// same `hosts` to the web console (`WebUiOptions`) so its playback origin counts.
pub fn with_playback_hosts(router: Router, hosts: PlaybackHosts) -> Router {
    router.layer(axum::Extension(hosts))
}

/// Build absolute links (playlists, `POST /api/v1/play`) on `public`'s origin,
/// and believe a reverse proxy's `X-Forwarded-*` headers only when it says so.
pub fn with_public_origin(router: Router, public: PublicOrigin) -> Router {
    router.layer(axum::Extension(public))
}

/// Attach the named CLI profile to a daemon router's status responses.
pub fn with_profile(router: Router, profile: &'static str) -> Router {
    router.layer(axum::Extension(telemetry::ProfileName(profile)))
}

/// Report `check`'s state as `update` in `GET /api/v1/status`. Without it the
/// field is null (a one-shot command, which never checks).
pub fn with_update_check(router: Router, check: update::UpdateCheck) -> Router {
    router.layer(axum::Extension(check))
}

/// Add process and host metrics to `/metrics`: `sampler` runs on each scrape.
/// Without it the endpoint has no `process_*` or `seedpipe_host_*` families.
pub fn with_host_metrics(router: Router, sampler: HostSampler) -> Router {
    router.layer(axum::Extension(metrics::HostMetrics(sampler)))
}

/// Most concurrent HTTP connections (DESIGN §11).
pub const MAX_CONNECTIONS: usize = 256;
/// Most concurrent HTTP connections from one client address (an IPv6 client by
/// its /64), so one device cannot take every slot. Loopback clients (local
/// players, the CLI, the TV app) count only toward [`MAX_CONNECTIONS`].
pub const MAX_CONNECTIONS_PER_CLIENT: usize = 32;
/// Refused connections being answered `503` at once; past this, more are just closed.
const MAX_REFUSING: usize = 16;
/// A request head must arrive within this; it also closes connections left idle
/// between requests.
pub const HEADER_READ_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
/// A client whose socket accepts no bytes for this long is dropped (it stopped
/// reading; its reader would otherwise pin memory forever).
pub const STALLED_WRITE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(300);
/// On shutdown, how long a connection accepted just before may still take to
/// finish its handshake, and then to send its first request.
const FIRST_REQUEST_GRACE: std::time::Duration = std::time::Duration::from_millis(500);

/// Serve `engine` on `listener` until `shutdown` resolves, with the §11 limits:
/// at most [`MAX_CONNECTIONS`] ([`MAX_CONNECTIONS_PER_CLIENT`] from one client;
/// a connection over either is answered `503` at once), [`HEADER_READ_TIMEOUT`]
/// for request heads (and idle keep-alive), and [`STALLED_WRITE_TIMEOUT`] for
/// clients that stop reading. On shutdown, open connections get 3 s to finish;
/// one that has sent nothing yet gets 500 ms to send its request.
pub async fn serve(
    engine: Engine,
    listener: tokio::net::TcpListener,
    shutdown: impl std::future::Future<Output = ()> + Send + 'static,
) -> std::io::Result<()> {
    serve_router(router(engine), listener, shutdown).await
}

/// [`serve`] for any router (modules merge theirs into [`router`]).
pub async fn serve_router(
    app: Router,
    listener: tokio::net::TcpListener,
    shutdown: impl std::future::Future<Output = ()> + Send + 'static,
) -> std::io::Result<()> {
    serve_with(app, listener, Box::pin(shutdown), None).await
}

/// Load a PEM certificate chain and private key for the HTTPS listener.
///
/// The ring provider takes RSA, ECDSA P-256 or P-384 and Ed25519 keys; a
/// P-521 key is refused with an error naming the supported kinds.
pub fn tls_acceptor(
    certificate: &std::path::Path,
    key: &std::path::Path,
) -> std::io::Result<tokio_rustls::TlsAcceptor> {
    use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject};

    let certs = CertificateDer::pem_file_iter(certificate)
        .map_err(std::io::Error::other)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(std::io::Error::other)?;
    let key = PrivateKeyDer::from_pem_file(key).map_err(std::io::Error::other)?;
    tls_acceptor_der(certs, key)
}

/// [`tls_acceptor`] for a certificate chain and key already in memory.
pub fn tls_acceptor_der(
    certs: Vec<tokio_rustls::rustls::pki_types::CertificateDer<'static>>,
    key: tokio_rustls::rustls::pki_types::PrivateKeyDer<'static>,
) -> std::io::Result<tokio_rustls::TlsAcceptor> {
    use tokio_rustls::rustls;

    // rustls 0.23.48 deprecates ring for lacking post-quantum key exchange; its
    // replacement, aws-lc-rs, is a large C build on every cross target. Keep ring.
    #[allow(deprecated)]
    let provider = rustls::crypto::ring::default_provider();
    provider
        .key_provider
        .load_private_key(key.clone_key())
        .map_err(|error| {
            std::io::Error::other(format!(
                "{error} (supported keys: RSA, ECDSA P-256 or P-384, Ed25519)"
            ))
        })?;
    let mut config = rustls::ServerConfig::builder_with_provider(std::sync::Arc::new(provider))
        .with_safe_default_protocol_versions()
        .map_err(std::io::Error::other)?
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .map_err(std::io::Error::other)?;
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(tokio_rustls::TlsAcceptor::from(std::sync::Arc::new(config)))
}

/// Serve the same HTTP routes and limits over TLS.
pub async fn serve_tls_router(
    app: Router,
    listener: tokio::net::TcpListener,
    shutdown: impl std::future::Future<Output = ()> + Send + 'static,
    tls: tokio_rustls::TlsAcceptor,
) -> std::io::Result<()> {
    let tls = tokio::sync::watch::channel(tls).1;
    serve_with(app, listener, Box::pin(shutdown), Some(tls)).await
}

/// What ends a listener; boxed, so every listener shares one copy of the server.
type Shutdown = std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>;

async fn serve_with(
    app: Router,
    listener: tokio::net::TcpListener,
    shutdown: Shutdown,
    tls: conn::Tls,
) -> std::io::Result<()> {
    let limits = conn_limit::Limits::new(MAX_CONNECTIONS, MAX_CONNECTIONS_PER_CLIENT);
    serve_limited(app, listener, shutdown, tls, limits).await
}

async fn serve_limited(
    app: Router,
    listener: tokio::net::TcpListener,
    mut shutdown: Shutdown,
    tls: conn::Tls,
    limits: std::sync::Arc<conn_limit::Limits>,
) -> std::io::Result<()> {
    use std::{future::Future as _, sync::atomic::Ordering, task::Poll};

    let scheme = if tls.is_some() { "https" } else { "http" };
    let upgrade = |socket| conn::Conn::accept(socket, tls.as_ref().map(|tls| tls.borrow().clone()));
    let refusing = std::sync::Arc::new(tokio::sync::Semaphore::new(MAX_REFUSING));
    let mut conns = tokio::task::JoinSet::new();
    let stop = tokio_util_like::Stop::default();
    loop {
        let (sock, peer_addr) = tokio::select! {
            () = &mut shutdown => break,
            a = listener.accept() => match a {
                Ok(a) => a,
                Err(e) => {
                    // EMFILE and friends: back off instead of spinning.
                    tracing::warn!(error = %e, "HTTP accept failed");
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                    continue;
                }
            },
        };
        // Finished tasks are dropped on every turn, refusals included, so a
        // flood of refused connections cannot pile them up.
        while conns.try_join_next().is_some() {}
        let slot = match limits.admit(peer_addr.ip()) {
            Ok(slot) => slot,
            Err(refusal) => {
                tracing::debug!(peer = %peer_addr, ?refusal, "HTTP connection refused");
                if let Ok(permit) = refusing.clone().try_acquire_owned() {
                    refusal.answered();
                    let upgrade = upgrade(sock);
                    conns.spawn(async move {
                        let _permit = permit;
                        let _ = tokio::time::timeout(HEADER_READ_TIMEOUT, async {
                            if let Ok(io) = upgrade.await {
                                conn_limit::refuse(io).await;
                            }
                        })
                        .await;
                    });
                } else {
                    conn_limit::DROPPED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
                #[cfg(test)]
                limits
                    .tasks
                    .store(conns.len(), std::sync::atomic::Ordering::Relaxed);
                continue;
            }
        };
        let _ = sock.set_nodelay(true);
        let connection = app
            .clone()
            .layer(axum::Extension(auth::LoopbackPeer(
                peer_addr.ip().to_canonical().is_loopback(),
            )))
            .layer(axum::Extension(playlist::Scheme(scheme)))
            // API problems in the language of Accept-Language.
            .layer(axum::middleware::from_fn(i18n::localize_problems))
            .layer(axum::middleware::from_fn(http_metrics::track))
            // The console throttles sign-in per client address.
            .layer(axum::Extension(axum::extract::ConnectInfo(peer_addr)));
        let svc = hyper_util::service::TowerToHyperService::new(connection);
        let mut stopped = stop.subscribe();
        let upgrade = upgrade(sock);
        conns.spawn(async move {
            let _slot = slot;
            let stream = tokio::select! {
                result = upgrade => result,
                () = async {
                    stopped.wait().await;
                    tokio::time::sleep(FIRST_REQUEST_GRACE).await;
                } => return,
            };
            let stream = match stream {
                Ok(stream) => stream,
                Err(error) => {
                    tracing::debug!(%error, "connection handshake failed");
                    return;
                }
            };
            let heard = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let io = hyper_util::rt::TokioIo::new(stall::StallIo::new(
                stream,
                STALLED_WRITE_TIMEOUT,
                heard.clone(),
            ));
            let conn = hyper::server::conn::http1::Builder::new()
                .timer(hyper_util::rt::TokioTimer::new())
                .header_read_timeout(HEADER_READ_TIMEOUT)
                .keep_alive(true)
                .serve_connection(io, svc);
            tokio::pin!(conn);
            tokio::select! {
                r = conn.as_mut() => {
                    if let Err(e) = r {
                        tracing::debug!(error = %e, "HTTP connection ended");
                    }
                }
                () = stopped.wait() => {
                    // hyper closes a connection that has sent nothing yet without
                    // an answer, but its request may be on the way: wait for it.
                    let first = std::future::poll_fn(|cx| match conn.as_mut().poll(cx) {
                        Poll::Ready(_) => Poll::Ready(true),
                        Poll::Pending if heard.load(Ordering::Relaxed) => Poll::Ready(false),
                        Poll::Pending => Poll::Pending,
                    });
                    if let Ok(true) = tokio::time::timeout(FIRST_REQUEST_GRACE, first).await {
                        return;
                    }
                    conn.as_mut().graceful_shutdown();
                    let _ = conn.await;
                }
            }
        });
    }
    // Free the port now: the next listener on it need not wait for the drain.
    drop(listener);
    stop.fire();
    let _ = tokio::time::timeout(std::time::Duration::from_secs(3), async {
        while conns.join_next().await.is_some() {}
    })
    .await;
    conns.abort_all();
    Ok(())
}

mod tokio_util_like {
    //! A one-shot broadcast "stop" for connection tasks.
    use tokio::sync::watch;

    pub struct Stop(watch::Sender<bool>);

    impl Default for Stop {
        fn default() -> Self {
            Self(watch::channel(false).0)
        }
    }

    impl Stop {
        pub fn subscribe(&self) -> Stopped {
            Stopped(self.0.subscribe())
        }

        pub fn fire(&self) {
            let _ = self.0.send(true);
        }
    }

    pub struct Stopped(watch::Receiver<bool>);

    impl Stopped {
        /// Resolves once stopped, every time it is called.
        pub async fn wait(&mut self) {
            let _ = self.0.wait_for(|v| *v).await;
        }
    }
}

mod stall {
    //! Abort a connection whose writes make no progress for too long, and note
    //! when its client has sent something.
    use std::{
        io,
        pin::Pin,
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        },
        task::{Context, Poll},
        time::Duration,
    };

    use tokio::{
        io::{AsyncRead, AsyncWrite, ReadBuf},
        time::{Sleep, sleep},
    };

    pub struct StallIo<T> {
        io: T,
        limit: Duration,
        stalled: Option<Pin<Box<Sleep>>>,
        /// Set once the client has sent any bytes.
        heard: Arc<AtomicBool>,
    }

    impl<T> StallIo<T> {
        pub fn new(io: T, limit: Duration, heard: Arc<AtomicBool>) -> Self {
            Self {
                io,
                limit,
                stalled: None,
                heard,
            }
        }

        /// The write is blocked: start (or keep) the stall clock and fail once it runs out.
        fn pending<R>(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<R>> {
            let limit = self.limit;
            let timer = self.stalled.get_or_insert_with(|| Box::pin(sleep(limit)));
            match timer.as_mut().poll(cx) {
                Poll::Ready(()) => Poll::Ready(Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "client stopped reading",
                ))),
                Poll::Pending => Poll::Pending,
            }
        }
    }

    impl<T: AsyncRead + Unpin> AsyncRead for StallIo<T> {
        fn poll_read(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            let before = buf.filled().len();
            let read = Pin::new(&mut self.io).poll_read(cx, buf);
            if buf.filled().len() > before {
                self.heard.store(true, Ordering::Relaxed);
            }
            read
        }
    }

    impl<T: AsyncWrite + Unpin> AsyncWrite for StallIo<T> {
        fn poll_write(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<io::Result<usize>> {
            match Pin::new(&mut self.io).poll_write(cx, buf) {
                Poll::Pending => self.pending(cx),
                r => {
                    self.stalled = None;
                    r
                }
            }
        }

        fn poll_write_vectored(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            bufs: &[io::IoSlice<'_>],
        ) -> Poll<io::Result<usize>> {
            match Pin::new(&mut self.io).poll_write_vectored(cx, bufs) {
                Poll::Pending => self.pending(cx),
                r => {
                    self.stalled = None;
                    r
                }
            }
        }

        fn is_write_vectored(&self) -> bool {
            self.io.is_write_vectored()
        }

        fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            match Pin::new(&mut self.io).poll_flush(cx) {
                Poll::Pending => self.pending(cx),
                r => {
                    self.stalled = None;
                    r
                }
            }
        }

        fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Pin::new(&mut self.io).poll_shutdown(cx)
        }
    }

    use std::future::Future;
}

/// The canonical stream URL path for `file` of `t`.
pub fn stream_path(t: &TorrentHandle, file: FileIdx) -> String {
    let name = t
        .meta()
        .file(file)
        .and_then(|f| f.path.last().cloned())
        .unwrap_or_default();
    stream_path_for(t.info_hash(), file, &name)
}

/// [`stream_path`] for a running or stored torrent (does not load it).
pub fn entry_stream_path(e: &Entry, file: FileIdx) -> String {
    let name = e
        .file(file.0)
        .and_then(|f| f.path.last().cloned())
        .unwrap_or_default();
    stream_path_for(e.info_hash(), file, &name)
}

pub(crate) fn stream_path_for(ih: Id20, file: FileIdx, name: &str) -> String {
    format!(
        "/stream/{}/{}/{}",
        ih.as_string(),
        file.0,
        percent_encode(name)
    )
}

/// Percent-encodes everything but RFC 3986 unreserved characters.
pub(crate) fn percent_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

async fn stream_named(
    state: State<Engine>,
    Path((ih, file, _name)): Path<(String, String, String)>,
    method: Method,
    headers: HeaderMap,
) -> Response {
    serve_stream(state.0, &ih, &file, &method, &headers).await
}

async fn stream(
    state: State<Engine>,
    Path((ih, file)): Path<(String, String)>,
    method: Method,
    headers: HeaderMap,
) -> Response {
    if let Some(file) = file.strip_suffix(".vtt") {
        return subtitles::serve_vtt(state.0, &ih, file, &method).await;
    }
    serve_stream(state.0, &ih, &file, &method, &headers).await
}

fn status(code: StatusCode, msg: &'static str) -> Response {
    (code, msg).into_response()
}

fn failed() -> Response {
    status(
        StatusCode::INTERNAL_SERVER_ERROR,
        "the torrent failed; remove it and add it again\n",
    )
}

fn busy() -> Response {
    let mut r = status(StatusCode::SERVICE_UNAVAILABLE, "busy, retry\n");
    r.headers_mut()
        .insert(header::RETRY_AFTER, HeaderValue::from_static("5"));
    r
}

/// How long a stream request waits for a stored torrent to load. Loading from the
/// store takes milliseconds; this bounds the fallback of fetching its metadata
/// from peers when the stored copy is unusable.
pub(crate) const LOAD_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);

async fn serve_stream(
    engine: Engine,
    ih: &str,
    file: &str,
    method: &Method,
    headers: &HeaderMap,
) -> Response {
    serve_media_range(engine, ih, file, method, headers, false).await
}

async fn serve_media_range(
    engine: Engine,
    ih: &str,
    file: &str,
    method: &Method,
    headers: &HeaderMap,
    conversion: bool,
) -> Response {
    let Ok(info_hash) = Id20::from_str(ih) else {
        return status(StatusCode::NOT_FOUND, "no such torrent\n");
    };
    let Ok(index) = file.parse::<u32>() else {
        return status(StatusCode::NOT_FOUND, "no such file\n");
    };
    // HEAD is answered from the file list, which a stored torrent keeps: it
    // never loads one, opens a reader or contacts peers. GET loads a stored
    // torrent on its first stream.
    let (t, info) = if *method == Method::HEAD {
        match engine.entry(&info_hash) {
            None => return status(StatusCode::NOT_FOUND, "no such torrent\n"),
            Some(Entry::Active(t)) if t.failure().is_some() => return failed(),
            Some(entry) => (None, entry.file(index)),
        }
    } else {
        match tokio::time::timeout(LOAD_TIMEOUT, engine.torrent(&info_hash)).await {
            Ok(Ok(t)) => {
                let info = t.meta().file(FileIdx(index)).map(StoredFile::from);
                (Some(t), info)
            }
            Ok(Err(EngineError::NotFound)) => {
                return status(StatusCode::NOT_FOUND, "no such torrent\n");
            }
            // A stored torrent from before the payload ceiling: retrying cannot help.
            Ok(Err(EngineError::PieceTooLarge { .. })) => {
                return status(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "torrent pieces exceed the memory limit\n",
                );
            }
            Ok(Err(_)) | Err(_) => return busy(),
        }
    };
    let fidx = FileIdx(index);
    let Some(info) = info.filter(|f| !f.padding) else {
        return status(StatusCode::NOT_FOUND, "no such file\n");
    };
    let len = info.len;
    let etag = format!("\"{}-{}-{}\"", info_hash.as_string(), index, len);
    let range_hdr = headers.get(header::RANGE).and_then(|v| v.to_str().ok());
    let if_range = headers.get(header::IF_RANGE).and_then(|v| v.to_str().ok());
    let req = match range_hdr {
        Some(r) if if_range_allows(if_range, &etag) => range::parse(r, len),
        _ => RangeReq::Full,
    };
    let name = info.path.last().map(String::as_str).unwrap_or_default();
    let mut b = Response::builder()
        .header(header::ACCEPT_RANGES, "bytes")
        .header(header::CONTENT_TYPE, content_type(name))
        .header(header::ETAG, &etag);
    let (start, end_excl) = match req {
        RangeReq::Unsatisfiable => {
            return Response::builder()
                .status(StatusCode::RANGE_NOT_SATISFIABLE)
                .header(header::CONTENT_RANGE, format!("bytes */{len}"))
                .header(header::ACCEPT_RANGES, "bytes")
                .body(Body::empty())
                .unwrap_or_else(|_| status(StatusCode::INTERNAL_SERVER_ERROR, "error\n"));
        }
        RangeReq::Full => {
            b = b.status(StatusCode::OK);
            (0, len)
        }
        RangeReq::Partial { start, end } => {
            b = b
                .status(StatusCode::PARTIAL_CONTENT)
                .header(header::CONTENT_RANGE, format!("bytes {start}-{end}/{len}"));
            (start, end + 1)
        }
    };
    b = b.header(header::CONTENT_LENGTH, end_excl - start);
    let Some(t) = t.filter(|_| start != end_excl) else {
        return b
            .body(Body::empty())
            .unwrap_or_else(|_| status(StatusCode::INTERNAL_SERVER_ERROR, "error\n"));
    };
    let open = |t: &TorrentHandle| {
        if conversion {
            t.open_conversion_range(fidx, start, end_excl)
        } else {
            t.open_range(fidx, start, end_excl)
        }
    };
    let mut opened = open(&t);
    if matches!(opened, Err(EngineError::ShuttingDown)) {
        // An idle unload may have taken the torrent since it was loaded.
        if let Ok(Ok(t)) = tokio::time::timeout(LOAD_TIMEOUT, engine.reload(&t)).await {
            opened = open(&t);
        }
    }
    let reader = match opened {
        Ok(r) => r,
        Err(EngineError::Busy | EngineError::ShuttingDown) => return busy(),
        Err(EngineError::BadRange) => {
            return status(StatusCode::RANGE_NOT_SATISFIABLE, "bad range\n");
        }
        Err(EngineError::Internal(_)) => return failed(),
        Err(_) => return status(StatusCode::NOT_FOUND, "no such file\n"),
    };
    b = b.header("x-stream-id", reader.id().0);
    tracing::debug!(stream = reader.id().0, %start, end = end_excl, "stream open");
    b.body(Body::from_stream(reader))
        .unwrap_or_else(|_| status(StatusCode::INTERNAL_SERVER_ERROR, "error\n"))
}

/// Content type by file extension.
pub fn content_type(name: &str) -> &'static str {
    let ext = name
        .rsplit_once('.')
        .map(|(_, e)| e.to_ascii_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "mp4" | "m4v" => "video/mp4",
        "mkv" | "mk3d" => "video/x-matroska",
        "webm" => "video/webm",
        "avi" | "divx" => "video/x-msvideo",
        "mov" => "video/quicktime",
        "ts" | "m2ts" | "mts" | "m2t" => "video/mp2t",
        "mpg" | "mpeg" | "m2v" | "vob" => "video/mpeg",
        "wmv" => "video/x-ms-wmv",
        "asf" => "video/x-ms-asf",
        "flv" => "video/x-flv",
        "ogv" => "video/ogg",
        "3gp" => "video/3gpp",
        "3g2" => "video/3gpp2",
        "rm" | "rmvb" => "video/vnd.rn-realvideo",
        "mp3" => "audio/mpeg",
        "m4a" | "m4b" => "audio/mp4",
        "aac" => "audio/aac",
        "flac" => "audio/flac",
        "ogg" | "oga" => "audio/ogg",
        "opus" => "audio/opus",
        "wav" => "audio/wav",
        "aif" | "aiff" => "audio/aiff",
        "wma" => "audio/x-ms-wma",
        "mka" => "audio/x-matroska",
        "ape" => "audio/x-ape",
        "wv" => "audio/x-wavpack",
        "ac3" => "audio/ac3",
        "dts" => "audio/vnd.dts",
        "srt" => "application/x-subrip",
        "ass" | "ssa" => "text/x-ssa",
        "vtt" => "text/vtt",
        "txt" | "nfo" => "text/plain; charset=utf-8",
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        _ => "application/octet-stream",
    }
}
