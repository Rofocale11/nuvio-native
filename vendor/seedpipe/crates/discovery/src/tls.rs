//! HTTP clients whose HTTPS works on every target.
//!
//! reqwest's rustls backend verifies servers through `rustls-platform-verifier`.
//! On Android that calls into the JVM and panics on the first handshake unless
//! the app registered its context first, which an embedded engine (or a
//! standalone CLI) never does. There we trust the system CA directories instead:
//! nothing bundled, and the roots follow the device's updates.
//!
//! reqwest is built without a crypto provider and TLS runs on ring, which is
//! linked for HMAC anyway (aws-lc remains only for piece SHA-1, through
//! librqbit-sha1-wrapper's misleadingly named `sha1-ring` feature). Building
//! any client, ours or a dependency's such as UPnP's `reqwest::Client::new()`,
//! panics until [`install_crypto_provider`] has run.

/// Make ring the process's rustls crypto provider unless one is already set.
/// Cheap and idempotent: call it before anything builds a `reqwest` client.
pub fn install_crypto_provider() {
    if rustls::crypto::CryptoProvider::get_default().is_none() {
        // Losing a race to another thread installing it is fine.
        // rustls 0.23.48 deprecates ring for lacking post-quantum key exchange; its
        // replacement, aws-lc-rs, is a large C build on every cross target. Keep ring.
        #[allow(deprecated)]
        let _ = rustls::crypto::ring::default_provider().install_default();
    }
}

/// The User-Agent of every client here: some trackers refuse a request
/// without one. The workspace version, the same as `seedpipe_types::build::VERSION`.
const USER_AGENT: &str = concat!("seedpipe/", env!("CARGO_PKG_VERSION"));

/// A `reqwest` client builder with a crypto provider, working certificate
/// roots on this target and seedpipe's [`USER_AGENT`].
pub fn http_client() -> reqwest::ClientBuilder {
    install_crypto_provider();
    let builder = reqwest::Client::builder().user_agent(USER_AGENT);
    #[cfg(target_os = "android")]
    let builder = builder.tls_certs_only(system_roots(&[
        // The updatable Conscrypt store (Android 14+) first, then the system image.
        "/apex/com.android.conscrypt/cacerts",
        "/system/etc/security/cacerts",
    ]));
    builder
}

/// [`http_client`] with every connection leaving as `egress` says, or not at
/// all: through the SOCKS5 proxy (which also resolves host names), from the
/// address, or through the interface (looked up at each connect, so one that
/// comes back is used again). An error for an egress this system cannot bind
/// HTTP to.
#[cfg(feature = "proxy")]
pub fn http_client_via(egress: &seedpipe_wire::Egress) -> std::io::Result<reqwest::ClientBuilder> {
    use std::io;

    use seedpipe_wire::Egress;
    let http = http_client();
    Ok(match egress {
        Egress::Socks5(proxy) => {
            http.proxy(reqwest::Proxy::all(proxy.client_url()).map_err(io::Error::other)?)
        }
        Egress::Address(ip) => http.local_address(*ip),
        // The connector panics on a NUL in the name when the client is built.
        Egress::Interface(name) if name.contains('\0') => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("interface name {name:?} holds a NUL"),
            ));
        }
        #[cfg(any(
            target_os = "android",
            target_os = "linux",
            target_os = "macos",
            target_os = "ios"
        ))]
        Egress::Interface(name) => http.interface(name),
        #[cfg(not(any(
            target_os = "android",
            target_os = "linux",
            target_os = "macos",
            target_os = "ios"
        )))]
        Egress::Interface(name) => {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                format!("binding to interface {name} is not supported on this system"),
            ));
        }
    })
}

/// Certificates from the first of `dirs` that has any. Android stores one root
/// per file: a PEM block followed by its text dump.
#[cfg(any(target_os = "android", test))]
fn system_roots(dirs: &[&str]) -> Vec<reqwest::Certificate> {
    for dir in dirs {
        let Ok(entries) = std::fs::read_dir(dir) else {
            continue;
        };
        let roots: Vec<_> = entries
            .flatten()
            .filter_map(|e| std::fs::read(e.path()).ok())
            .filter_map(|pem| reqwest::Certificate::from_pem_bundle(&pem).ok())
            .flatten()
            .collect();
        if !roots.is_empty() {
            tracing::debug!(dir, roots = roots.len(), "system CA certificates");
            return roots;
        }
    }
    tracing::warn!("no system CA certificates found; HTTPS trackers will fail");
    Vec::new()
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    // ISRG Root X1 as Android ships it (PEM, then `openssl x509 -text` output).
    const ROOT: &str = "-----BEGIN CERTIFICATE-----
MIIFazCCA1OgAwIBAgIRAIIQz7DSQONZRGPgu2OCiwAwDQYJKoZIhvcNAQELBQAw
TzELMAkGA1UEBhMCVVMxKTAnBgNVBAoTIEludGVybmV0IFNlY3VyaXR5IFJlc2Vh
cmNoIEdyb3VwMRUwEwYDVQQDEwxJU1JHIFJvb3QgWDEwHhcNMTUwNjA0MTEwNDM4
WhcNMzUwNjA0MTEwNDM4WjBPMQswCQYDVQQGEwJVUzEpMCcGA1UEChMgSW50ZXJu
ZXQgU2VjdXJpdHkgUmVzZWFyY2ggR3JvdXAxFTATBgNVBAMTDElTUkcgUm9vdCBY
MTCCAiIwDQYJKoZIhvcNAQEBBQADggIPADCCAgoCggIBAK3oJHP0FDfzm54rVygc
h77ct984kIxuPOZXoHj3dcKi/vVqbvYATyjb3miGbESTtrFj/RQSa78f0uoxmyF+
0TM8ukj13Xnfs7j/EvEhmkvBioZxaUpmZmyPfjxwv60pIgbz5MDmgK7iS4+3mX6U
A5/TR5d8mUgjU+g4rk8Kb4Mu0UlXjIB0ttov0DiNewNwIRt18jA8+o+u3dpjq+sW
T8KOEUt+zwvo/7V3LvSye0rgTBIlDHCNAymg4VMk7BPZ7hm/ELNKjD+Jo2FR3qyH
B5T0Y3HsLuJvW5iB4YlcNHlsdu87kGJ55tukmi8mxdAQ4Q7e2RCOFvu396j3x+UC
B5iPNgiV5+I3lg02dZ77DnKxHZu8A/lJBdiB3QW0KtZB6awBdpUKD9jf1b0SHzUv
KBds0pjBqAlkd25HN7rOrFleaJ1/ctaJxQZBKT5ZPt0m9STJEadao0xAH0ahmbWn
OlFuhjuefXKnEgV4We0+UXgVCwOPjdAvBbI+e0ocS3MFEvzG6uBQE3xDk3SzynTn
jh8BCNAw1FtxNrQHusEwMFxIt4I7mKZ9YIqioymCzLq9gwQbooMDQaHWBfEbwrbw
qHyGO0aoSCqI3Haadr8faqU9GY/rOPNk3sgrDQoo//fb4hVC1CLQJ13hef4Y53CI
rU7m2Ys6xt0nUW7/vGT1M0NPAgMBAAGjQjBAMA4GA1UdDwEB/wQEAwIBBjAPBgNV
HRMBAf8EBTADAQH/MB0GA1UdDgQWBBR5tFnme7bl5AFzgAiIyBpY9umbbjANBgkq
hkiG9w0BAQsFAAOCAgEAVR9YqbyyqFDQDLHYGmkgJykIrGF1XIpu+ILlaS/V9lZL
ubhzEFnTIZd+50xx+7LSYK05qAvqFyFWhfFQDlnrzuBZ6brJFe+GnY+EgPbk6ZGQ
3BebYhtF8GaV0nxvwuo77x/Py9auJ/GpsMiu/X1+mvoiBOv/2X/qkSsisRcOj/KK
NFtY2PwByVS5uCbMiogziUwthDyC3+6WVwW6LLv3xLfHTjuCvjHIInNzktHCgKQ5
ORAzI4JMPJ+GslWYHb4phowim57iaztXOoJwTdwJx4nLCgdNbOhdjsnvzqvHu7Ur
TkXWStAmzOVyyghqpZXjFaH3pO3JLF+l+/+sKAIuvtd7u+Nxe5AW0wdeRlN8NwdC
jNPElpzVmbUq4JUagEiuTDkHzsxHpFKVK7q4+63SM1N95R1NbdWhscdCb+ZAJzVc
oyi3B43njTOQ5yOf+1CceWxG1bQVs5ZufpsMljq4Ui0/1lvh+wjChP4kqKOJ2qxq
4RgqsahDYVvTH9w7jXbyLeiNdd8XM2w9U/t7y0Ff/9yi0GE44Za4rF2LN9d11TPA
mRGunUHBcnWEvgJBQl9nJEiU0Zsnvgc/ubhPgXRR4Xq37Z0j4r7g1SgEEzwxA57d
emyPxgcYxn/eR44/KJ4EBs+lVDR3veyJm+kXQ99b21/+jh5Xos1AnX5iItreGCc=
-----END CERTIFICATE-----
Certificate:
    Data:
        Version: 3 (0x2)
        Subject: C = US, O = Internet Security Research Group, CN = ISRG Root X1
";

    /// Requests name seedpipe and its version.
    #[tokio::test]
    async fn requests_carry_the_user_agent() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            let mut buf = [0u8; 1024];
            while !request.ends_with(b"\r\n\r\n") {
                let n = stream.read(&mut buf).await.unwrap();
                assert!(n > 0, "connection closed mid-request");
                request.extend_from_slice(&buf[..n]);
            }
            let _ = stream
                .write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n")
                .await;
            String::from_utf8(request).unwrap()
        });
        let client = http_client().no_proxy().build().unwrap();
        client
            .get(format!("http://{addr}/announce"))
            .send()
            .await
            .unwrap();
        let request = server.await.unwrap().to_ascii_lowercase();
        let expected = format!("\r\nuser-agent: seedpipe/{}\r\n", env!("CARGO_PKG_VERSION"));
        assert!(request.contains(&expected), "{request}");
    }

    #[test]
    fn http_client_installs_ring_for_every_client() {
        http_client().build().unwrap();
        let installed = rustls::crypto::CryptoProvider::get_default().unwrap();
        let suites = |provider: &rustls::crypto::CryptoProvider| {
            provider
                .cipher_suites
                .iter()
                .map(|suite| suite.suite())
                .collect::<Vec<_>>()
        };
        #[allow(deprecated)]
        let ring = rustls::crypto::ring::default_provider();
        assert_eq!(suites(installed), suites(&ring));
        // Dependencies (UPnP) build plain clients; those work from now on too.
        reqwest::Client::new();
        install_crypto_provider();
    }

    #[test]
    fn android_ca_files_parse_and_the_first_store_with_roots_wins() {
        let base = std::env::temp_dir().join(format!("seedpipe-cacerts-{}", std::process::id()));
        let (empty, full) = (base.join("empty"), base.join("full"));
        std::fs::create_dir_all(&empty).unwrap();
        std::fs::create_dir_all(&full).unwrap();
        std::fs::write(full.join("6187b673.0"), ROOT).unwrap();
        std::fs::write(full.join("junk.0"), "not a certificate").unwrap();
        let dirs = [
            "/nonexistent",
            empty.to_str().unwrap(),
            full.to_str().unwrap(),
        ];
        let roots = system_roots(&dirs);
        assert_eq!(roots.len(), 1);
        // The client builds with them as its only roots.
        http_client().tls_certs_only(roots).build().unwrap();
        assert!(system_roots(&["/nonexistent"]).is_empty());
        std::fs::remove_dir_all(base).unwrap();
    }
}
