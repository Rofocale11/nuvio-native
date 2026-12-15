//! `GET /seedpipe.js`: the Seedpipe plugin for the Lampa media app
//! (`integrations/lampa/seedpipe.js`), stored gzipped at build time.
//!
//! Lampa installs a plugin from a script URL, so the server hands out its own:
//! the plugin then takes this server's address from the URL it was loaded
//! from. The script is public code with no secret in it, so it needs no
//! token, like `/healthz`, and any origin may read it: Lampa also downloads
//! it by XHR to keep an offline copy. Lampa's cache-busting query parameters
//! are ignored.

use axum::{
    Router,
    http::{HeaderMap, HeaderValue, Method, header},
    response::Response,
    routing::get,
};

use crate::precompressed::LAMPA_JS;

pub(crate) fn routes() -> Router {
    Router::new().route("/seedpipe.js", get(script))
}

async fn script(method: Method, headers: HeaderMap) -> Response {
    let mut response = LAMPA_JS.respond(&method, &headers, false, "no-cache");
    let out = response.headers_mut();
    out.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    out.insert(
        header::ACCESS_CONTROL_ALLOW_ORIGIN,
        HeaderValue::from_static("*"),
    );
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The served plugin names this server's version, not the placeholder
    /// the source holds.
    #[test]
    fn the_plugin_carries_the_server_version() {
        let script = LAMPA_JS.text();
        let version = format!("var VERSION = '{}';", seedpipe_types::build::VERSION);
        assert!(script.contains(&version), "{version}");
        assert!(!script.contains("'@SEEDPIPE_VERSION@'"));
        assert_eq!(LAMPA_JS.len, script.len());
    }
}
