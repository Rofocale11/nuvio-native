//! Static assets stored gzipped in the binary (see `build.rs`), served as they
//! are to clients that accept gzip and inflated for the rest, with an ETag
//! from their content so a revalidation costs a 304 (WEB-11).

use axum::{
    http::{HeaderMap, HeaderValue, Method, StatusCode, header},
    response::{IntoResponse, Response},
};

include!(concat!(env!("OUT_DIR"), "/assets.rs"));

/// A build-time gzipped asset.
pub(crate) struct Precompressed {
    /// A gzip member: a fixed 10-byte header, raw deflate, CRC-32 and length.
    pub gz: &'static [u8],
    /// The uncompressed length.
    pub len: usize,
    /// A hash of the uncompressed bytes, 16 hex digits: the ETag, and the
    /// version in a cache-busting asset URL.
    pub tag: &'static str,
    pub media: &'static str,
}

/// How long a versioned asset URL (`?v=` its tag) may be cached: a year, as
/// the URL changes with the content.
const IMMUTABLE: &str = "public, max-age=31536000, immutable";

impl Precompressed {
    /// The uncompressed bytes, inflated anew (for the rare client without gzip).
    pub fn inflate(&self) -> Option<Vec<u8>> {
        let deflated = self.gz.get(10..self.gz.len().checked_sub(8)?)?;
        miniz_oxide::inflate::decompress_to_vec_with_limit(deflated, self.len).ok()
    }

    /// The uncompressed text: for tests and build-time checks.
    #[cfg(test)]
    pub fn text(&self) -> String {
        String::from_utf8(self.inflate().unwrap_or_default()).unwrap_or_default()
    }

    /// The response to a GET or HEAD (`method`) with `headers`: gzip when
    /// accepted (the ETag then says so), 304 when the client holds this
    /// representation. A HEAD without gzip gets the length, not an inflate.
    /// `versioned`: the URL carried this asset's tag, so it may be cached for
    /// good; otherwise it is revalidated every time (`cache_control`).
    pub fn respond(
        &self,
        method: &Method,
        headers: &HeaderMap,
        versioned: bool,
        cache_control: &'static str,
    ) -> Response {
        let gzip = accepts_gzip(headers);
        let etag = if gzip {
            format!("\"{}-gzip\"", self.tag)
        } else {
            format!("\"{}\"", self.tag)
        };
        let cache = if versioned { IMMUTABLE } else { cache_control };
        let mut response = if if_none_match(headers, &etag) {
            StatusCode::NOT_MODIFIED.into_response()
        } else if gzip {
            let mut response = self.gz.into_response();
            response
                .headers_mut()
                .insert(header::CONTENT_ENCODING, HeaderValue::from_static("gzip"));
            response
        } else if method == Method::HEAD {
            let mut response = StatusCode::OK.into_response();
            response
                .headers_mut()
                .insert(header::CONTENT_LENGTH, HeaderValue::from(self.len));
            response
        } else {
            match self.inflate() {
                Some(bytes) => bytes.into_response(),
                None => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
            }
        };
        let out = response.headers_mut();
        if let Ok(etag) = HeaderValue::from_str(&etag) {
            out.insert(header::ETAG, etag);
        }
        out.insert(header::CONTENT_TYPE, HeaderValue::from_static(self.media));
        out.insert(header::CACHE_CONTROL, HeaderValue::from_static(cache));
        out.insert(header::VARY, HeaderValue::from_static("accept-encoding"));
        response
    }
}

/// Whether `Accept-Encoding` admits gzip: listed (or `*`) with a q-value above 0.
/// An explicit `gzip` entry wins over `*`.
pub(crate) fn accepts_gzip(headers: &HeaderMap) -> bool {
    let (mut gzip, mut any) = (None, None);
    for value in headers.get_all(header::ACCEPT_ENCODING) {
        let Ok(value) = value.to_str() else { continue };
        for item in value.split(',') {
            let mut parts = item.split(';');
            let coding = parts.next().unwrap_or_default().trim();
            let q = parts
                .find_map(|p| {
                    let (k, v) = p.split_once('=')?;
                    k.trim().eq_ignore_ascii_case("q").then(|| v.trim())
                })
                .is_none_or(|q| q.parse::<f32>().is_ok_and(|q| q > 0.0));
            if coding.eq_ignore_ascii_case("gzip") || coding.eq_ignore_ascii_case("x-gzip") {
                gzip = Some(q);
            } else if coding == "*" {
                any = Some(q);
            }
        }
    }
    gzip.or(any).unwrap_or(false)
}

/// Whether `If-None-Match` names `etag` (weakly) or is `*`.
fn if_none_match(headers: &HeaderMap, etag: &str) -> bool {
    headers
        .get_all(header::IF_NONE_MATCH)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .map(|tag| tag.trim())
        .any(|tag| tag == "*" || tag.strip_prefix("W/").unwrap_or(tag) == etag)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(pairs: &[(header::HeaderName, &str)]) -> HeaderMap {
        let mut map = HeaderMap::new();
        for (name, value) in pairs {
            if let Ok(value) = HeaderValue::from_str(value) {
                map.append(name.clone(), value);
            }
        }
        map
    }

    #[test]
    fn gzip_negotiation_follows_q_values() {
        let accepts = |value: &str| accepts_gzip(&headers(&[(header::ACCEPT_ENCODING, value)]));
        assert!(accepts("gzip, deflate, br"));
        assert!(accepts("br;q=1.0, GZIP;q=0.5"));
        assert!(accepts("*"));
        assert!(accepts("x-gzip"));
        assert!(!accepts("identity"));
        assert!(!accepts("br, gzip;q=0"));
        assert!(!accepts("gzip;q=0, *"));
        assert!(!accepts("*;q=0"));
        assert!(!accepts_gzip(&HeaderMap::new()));
    }

    #[test]
    fn the_openapi_document_round_trips() {
        let text = OPENAPI_YAML.text();
        assert_eq!(text, include_str!("../../../docs/openapi.yaml"));
        assert!(OPENAPI_YAML.gz.len() * 3 < text.len(), "barely compressed");
        assert_eq!(OPENAPI_YAML.tag.len(), 16);
    }

    #[tokio::test]
    async fn gzip_identity_and_not_modified() {
        let asset = &OPENAPI_YAML;
        let gz = asset.respond(
            &Method::GET,
            &headers(&[(header::ACCEPT_ENCODING, "gzip")]),
            false,
            "no-cache",
        );
        assert_eq!(gz.status(), StatusCode::OK);
        assert_eq!(gz.headers()[header::CONTENT_ENCODING], "gzip");
        assert_eq!(gz.headers()[header::VARY], "accept-encoding");
        assert_eq!(gz.headers()[header::CACHE_CONTROL], "no-cache");
        let etag = gz.headers()[header::ETAG]
            .to_str()
            .unwrap_or_default()
            .to_owned();
        assert_eq!(etag, format!("\"{}-gzip\"", asset.tag));
        let body = axum::body::to_bytes(gz.into_body(), usize::MAX)
            .await
            .unwrap_or_default();
        assert_eq!(&body[..], asset.gz);

        let plain = asset.respond(&Method::GET, &HeaderMap::new(), true, "no-cache");
        assert!(plain.headers().get(header::CONTENT_ENCODING).is_none());
        assert_eq!(plain.headers()[header::CACHE_CONTROL], IMMUTABLE);
        assert_eq!(
            plain.headers()[header::ETAG],
            format!("\"{}\"", asset.tag).as_str()
        );
        let body = axum::body::to_bytes(plain.into_body(), usize::MAX)
            .await
            .unwrap_or_default();
        assert_eq!(body.len(), asset.len);
        // A HEAD without gzip says the length without inflating the asset.
        let head = asset.respond(&Method::HEAD, &HeaderMap::new(), false, "no-cache");
        assert_eq!(head.status(), StatusCode::OK);
        assert_eq!(
            head.headers()[header::CONTENT_LENGTH],
            asset.len.to_string().as_str()
        );
        assert_eq!(
            head.headers()[header::ETAG],
            format!("\"{}\"", asset.tag).as_str()
        );
        let body = axum::body::to_bytes(head.into_body(), usize::MAX)
            .await
            .unwrap_or_default();
        assert!(body.is_empty());

        let again = asset.respond(
            &Method::GET,
            &headers(&[
                (header::ACCEPT_ENCODING, "gzip"),
                (header::IF_NONE_MATCH, &format!("W/{etag}")),
            ]),
            false,
            "no-cache",
        );
        assert_eq!(again.status(), StatusCode::NOT_MODIFIED);
        assert_eq!(again.headers()[header::ETAG], etag.as_str());
        // The identity representation's tag does not match the gzip one.
        let other = asset.respond(
            &Method::GET,
            &headers(&[(header::IF_NONE_MATCH, &etag)]),
            false,
            "no-cache",
        );
        assert_eq!(other.status(), StatusCode::OK);
    }
}
