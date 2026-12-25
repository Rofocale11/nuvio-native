//! A deliberately small HTTP/1.1 server on `std::net`: one thread per connection, keep-alive,
//! `Content-Length` bodies only (the client never sends chunked requests). Loopback only — the
//! listener is bound to 127.0.0.1 by [`crate::start`] and the bin's default.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

/// Connections served at once. The app opens a handful (control plane, poster workers, the media
/// plane's part probe); anything past this is refused rather than queued without bound.
/// A connection runs addon/account requests (libcurl, JSON, QR encoding) inline: 256 KiB overflowed
/// on the Nuvio sign-in path and aborted the process, so 1 MiB (virtual; only touched pages are
/// resident).
const MAX_CONNECTIONS: usize = 48;
const IDLE: Duration = Duration::from_secs(30);
const MAX_HEAD: usize = 64 * 1024;
const MAX_BODY: usize = 1024 * 1024;

pub struct Request {
    pub method: String,
    /// Path without the query, percent-decoded.
    pub path: String,
    /// Query parameters, percent-decoded; the LAST of a repeated key wins (as PMS reads them).
    pub query: HashMap<String, String>,
    /// Header names lower-cased.
    pub headers: HashMap<String, String>,
    pub body: Vec<u8>,
}

impl Request {
    pub fn q(&self, k: &str) -> Option<&str> {
        self.query.get(k).map(String::as_str)
    }
    /// A query parameter, else the same-named header (PMS accepts paging either way).
    pub fn q_or_header(&self, k: &str) -> Option<&str> {
        self.q(k).or_else(|| self.headers.get(&k.to_ascii_lowercase()).map(String::as_str))
    }
}

pub struct Response {
    pub status: u16,
    pub content_type: &'static str,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    pub content_length: Option<usize>,
    /// Streaming body for proxied media; `body` is empty in this case.
    pub stream: Option<Box<dyn Read + Send>>,
}

impl Response {
    pub fn json(v: &serde_json::Value) -> Response {
        Response::json_status(200, v)
    }
    pub fn json_status(status: u16, v: &serde_json::Value) -> Response {
        let body = serde_json::to_vec(v).unwrap_or_default();
        let content_length = Some(body.len());
        Response { status, content_type: "application/json", headers: Vec::new(), body, content_length, stream: None }
    }
    pub fn bytes(status: u16, content_type: &'static str, body: Vec<u8>) -> Response {
        let content_length = Some(body.len());
        Response { status, content_type, headers: Vec::new(), body, content_length, stream: None }
    }
    pub fn redirect(location: &str) -> Response {
        Response { status: 302, content_type: "text/plain", headers: vec![("Location".into(), location.into())], body: Vec::new(), content_length: Some(0), stream: None }
    }
    pub fn not_found() -> Response {
        Response::bytes(404, "text/plain", b"not found".to_vec())
    }
    /// Streaming response; no buffering. `content_length` may be `None`, in which case close frames EOF.
    pub fn stream(
        status: u16,
        content_type: &'static str,
        headers: Vec<(String, String)>,
        reader: Box<dyn Read + Send>,
    ) -> Response {
        Response { status, content_type, headers, body: Vec::new(), content_length: None, stream: Some(reader) }
    }
}

pub type Handler = dyn Fn(&Request) -> Response + Send + Sync;

/// A running HTTP listener that can stop accepting connections and drain in-flight requests.
pub struct Server {
    stop: Arc<ServerState>,
    thread: Option<JoinHandle<()>>,
}

struct ServerState {
    stopping: AtomicBool,
    live: AtomicUsize,
    lock: Mutex<()>,
    drained: Condvar,
    /// Bound address for the shutdown self-connect that wakes a blocking `accept`.
    addr: Option<std::net::SocketAddr>,
}

/// One in-flight connection's hold on `live`. Dropping it — on the normal
/// return path AND while unwinding a panic out of `connection` (a streaming
/// body's `Read` can panic inside `write_response`'s copy, outside the
/// handler's `catch_unwind`) — decrements the count and wakes the drain
/// wait. Held for the whole connection; created inside the spawned thread,
/// so the accept loop's spawn-failure path keeps its own decrement (no
/// guard was ever constructed there). The decrement happens before the
/// lock is taken and the notify is made under it, the same order the
/// hand-written completion used, so a waiter either is already parked
/// (and is woken) or has not checked yet (and sees the lowered count).
struct LiveGuard(Arc<ServerState>);

impl Drop for LiveGuard {
    fn drop(&mut self) {
        self.0.live.fetch_sub(1, Ordering::AcqRel);
        let _guard = self.0.lock.lock().unwrap_or_else(|e| e.into_inner());
        self.0.drained.notify_all();
    }
}

impl Server {
    /// Stop accepting new connections, drain in-flight requests, and join the listener thread.
    /// This does not join inner addon/account workers.
    pub fn shutdown(mut self) {
        self.stop.stopping.store(true, Ordering::Release);
        self.stop.drained.notify_all();
        // Wake the blocking accept: a self-connect to our own bound address. Errors are
        // ignored — the listener may already be gone, and the stopping flag is the authority.
        if let Some(addr) = self.stop.addr {
            let _ = TcpStream::connect(addr);
        }
        if let Some(thread) = self.thread.take() {
            thread.thread().unpark();
            let _ = thread.join();
        }
    }
}

/// Start serving on `listener`, returning a stop handle instead of blocking forever.
pub fn serve_handle(listener: TcpListener, handler: Arc<Handler>) -> std::io::Result<Server> {
    let stop = Arc::new(ServerState {
        stopping: AtomicBool::new(false),
        live: AtomicUsize::new(0),
        lock: Mutex::new(()),
        drained: Condvar::new(),
        addr: listener.local_addr().ok(),
    });
    // Blocking accept: no idle wakeups. Shutdown wakes it via the self-connect in
    // `Server::shutdown`; the stopping flag is re-checked after every accept.
    let stop2 = stop.clone();
    let thread = std::thread::Builder::new().name("pmsshim".into()).spawn(move || {
        loop {
            if stop2.stopping.load(Ordering::Acquire) {
                break;
            }
            match listener.accept() {
                Ok((stream, _)) => {
                    if stop2.stopping.load(Ordering::Acquire) {
                        break;
                    }
                    if stop2.live.load(Ordering::Acquire) >= MAX_CONNECTIONS {
                        drop(stream);
                        continue;
                    }
                    stop2.live.fetch_add(1, Ordering::AcqRel);
                    let (h, live2) = (handler.clone(), stop2.clone());
                    let spawned = std::thread::Builder::new().name("pmsshim-conn".into()).stack_size(1024 * 1024).spawn(move || {
                        // Released on Drop, including while unwinding a panic
                        // out of `connection` — see `LiveGuard`.
                        let _live_guard = LiveGuard(live2.clone());
                        // Every addon fetch, TMDB round trip and artwork GET is answered on one of these. They
                        // are pure speculation from the frame thread's point of view — a slower answer is
                        // invisible, a starved frame is not — so they run below it (`yield_to_frame_thread`).
                        plx_base::task::yield_to_frame_thread();
                        connection(stream, &*h);
                    });
                    if spawned.is_err() {
                        stop2.live.fetch_sub(1, Ordering::AcqRel);
                        let _guard = stop2.lock.lock().unwrap_or_else(|e| e.into_inner());
                        stop2.drained.notify_all();
                    }
                }
                Err(_) => {
                    if stop2.stopping.load(Ordering::Acquire) {
                        break;
                    }
                    // Transient accept error (e.g. EMFILE under a burst): do not spin hot,
                    // and do not kill the loop — only shutdown ends serving.
                    std::thread::park_timeout(Duration::from_millis(10));
                }
            }
        }
        // Holding the same mutex used by connection completion avoids a lost wake-up.
        let mut guard = stop2.lock.lock().unwrap_or_else(|e| e.into_inner());
        while stop2.live.load(Ordering::Acquire) != 0 {
            guard = stop2.drained.wait(guard).unwrap_or_else(|e| e.into_inner());
        }
    });
    match thread {
        Ok(thread) => Ok(Server { stop, thread: Some(thread) }),
        Err(error) => Err(error),
    }
}

fn connection(stream: TcpStream, handler: &Handler) {
    let _ = stream.set_read_timeout(Some(IDLE));
    let _ = stream.set_nodelay(true);
    let Ok(mut out) = stream.try_clone() else { return };
    let mut rd = BufReader::new(stream);
    loop {
        let Some((req, keep_alive)) = read_request(&mut rd) else { return };
        let head_only = req.method == "HEAD";
        // A bug in one route answers 500 rather than taking the connection (and, under an abort
        // strategy, the app) with it.
        let mut resp = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| handler(&req)))
            .unwrap_or_else(|_| Response::bytes(500, "text/plain", b"internal error".to_vec()));
        let response_keep_alive = keep_alive && resp.stream.is_none();
        if write_response(&mut out, &mut resp, head_only, response_keep_alive).is_err() || !response_keep_alive {
            return;
        }
    }
}

fn read_request(rd: &mut BufReader<TcpStream>) -> Option<(Request, bool)> {
    let mut line = String::new();
    let mut total = 0usize;
    // Skip stray CRLFs between pipelined requests.
    loop {
        line.clear();
        let n = rd.read_line(&mut line).ok()?;
        if n == 0 {
            return None;
        }
        total += n;
        if !line.trim().is_empty() {
            break;
        }
    }
    let mut parts = line.split_whitespace();
    let method = parts.next()?.to_string();
    let target = parts.next()?.to_string();
    let version = parts.next().unwrap_or("HTTP/1.1").to_string();
    let mut headers = HashMap::new();
    loop {
        let mut h = String::new();
        let n = rd.read_line(&mut h).ok()?;
        total += n;
        if n == 0 || total > MAX_HEAD {
            return None;
        }
        let h = h.trim_end();
        if h.is_empty() {
            break;
        }
        if let Some((k, v)) = h.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    let len: usize = headers.get("content-length").and_then(|v| v.parse().ok()).unwrap_or(0);
    if len > MAX_BODY {
        return None;
    }
    let mut body = vec![0u8; len];
    rd.read_exact(&mut body).ok()?;
    let conn = headers.get("connection").map(|v| v.to_ascii_lowercase());
    let keep_alive = match conn.as_deref() {
        Some("close") => false,
        Some("keep-alive") => true,
        _ => version == "HTTP/1.1",
    };
    let (raw_path, raw_query) = target.split_once('?').unwrap_or((&target, ""));
    Some((
        Request { method, path: pct_decode(raw_path), query: parse_query(raw_query), headers, body },
        keep_alive,
    ))
}

fn write_response(out: &mut TcpStream, r: &mut Response, head_only: bool, keep_alive: bool) -> std::io::Result<()> {
    let reason = match r.status {
        200 => "OK",
        201 => "Created",
        204 => "No Content",
        206 => "Partial Content",
        302 => "Found",
        400 => "Bad Request",
        404 => "Not Found",
        405 => "Method Not Allowed",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        _ => "Status",
    };
    let keep_alive = keep_alive && r.stream.is_none();
    let content_type = r.headers.iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("content-type"))
        .map(|(_, v)| v.as_str()).unwrap_or(r.content_type);
    let mut head = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nConnection: {}\r\n",
        r.status, reason, content_type, if keep_alive { "keep-alive" } else { "close" }
    );
    if let Some(len) = r.content_length {
        head.push_str(&format!("Content-Length: {len}\r\n"));
    }
    for (k, v) in &r.headers {
        if k.eq_ignore_ascii_case("content-type") { continue; }
        head.push_str(k);
        head.push_str(": ");
        head.push_str(v);
        head.push_str("\r\n");
    }
    head.push_str("\r\n");
    out.write_all(head.as_bytes())?;
    if !head_only {
        if let Some(reader) = r.stream.as_mut() {
            std::io::copy(reader, out)?;
        } else {
            out.write_all(&r.body)?;
        }
    }
    out.flush()
}

pub fn parse_query(q: &str) -> HashMap<String, String> {
    let mut m = HashMap::new();
    for kv in q.split('&').filter(|s| !s.is_empty()) {
        let (k, v) = kv.split_once('=').unwrap_or((kv, ""));
        m.insert(pct_decode(&k.replace('+', " ")), pct_decode(&v.replace('+', " ")));
    }
    m
}

pub fn pct_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let (Some(h), Some(l)) = (hex(b[i + 1]), hex(b[i + 2])) {
                out.push(h * 16 + l);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub fn pct_encode(s: &str) -> String {
    let mut o = String::with_capacity(s.len() * 3);
    for &c in s.as_bytes() {
        if c.is_ascii_alphanumeric() || b"-_.~".contains(&c) {
            o.push(c as char);
        } else {
            o.push_str(&format!("%{c:02X}"));
        }
    }
    o
}

fn hex(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn shutdown_stops_accepting_and_joins_listener() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let handler: Arc<Handler> = Arc::new(|_| Response::json(&serde_json::json!({"ok": true})));
        let server = serve_handle(listener, handler).unwrap();
        server.shutdown();
    }

    #[test]
    fn shutdown_wakes_blocking_accept_with_no_connections() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let handler: Arc<Handler> = Arc::new(|_| Response::json(&serde_json::json!({"ok": true})));
        let server = serve_handle(listener, handler).unwrap();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let t = std::thread::spawn(move || {
            server.shutdown();
            done_tx.send(()).unwrap();
        });
        done_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("shutdown must wake the blocking accept promptly with no connections");
        t.join().unwrap();
    }

    #[test]
    fn shutdown_drains_in_flight_requests_and_joins_connections() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let release_rx = std::sync::Mutex::new(release_rx);
        let handler: Arc<Handler> = Arc::new(move |_| {
            started_tx.send(()).unwrap();
            release_rx.lock().unwrap().recv().unwrap();
            Response::json(&serde_json::json!({"ok": true}))
        });
        let server = serve_handle(listener, handler).unwrap();
        let mut client = TcpStream::connect(addr).unwrap();
        client.write_all(b"GET /slow HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n").unwrap();
        started_rx.recv_timeout(Duration::from_secs(5)).unwrap();

        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let shutdown = std::thread::spawn(move || { server.shutdown(); done_tx.send(()).unwrap(); });
        assert!(done_rx.try_recv().is_err(), "shutdown returned while a request was still in flight");
        release_tx.send(()).unwrap();
        done_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        shutdown.join().unwrap();

        let mut response = String::new();
        client.read_to_string(&mut response).unwrap();
        assert!(response.starts_with("HTTP/1.1 200 OK"), "in-flight response was truncated: {response}");
        assert!(response.ends_with(r#"{"ok":true}"#), "in-flight body was truncated: {response}");
    }

    /// A streaming body's `Read` panics inside `write_response`'s copy —
    /// outside the handler `catch_unwind` — and unwinds the connection
    /// thread. The live count must still be released (by `LiveGuard`'s
    /// Drop) or shutdown's drain waits forever and the slot is eaten.
    #[test]
    fn panic_in_a_stream_body_still_releases_the_live_slot() {
        struct PanicReader;
        impl Read for PanicReader {
            fn read(&mut self, _buf: &mut [u8]) -> std::io::Result<usize> {
                panic!("stream reader boom");
            }
        }
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        let handler: Arc<Handler> =
            Arc::new(|_| Response::stream(200, "text/plain", Vec::new(), Box::new(PanicReader)));
        let server = serve_handle(listener, handler).unwrap();
        let mut client = TcpStream::connect(addr).unwrap();
        client.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        client.write_all(b"GET /boom HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n").unwrap();
        // The head goes out, the copy panics, and the socket closing is
        // what ends this read — the connection thread is already unwinding.
        let mut response = String::new();
        let read = client.read_to_string(&mut response);
        assert!(response.starts_with("HTTP/1.1 200 OK"), "response head was lost: {response} ({read:?})");

        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let shutdown = std::thread::spawn(move || { server.shutdown(); done_tx.send(()).unwrap(); });
        done_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("shutdown drained despite the panicked connection thread");
        shutdown.join().unwrap();
    }

    fn read_response(stream: &mut TcpStream) -> (u16, HashMap<String, String>, String) {
        let mut head = Vec::new();
        let mut b = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") {
            assert!(stream.read(&mut b).unwrap() == 1, "server closed before the response head");
            head.push(b[0]);
        }
        let text = String::from_utf8_lossy(&head).to_string();
        let mut lines = text.lines();
        let status: u16 = lines.next().unwrap().split_whitespace().nth(1).unwrap().parse().unwrap();
        let mut headers = HashMap::new();
        for line in lines {
            if let Some((k, v)) = line.split_once(':') {
                headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
            }
        }
        let len: usize = headers.get("content-length").and_then(|v| v.parse().ok()).unwrap_or(0);
        let mut body = vec![0u8; len];
        stream.read_exact(&mut body).unwrap();
        (status, headers, String::from_utf8_lossy(&body).into_owned())
    }

    #[test]
    fn request_parsing_keeps_query_headers_body_and_keep_alive() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        let handler: Arc<Handler> = Arc::new(|req| {
            Response::json(&serde_json::json!({
                "method": req.method,
                "path": req.path,
                "query": req.query,
                "header": req.headers.get("x-test"),
                "body": String::from_utf8_lossy(&req.body),
            }))
        });
        let server = serve_handle(listener, handler).unwrap();
        let mut client = TcpStream::connect(addr).unwrap();
        client.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        client.write_all(b"GET /library/x/items?skip=10&limit=5%20&x=a&x=b HTTP/1.1\r\nHost: localhost\r\nX-Test: yes\r\nConnection: keep-alive\r\n\r\n").unwrap();
        let (status, headers, body) = read_response(&mut client);
        assert_eq!(status, 200);
        assert_eq!(headers.get("connection").map(String::as_str), Some("keep-alive"));
        let v: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(v["method"], "GET");
        assert_eq!(v["path"], "/library/x/items");
        assert_eq!(v["query"]["skip"], "10");
        assert_eq!(v["query"]["limit"], "5 ");
        assert_eq!(v["query"]["x"], "b", "the last repeated key wins");
        assert_eq!(v["header"], "yes");
        assert_eq!(v["body"], "");

        client.write_all(b"POST /nuvio/select HTTP/1.1\r\nHost: localhost\r\nContent-Length: 4\r\nConnection: close\r\n\r\nabcd").unwrap();
        let (status, headers, body) = read_response(&mut client);
        assert_eq!(status, 200);
        assert_eq!(headers.get("connection").map(String::as_str), Some("close"));
        let v: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(v["method"], "POST");
        assert_eq!(v["path"], "/nuvio/select");
        assert_eq!(v["body"], "abcd");

        // A malformed request line closes the connection instead of answering.
        let mut bad = TcpStream::connect(addr).unwrap();
        bad.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        bad.write_all(b"GARBAGE\r\n\r\n").unwrap();
        let mut out = [0u8; 1];
        assert_eq!(bad.read(&mut out).unwrap(), 0);
        server.shutdown();
    }

    #[test]
    fn a_head_request_writes_headers_without_a_body() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        let handler: Arc<Handler> = Arc::new(|req| {
            assert_eq!(req.method, "HEAD");
            Response::json(&serde_json::json!({"hello": "world"}))
        });
        let server = serve_handle(listener, handler).unwrap();
        let mut client = TcpStream::connect(addr).unwrap();
        client.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        client.write_all(b"HEAD /x HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n").unwrap();
        let mut raw = Vec::new();
        client.read_to_end(&mut raw).unwrap();
        let text = String::from_utf8_lossy(&raw);
        assert!(text.starts_with("HTTP/1.1 200 OK\r\n"), "{text}");
        assert!(text.contains("Connection: close\r\n"), "{text}");
        assert!(text.contains("Content-Length: 17\r\n"), "{text}");
        assert!(text.ends_with("\r\n\r\n"), "HEAD must carry no body: {text:?}");
        server.shutdown();
    }

    #[test]
    fn q_or_header_prefers_the_query_then_the_lowercased_header() {
        let mut headers = HashMap::new();
        headers.insert("x-plex-client-identifier".to_string(), "from-header".to_string());
        let mut req = crate::shim_http::Request {
            method: "GET".into(),
            path: "/x".into(),
            query: HashMap::from([("X-Plex-Client-Identifier".to_string(), "from-query".to_string())]),
            headers,
            body: Vec::new(),
        };
        assert_eq!(req.q_or_header("x-plex-client-identifier"), Some("from-header"), "query keys are case-sensitive here");
        assert_eq!(req.q_or_header("X-Plex-Client-Identifier"), Some("from-query"));
        req.query.clear();
        assert_eq!(req.q_or_header("X-Plex-Client-Identifier"), Some("from-header"));
        assert_eq!(req.q_or_header("missing"), None);
    }

    #[test]
    fn decode_roundtrip() {
        assert_eq!(pct_decode("a%2Fb%3Fc"), "a/b?c");
        assert_eq!(pct_decode("%zz"), "%zz");
        assert_eq!(pct_decode("x%4"), "x%4");
        assert_eq!(pct_decode(&pct_encode("https://x.y/p?q=1&r")), "https://x.y/p?q=1&r");
        let q = parse_query("url=%2Flibrary%2Fmetadata%2F42&width=250&query=star+wars");
        assert_eq!(q["url"], "/library/metadata/42");
        assert_eq!(q["query"], "star wars");
    }
}
