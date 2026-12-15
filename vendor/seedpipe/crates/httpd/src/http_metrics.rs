//! HTTP request counts and latency for `/metrics` (API-12), by route family
//! and status class: a fixed set of labels, so the series stay bounded.
//!
//! Latency runs to the response headers: a stream's body, which can last
//! hours, is not part of it.

use std::{
    sync::atomic::{AtomicU64, Ordering},
    time::Instant,
};

use axum::{extract::Request, middleware::Next, response::Response};
use seedpipe_engine::Histogram;

use crate::metrics::{Kind, Writer};

/// Route families, by path.
const FAMILIES: [&str; 8] = [
    "stream", "playlist", "events", "api", "console", "metrics", "health", "other",
];
const CLASSES: [&str; 5] = ["1xx", "2xx", "3xx", "4xx", "5xx"];
/// Bucket bounds in microseconds: 1 ms to 10 s.
const BOUNDS: [u64; 7] = [
    1_000, 5_000, 25_000, 100_000, 500_000, 2_500_000, 10_000_000,
];

static REQUESTS: [[AtomicU64; CLASSES.len()]; FAMILIES.len()] =
    [const { [const { AtomicU64::new(0) }; CLASSES.len()] }; FAMILIES.len()];
static LATENCY: [Histogram<{ BOUNDS.len() }>; FAMILIES.len()] =
    [const { Histogram::new(&BOUNDS) }; FAMILIES.len()];

/// The family of a request path (an index into [`FAMILIES`]).
fn family(path: &str) -> usize {
    let name = if path == "/stream" || path.starts_with("/stream/") {
        "stream"
    } else if path.starts_with("/playlist/") {
        "playlist"
    } else if path == "/api/v1/events" {
        "events"
    } else if path.starts_with("/api/") {
        "api"
    } else if path == "/ui" || path.starts_with("/ui/") {
        "console"
    } else if path == "/metrics" {
        "metrics"
    } else if path == "/healthz" {
        "health"
    } else {
        "other"
    };
    FAMILIES
        .iter()
        .position(|f| *f == name)
        .unwrap_or(FAMILIES.len() - 1)
}

/// Count `req` and time it to its response headers.
pub(crate) async fn track(req: Request, next: Next) -> Response {
    let family = family(req.uri().path());
    let started = Instant::now();
    let response = next.run(req).await;
    let class = usize::from(response.status().as_u16() / 100)
        .saturating_sub(1)
        .min(CLASSES.len() - 1);
    REQUESTS[family][class].fetch_add(1, Ordering::Relaxed);
    LATENCY[family].observe(started.elapsed());
    response
}

pub(crate) fn render(out: &mut Writer) {
    let name = "seedpipe_http_requests_total";
    out.family(
        name,
        Kind::Counter,
        "HTTP requests answered, by route family and status class.",
    );
    for (family, counts) in FAMILIES.iter().zip(&REQUESTS) {
        for (class, count) in CLASSES.iter().zip(counts) {
            out.sample(
                name,
                &[("family", family), ("code", class)],
                count.load(Ordering::Relaxed),
            );
        }
    }
    let name = "seedpipe_http_request_duration_seconds";
    out.family(
        name,
        Kind::Histogram,
        "Time from a request to its response headers, by route family (a stream's body is not included).",
    );
    for (family, histogram) in FAMILIES.iter().zip(&LATENCY) {
        out.histogram_series(name, &[("family", family)], &histogram.snapshot());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_map_to_fixed_families() {
        let of = |path| FAMILIES[family(path)];
        assert_eq!(of("/stream"), "stream");
        assert_eq!(of("/stream/ab/0/x.mkv"), "stream");
        assert_eq!(of("/streamer"), "other");
        assert_eq!(of("/playlist/ab.m3u"), "playlist");
        assert_eq!(of("/api/v1/events"), "events");
        assert_eq!(of("/api/v1/torrents"), "api");
        assert_eq!(of("/ui/settings"), "console");
        assert_eq!(of("/metrics"), "metrics");
        assert_eq!(of("/healthz"), "health");
        assert_eq!(of("/favicon.ico"), "other");
    }
}
