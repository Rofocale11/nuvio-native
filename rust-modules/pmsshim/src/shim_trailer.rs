//! YouTube trailer resolution via the Node child (`js-service/trailer-decipher.js`).
//!
//! The shim owns the HTTP dialect; this module owns only the decipher seam:
//! `youtubeId` → a candidate DASH pair (or the muxed MP4 fallback). It never
//! probes and never serves a `Media`/`Part` — `shim_pms` probes the candidate
//! with `ProbeCache` and only then builds the clip row. Resolution is deferred
//! to the player's first Part request (`shim_pms::trailer_shelf_rows` answers
//! the detail shelf without spawning Node; the first tile is warmed in the
//! background), and a `login_required` answer —
//! YouTube's anonymous age gate, which no client identity can pass — marks the
//! id blocked so the shim walks the title's next trailer (`PLAYBACK.md`). The
//! trailer autoplay (`DWELL_S` → `PreviewStart`) and one-shot full trailer
//! therefore keep the preview's direct-play-only contract (`plan.rs`,
//! `preview.rs`): no transcode, no timeline, `TRAILER_CONTEXT` still omits
//! `continuous`.
//!
//! The DASH pair's bytes come straight from the signed googlevideo URLs; there
//! is no proxy hop and no UA override. The MPD's BaseURLs are those URLs and the
//! shared HTTPS Range transport fetches their byte ranges; the manifest needs no
//! rewriting. The direct googlevideo path is the only one: `publish_trailer`
//! passes no BaseURL overrides.
//!
//! Design notes (docs/nuvio/ARCHITECTURE.md trailer rule, Node `v16.20.2` floor):
//! - Dependency-injected as `TrailerResolver` so tests use a fake and never
//!   spawn Node. Production resolves through `NodeTrailerResolver`, which
//!   spawns system `/usr/bin/node` (fallback `node` on `PATH`) on the
//!   shipped script, one spawn per resolve, 10 s wall-clock timeout.
//! - `TrailerCache` holds at most 256 entries: positive answers 30 min
//!   (signed URLs expire in hours, like `ProbeCache`'s 30-min host+path TTL),
//!   negative answers 60 s (a blip must not freeze a trailer for half an
//!   hour). `resolve_cached` wraps the resolver with `Flight` single-flight,
//!   the same loop `meta()` uses for addon fetches.
//! - A failed spawn, a non-zero exit, a timeout, unparseable stdout, or
//!   `{"ok":false}` is `None`, never an error string with a URL body: the
//!   caller degrades to thumbnail-only. The URL itself is never logged.

use std::collections::HashMap;
use std::io::Read;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

/// A deciphered candidate. The shim re-validates it with `ProbeCache`
/// (`container == "mp4"`, `h264` + decodable `aac`) before serving; a
/// candidate that fails the probe is discarded, never served as a guess.
/// Muxed candidates carry `url`; DASH candidates carry `dash`.
#[derive(Clone, Debug, PartialEq)]
pub struct TrailerResolved {
    pub url: String,
    pub itag: i64,
    pub height: i64,
    pub is_dash: bool,
    pub dash: Option<DashInfo>,
    /// The 360p muxed fallback, present alongside a DASH pair. The shim
    /// serves the muxed row when the DASH video-track probe refuses (e.g. a
    /// 403 on the video-only URL), so the shelf never empties.
    pub muxed_url: Option<String>,
    pub muxed_itag: i64,
    pub muxed_height: i64,
}

/// A DASH adaptive pair (video-only + audio-only) the decipher child returns
/// when a ≥720p plain-url pair exists. The shim synthesizes a static MPD from
/// it; probe validates the video track, audio is trusted from the AAC pick.
#[derive(Clone, Debug, PartialEq)]
pub struct DashInfo {
    pub video_url: String,
    pub audio_url: String,
    pub video_itag: i64,
    pub audio_itag: i64,
    pub width: i64,
    pub height: i64,
    pub fps: i64,
    pub video_mime: String,
    pub audio_mime: String,
    pub video_bitrate: i64,
    pub audio_bitrate: i64,
    pub video_init: (i64, i64),
    pub video_index: (i64, i64),
    pub audio_init: (i64, i64),
    pub audio_index: (i64, i64),
    pub duration_ms: i64,
}

/// One trailer the shim can offer: the YouTube id and the name TMDB/Cinemeta
/// gave it ("Official Trailer", "Teaser 2", …).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TrailerCandidate {
    pub(crate) youtube_id: String,
    pub(crate) title: String,
}

/// All trailer state the shim publishes and resolves through, grouped so the
/// `Shim` no longer carries ten trailer fields inline. The methods that build
/// and publish clip rows stay on `Shim` (they need its meta/backend/cards);
/// this struct owns only the state they share. Per-field rationale that used
/// to live on the `Shim` fields is condensed here:
///
/// - `reach`: byte-offset reach installed at boot (absent on the host bin);
///   proves a DASH pair can be fetched to its END before publishing.
/// - `reach_verdicts`: short-lived tail-reach verdicts so the detail publish
///   and the player's Part request don't each repeat four googlevideo trips.
/// - `parts`: `part_id -> resolved CDN URL` for muxed fallbacks; DASH parts
///   live in `dash` instead and `part()` checks that map first.
/// - `rows`: published clip rows, reused by the decision read while either
///   Part map still holds the clip.
/// - `tmdb_candidates`: TMDB-derived candidates by `(type, id)` with the
///   `TrailerCache` TTL split (30 min hit / 60 s empty, 256 entries).
/// - `warm`: parents whose first trailer a background thread is resolving
///   (production only; tests resolve inline through the fake).
pub(crate) struct TrailerState {
    pub(crate) reach: Mutex<Option<crate::shim_probe::Reacher>>,
    pub(crate) reach_verdicts: Mutex<HashMap<(String, String), (Instant, bool)>>,
    pub(crate) parts: Mutex<HashMap<i64, String>>,
    pub(crate) rows: Mutex<HashMap<i64, serde_json::Value>>,
    pub(crate) tmdb_candidates: Mutex<HashMap<(String, String), (Instant, Vec<TrailerCandidate>)>>,
    pub(crate) dash: Mutex<HashMap<i64, String>>,
    /// `youtubeId -> resolved candidate` (the `TrailerCache` TTL split).
    pub(crate) cache: TrailerCache,
    /// Single-flight gate for the same resolve, so a focus prefetch and the
    /// click that follows spawn one Node child, not two.
    pub(crate) flight: crate::shim_flight::Flight,
    #[cfg(not(test))]
    pub(crate) warm: Mutex<std::collections::HashSet<i64>>,
    /// The decipher seam. Production is the Node child; tests swap in a fake.
    pub(crate) resolver: Box<dyn TrailerResolver>,
}

impl TrailerState {
    pub(crate) fn new() -> Self {
        TrailerState {
            reach: Mutex::new(None),
            reach_verdicts: Mutex::new(HashMap::new()),
            parts: Mutex::new(HashMap::new()),
            rows: Mutex::new(HashMap::new()),
            tmdb_candidates: Mutex::new(HashMap::new()),
            dash: Mutex::new(HashMap::new()),
            cache: TrailerCache::new(),
            flight: crate::shim_flight::Flight::default(),
            #[cfg(not(test))]
            warm: Mutex::new(std::collections::HashSet::new()),
            resolver: Box::new(NodeTrailerResolver::default_paths()),
        }
    }
}

/// The decipher seam. `None` = no playable trailer (thumbnail-only).
pub trait TrailerResolver: Send + Sync {
    fn resolve(&self, youtube_id: &str) -> Option<TrailerResolved>;

    /// True when this id was refused in a way no retry can fix (YouTube's
    /// anonymous `LOGIN_REQUIRED` age gate). The shim uses it to decide whether
    /// asking TMDB for the title's other trailers is worth a network hop; a
    /// plain transient failure must not trigger one.
    fn blocked(&self, _youtube_id: &str) -> bool {
        false
    }

    /// The tallest rendition this host decodes — the device's own ceiling — or
    /// `0` when unknown. The autoplay quality scan stops as soon as a candidate
    /// resolves at this height, so a 1080p-only set does not pay a second Node
    /// spawn looking for a 4K track it cannot decode. `0` (the default, and
    /// every test fake) makes the scan settle on the first DASH candidate.
    fn max_height(&self) -> i64 {
        0
    }
}

/// Always `None`. The default in tests and on hosts without Node/script.
pub struct NullTrailerResolver;

impl TrailerResolver for NullTrailerResolver {
    fn resolve(&self, _youtube_id: &str) -> Option<TrailerResolved> {
        None
    }
}

/// Spawn-per-resolve Node child: system `/usr/bin/node` + the shipped
/// `js-service/trailer-decipher.js`. Short-lived (exits after one line);
/// nothing is kept warm, so idle RAM stays the Node baseline only while a
/// resolve is in flight — the OOM guard behind the TV RSS gate.
/// How long an id YouTube refused anonymously (`LOGIN_REQUIRED`, the
/// age-restricted red-band case) is skipped. Six hours is long enough that a
/// browsing session never re-asks, short enough that a friendlier copy (or a
/// changed policy) is picked up the same evening.
const BLOCK_TTL: Duration = Duration::from_secs(6 * 60 * 60);

pub struct NodeTrailerResolver {
    node: String,
    script: PathBuf,
    timeout: Duration,
    /// Ids YouTube will not serve to any anonymous client. Re-asking costs a
    /// Node spawn and answers the same `LOGIN_REQUIRED`, so the shim remembers
    /// and walks straight to the title's next trailer candidate.
    blocked: Mutex<HashMap<String, Instant>>,
    /// What THIS SoC decodes, handed to the child as `PLX_TRAILER_CODECS` /
    /// `PLX_TRAILER_MAXH`: the resolver must not pick a 2160p VP9 track on a
    /// set whose codec table has no VP9 row. Order is preference — `h264`
    /// first, which is the cheapest decode and the best-tested feed path.
    codecs: String,
    max_height: u32,
}

impl NodeTrailerResolver {
    pub fn new(node: String, script: PathBuf) -> NodeTrailerResolver {
        NodeTrailerResolver {
            node,
            script,
            timeout: Duration::from_secs(10),
            blocked: Mutex::new(HashMap::new()),
            codecs: "h264".to_string(),
            max_height: 1080,
        }
    }

    /// Limit the child to what this television's codec table (`devcaps`) can
    /// decode. h264 is always allowed (every webOS SoC has it); VP9/AV1 only
    /// when the device's own table lists the row.
    pub fn with_device_limits(mut self) -> NodeTrailerResolver {
        let caps = plx_os::devcaps::caps();
        let mut codecs: Vec<&str> = vec!["h264"];
        let mut max_height = caps.h264_row.1;
        if caps.vp9 {
            codecs.push("vp9");
            max_height = max_height.max(caps.vp9_row.1);
        }
        if caps.av1 {
            codecs.push("av1");
            max_height = max_height.max(caps.av1_row.1);
        }
        // YouTube's own ceiling; a 8K row in a device table is not a reason to
        // ask for more than the service publishes.
        if max_height == 0 {
            max_height = 1080;
        }
        self.codecs = codecs.join(",");
        self.max_height = max_height.min(2160).max(1080);
        plx_base::eventlog::log(&format!(
            "trailer: child quality ceiling {}p, codecs {} (device table)",
            self.max_height, self.codecs
        ));
        self
    }

    /// Production paths: absolute `/usr/bin/node` first (the jail's `PATH`
    /// may not carry Node even though the binary exists), `node` fallback;
    /// script discovered beside the running binary (`js-service/…` under
    /// `app_dir`), else relative `js-service/trailer-decipher.js`.
    pub fn default_paths() -> NodeTrailerResolver {
        let node = if std::path::Path::new("/usr/bin/node").is_file() {
            "/usr/bin/node".to_string()
        } else {
            "node".to_string()
        };
        let script = std::env::current_exe()
            .ok()
            .and_then(|exe| {
                exe.parent()
                    .map(|p| p.join("js-service/trailer-decipher.js"))
            })
            .filter(|p| p.is_file())
            .unwrap_or_else(|| PathBuf::from("js-service/trailer-decipher.js"));
        NodeTrailerResolver::new(node, script).with_device_limits()
    }
}

impl TrailerResolver for NodeTrailerResolver {
    fn resolve(&self, youtube_id: &str) -> Option<TrailerResolved> {
        if youtube_id.is_empty() || self.is_blocked(youtube_id) {
            return None;
        }
        // Pace youtubei: one Node spawn at a time, >=300ms between starts.
        // Hold the gate across run_node so browsing bursts cannot run N
        // concurrent decipher POST pairs and throttle the TV IP into
        // `formats=0`. The gap is kept while holding the lock.
        let mut gate = decipher_gate().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(last) = *gate {
            let elapsed = last.elapsed();
            let gap = Duration::from_millis(300);
            if elapsed < gap {
                std::thread::sleep(gap - elapsed);
            }
        }
        *gate = Some(Instant::now());
        // `_gate` holds the lock until this function returns (drop at scope end),
        // serializing all decipher starts process-wide.
        let _gate = gate;
        let (stdout, stderr, status) =
            match run_node(
                &self.node,
                &self.script,
                youtube_id,
                self.timeout,
                &self.codecs,
                self.max_height,
            ) {
                Ok(out) => out,
                Err(reason) => {
                    plx_base::eventlog::log(&format!(
                        "trailer: node child failed ({youtube_id}) — {reason}"
                    ));
                    return None;
                }
            };
        if let Some(resolved) = parse_resolved(stdout.as_str()) {
            plx_base::eventlog::log(&format!(
                "trailer: node resolved (youtube={youtube_id} itag={} height={})",
                resolved.itag, resolved.height
            ));
            return Some(resolved);
        }
        let err = extract_error(stdout.as_str()).unwrap_or_else(|| {
            format!(
                "<no parseable json, {len} bytes, status={status}>",
                len = stdout.len()
            )
        });
        if !stderr.trim().is_empty() {
            plx_base::eventlog::log(&format!(
                "trailer: node returned non-ok (youtube={youtube_id}): {err} stderr={e}",
                e = log_excerpt(&stderr)
            ));
        } else {
            plx_base::eventlog::log(&format!(
                "trailer: node returned non-ok (youtube={youtube_id}): {err}"
            ));
        }
        if err.starts_with("login_required") {
            // Every anonymous client (VISIONOS, IOS, ANDROID, TV, WEB) answers
            // "Sign in to confirm your age" for a red-band video; no client
            // identity fixes that, so mark the id and let the caller try the
            // title's next trailer instead of spawning Node for it again.
            self.block(youtube_id);
            plx_base::eventlog::log(&format!(
                "trailer: youtube id is not anonymously playable (youtube={youtube_id}) \
                 — skipping it for 6h"
            ));
        }
        None
    }

    fn blocked(&self, youtube_id: &str) -> bool {
        self.blocked_id(youtube_id)
    }

    fn max_height(&self) -> i64 {
        self.max_height as i64
    }
}

impl NodeTrailerResolver {
    fn blocked_id(&self, youtube_id: &str) -> bool {
        self.is_blocked(youtube_id)
    }

    fn is_blocked(&self, youtube_id: &str) -> bool {
        let mut map = self.blocked.lock().unwrap_or_else(|e| e.into_inner());
        match map.get(youtube_id).copied() {
            Some(at) if at.elapsed() < BLOCK_TTL => true,
            Some(_) => {
                map.remove(youtube_id);
                false
            }
            None => false,
        }
    }

    fn block(&self, youtube_id: &str) {
        let mut map = self.blocked.lock().unwrap_or_else(|e| e.into_inner());
        map.retain(|_, at| at.elapsed() < BLOCK_TTL);
        map.insert(youtube_id.to_string(), Instant::now());
    }
}

/// One line of JSON from the child, under a wall-clock cap. The returned
/// tuple is `(stdout, stderr, exit_status)`. `Err` carries a short,
/// URL-free reason for the failure (spawn failure, non-zero exit, timeout),
/// because every `None` used to be silent and a TV run could not tell a
/// missing binary from a 403 from YouTube. The URL itself is never logged.
fn run_node(
    node: &str,
    script: &PathBuf,
    youtube_id: &str,
    timeout: Duration,
    codecs: &str,
    max_height: u32,
) -> Result<(String, String, String), String> {
    let mut cmd = Command::new(node);
    cmd.env("PLX_TRAILER_CODECS", codecs)
        .env("PLX_TRAILER_MAXH", max_height.to_string())
        .arg(script)
        .arg(youtube_id)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env_remove("LD_PRELOAD");
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // Match boot.rs (start_p2p_service_inner): the expected ppid after
        // fork is THIS process's pid, not `getppid()` before spawn. Using
        // `getppid()` here makes the hook fire on every successful fork
        // and Rust reports it as EINVAL (os error 22) — the TV resolver
        // miss this fixes.
        let expected_ppid = std::process::id() as libc::pid_t;
        unsafe {
            cmd.pre_exec(move || {
                if libc::getppid() != expected_ppid {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::Other,
                        "parent died",
                    ));
                }
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("spawn {node} {script:?}: {e}"))?;
    // Log which binary/script we actually tried, so a `/usr/bin/node` vs
    // PATH fallback, or a wrong script path, is visible on the TV.
    plx_base::eventlog::log(&format!(
        "trailer: node spawning (youtube={youtube_id} node={node} script={})",
        script.display()
    ));
    // Drain both pipes from the start, on their own threads. Reading them
    // only after the child exits deadlocks a chatty child: past the ~64 KiB
    // pipe buffer its stderr write blocks until it is killed at the deadline
    // and every diagnostic is lost. The readers keep draining past the kept
    // prefix (discarding the rest) so the child can never block on a full
    // pipe, and a timed-out child's capped excerpts still reach the log.
    let out_reader = child.stdout.take().map(spawn_pipe_reader);
    let err_reader = child.stderr.take().map(spawn_pipe_reader);
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(status) = child.try_wait().map_err(|e| format!("wait: {e}"))? {
            // The child is down, so both pipes are at EOF and the readers
            // finish; joining them collects what they kept.
            let out = join_pipe_reader(out_reader);
            let err = join_pipe_reader(err_reader);
            let status_s = status.to_string();
            if !status.success() {
                return Err(format!(
                    "exit {status_s} out={} stderr={}",
                    log_excerpt(&out),
                    log_excerpt(&err)
                ));
            }
            return Ok((out, err, status_s));
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            let out = join_pipe_reader(out_reader);
            let err = join_pipe_reader(err_reader);
            return Err(format!(
                "timeout after {}s out={} stderr={}",
                timeout.as_secs(),
                log_excerpt(&out),
                log_excerpt(&err)
            ));
        }
        std::thread::sleep(Duration::from_millis(15));
    }
}

/// Bytes of a Node child's stdout/stderr kept for the log and the parse.
/// Past this the reader drains and discards (see `spawn_pipe_reader`); the
/// decipher answer is one JSON line, so this is generous headroom, not a
/// bound on any list the viewer reaches.
const NODE_PIPE_KEEP_BYTES: usize = 1024 * 1024;

/// Spawn the thread that drains one child pipe to EOF, keeping the first
/// `NODE_PIPE_KEEP_BYTES` and discarding the rest. Discarding (not stopping)
/// matters: a reader that stopped at the kept prefix would refill the pipe
/// buffer and block the child exactly as having no reader does.
fn spawn_pipe_reader<R: Read + Send + 'static>(mut pipe: R) -> std::thread::JoinHandle<String> {
    std::thread::spawn(move || {
        let mut kept: Vec<u8> = Vec::new();
        let mut chunk = [0u8; 8192];
        loop {
            match pipe.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => {
                    let room = NODE_PIPE_KEEP_BYTES.saturating_sub(kept.len());
                    let take = room.min(n);
                    if take > 0 {
                        kept.extend_from_slice(&chunk[..take]);
                    }
                }
                Err(_) => break,
            }
        }
        String::from_utf8_lossy(&kept).into_owned()
    })
}

fn join_pipe_reader(reader: Option<std::thread::JoinHandle<String>>) -> String {
    reader
        .and_then(|handle| handle.join().ok())
        .unwrap_or_default()
}

/// Truncate a child output excerpt for the event log: control runs collapse,
/// over-long text is cut. Never call this on a line containing a signed URL.
fn log_excerpt(s: &str) -> String {
    let one_line: String = s
        .trim()
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if one_line.len() > 300 {
        format!("{}…", &one_line[..300])
    } else {
        one_line
    }
}

/// The `"error":"…"` field the decipher child answers with on `ok:false`
/// (e.g. `http 403`, `no muxed mp4 (formats=0)`). `None` when stdout is not
/// that shape — the caller logs the byte count instead of the raw body,
/// because a success body carries a signed URL that must never be logged.
fn extract_error(stdout: &str) -> Option<String> {
    let line = stdout.lines().map(str::trim).find(|l| !l.is_empty())?;
    let value: serde_json::Value = serde_json::from_str(line).ok()?;
    value
        .get("error")
        .and_then(|v| v.as_str())
        .map(str::to_string)
}

/// Parse the child's single JSON line. `kind":"dash"` → a DASH pair;
/// `kind":"muxed"` (or legacy no-kind) → a single URL. Only `ok:true` with
/// an `https://` URL is a candidate; everything else is `None`.
fn parse_resolved(stdout: &str) -> Option<TrailerResolved> {
    let line = stdout.lines().map(str::trim).find(|l| !l.is_empty())?;
    let value: serde_json::Value = serde_json::from_str(line).ok()?;
    if value.get("ok").and_then(|v| v.as_bool()) != Some(true) {
        return None;
    }
    let kind = value
        .get("kind")
        .and_then(|v| v.as_str())
        .unwrap_or("muxed");
    if kind == "dash" {
        let video = value.get("video")?;
        let audio = value.get("audio")?;
        let vurl = video.get("url").and_then(|v| v.as_str())?;
        let aurl = audio.get("url").and_then(|v| v.as_str())?;
        if !(vurl.starts_with("https://")
            && vurl.contains('.')
            && aurl.starts_with("https://")
            && aurl.contains('.'))
        {
            return None;
        }
        let range = |o: &serde_json::Value, key: &str| -> (i64, i64) {
            (
                o.get(key)
                    .and_then(|r| r.get("start"))
                    .and_then(|v| v.as_i64())
                    .unwrap_or(0),
                o.get(key)
                    .and_then(|r| r.get("end"))
                    .and_then(|v| v.as_i64())
                    .unwrap_or(0),
            )
        };
        let video_range = video.get("range")?;
        let audio_range = audio.get("range")?;
        let duration_ms = value
            .get("durationSec")
            .and_then(|v| v.as_i64())
            .unwrap_or(0)
            * 1000;
        let height = video.get("height").and_then(|v| v.as_i64()).unwrap_or(0);
        let muxed = value.get("muxed");
        let muxed_url = muxed
            .and_then(|m| m.get("url"))
            .and_then(|v| v.as_str())
            .map(str::to_string);
        let muxed_itag = muxed
            .and_then(|m| m.get("itag"))
            .and_then(|v| v.as_i64())
            .unwrap_or(0);
        let muxed_height = muxed
            .and_then(|m| m.get("height"))
            .and_then(|v| v.as_i64())
            .unwrap_or(0);
        return Some(TrailerResolved {
            url: vurl.to_string(),
            itag: video.get("itag").and_then(|v| v.as_i64()).unwrap_or(0),
            height,
            is_dash: true,
            dash: Some(DashInfo {
                video_url: vurl.to_string(),
                audio_url: aurl.to_string(),
                video_itag: video.get("itag").and_then(|v| v.as_i64()).unwrap_or(0),
                audio_itag: audio.get("itag").and_then(|v| v.as_i64()).unwrap_or(140),
                width: video.get("width").and_then(|v| v.as_i64()).unwrap_or(0),
                height,
                fps: video.get("fps").and_then(|v| v.as_i64()).unwrap_or(0),
                video_mime: video
                    .get("mime")
                    .and_then(|v| v.as_str())
                    .unwrap_or("video/mp4")
                    .to_string(),
                audio_mime: audio
                    .get("mime")
                    .and_then(|v| v.as_str())
                    .unwrap_or("audio/mp4")
                    .to_string(),
                video_bitrate: video.get("bitrate").and_then(|v| v.as_i64()).unwrap_or(0),
                audio_bitrate: audio.get("bitrate").and_then(|v| v.as_i64()).unwrap_or(0),
                video_init: range(video_range, "init"),
                video_index: range(video_range, "index"),
                audio_init: range(audio_range, "init"),
                audio_index: range(audio_range, "index"),
                duration_ms,
            }),
            muxed_url,
            muxed_itag,
            muxed_height,
        });
    }
    let url = value.get("url").and_then(|v| v.as_str())?;
    if !(url.starts_with("https://") && url.contains('.')) {
        return None;
    }
    let itag = value.get("itag").and_then(|v| v.as_i64()).unwrap_or(0);
    let height = value.get("height").and_then(|v| v.as_i64()).unwrap_or(0);
    Some(TrailerResolved {
        url: url.to_string(),
        itag,
        height,
        is_dash: false,
        dash: None,
        muxed_url: Some(url.to_string()),
        muxed_itag: itag,
        muxed_height: height,
    })
}

const POS_TTL: Duration = Duration::from_secs(30 * 60);

/// Process-wide decipher pacer: one Node spawn at a time with a 300 ms gap.
/// Browsing bursts trigger N concurrent youtubei POSTs (2 per title) and
/// YouTube throttles the TV IP into `formats=0`; serializing here keeps the
/// decipher reliable without changing the per-ID single-flight.
/// Production-only: the fake resolver in tests bypasses `NodeTrailerResolver`.
fn decipher_gate() -> &'static Mutex<Option<Instant>> {
    static GATE: OnceLock<Mutex<Option<Instant>>> = OnceLock::new();
    GATE.get_or_init(|| Mutex::new(None))
}
const NEG_TTL: Duration = Duration::from_secs(60);
const MAX_ENTRIES: usize = 256;

/// `youtubeId` → resolved candidate, with the TTL split above. Interior
/// `Mutex` so `Shim` holds one instance without `RwLock` boilerplate.
#[derive(Default)]
pub struct TrailerCache {
    rows: Mutex<HashMap<String, (Instant, Option<TrailerResolved>)>>,
}

impl TrailerCache {
    pub fn new() -> TrailerCache {
        TrailerCache::default()
    }

    pub fn get(&self, youtube_id: &str) -> Option<Option<TrailerResolved>> {
        let g = self.rows.lock().unwrap_or_else(|e| e.into_inner());
        let (at, answer) = g.get(youtube_id)?;
        let ttl = if answer.is_some() { POS_TTL } else { NEG_TTL };
        (at.elapsed() < ttl).then(|| answer.clone())
    }

    pub fn insert(&self, youtube_id: &str, answer: Option<TrailerResolved>) {
        let mut g = self.rows.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        if !g.contains_key(youtube_id) {
            // Drop rows whose TTL has already run out first: a positive answer holds signed
            // URLs that can no longer be used, a negative one is a long-forgotten blip.
            g.retain(|_, (at, answer)| {
                at.elapsed() < if answer.is_some() { POS_TTL } else { NEG_TTL }
            });
            // Evict ONE row, the oldest surviving id. Clearing the whole table at the cap
            // threw away every still-valid 30-minute answer after ~21 titles (12 trailers
            // each), so browsing back paid a fresh Node spawn for each trailer.
            if g.len() >= MAX_ENTRIES {
                if let Some(oldest) = g
                    .iter()
                    .min_by_key(|(_, (at, _))| *at)
                    .map(|(id, _)| id.clone())
                {
                    g.remove(&oldest);
                }
            }
        }
        g.insert(youtube_id.to_string(), (now, answer));
    }
}

/// Cached, single-flight resolve: the `meta()` loop shape. Callers re-check
/// the cache after `Flight::claim` returns `None`; a failed fetch releases
/// the key and the waiter retries rather than reading the failure as final.
pub fn resolve_cached(
    resolver: &dyn TrailerResolver,
    cache: &TrailerCache,
    flight: &crate::shim_flight::Flight,
    youtube_id: &str,
) -> Option<TrailerResolved> {
    loop {
        if let Some(answer) = cache.get(youtube_id) {
            return answer;
        }
        let gate = format!("trailer\0{youtube_id}");
        let Some(_turn) = flight.claim(&gate) else {
            continue;
        };
        let answer = resolver.resolve(youtube_id);
        cache.insert(youtube_id, answer.clone());
        return answer;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn resolved() -> TrailerResolved {
        TrailerResolved {
            url: "https://cdn.example/trailer.mp4?token=abc".into(),
            itag: 22,
            height: 720,
            is_dash: false,
            dash: None,
            muxed_url: Some("https://cdn.example/trailer.mp4?token=abc".into()),
            muxed_itag: 22,
            muxed_height: 720,
        }
    }

    #[test]
    fn cache_hits_positive_and_negative_within_their_ttl() {
        let cache = TrailerCache::new();
        cache.insert("a", Some(resolved()));
        cache.insert("b", None);
        assert_eq!(cache.get("a"), Some(Some(resolved())));
        assert_eq!(cache.get("b"), Some(None));
        assert_eq!(cache.get("missing"), None);
    }

    #[test]
    fn a_full_cache_evicts_only_the_oldest_entry() {
        let cache = TrailerCache::new();
        for i in 0..MAX_ENTRIES {
            cache.insert(&format!("id-{i}"), Some(resolved()));
        }
        cache.insert("new", Some(resolved()));
        assert_eq!(cache.get("id-0"), None, "the oldest id should be evicted");
        for i in 1..MAX_ENTRIES {
            assert_eq!(
                cache.get(&format!("id-{i}")),
                Some(Some(resolved())),
                "every other still-valid answer must survive"
            );
        }
        assert_eq!(cache.get("new"), Some(Some(resolved())));
        // Updating an existing id at the cap is not an eviction.
        cache.insert("id-1", Some(resolved()));
        assert_eq!(cache.get("id-2"), Some(Some(resolved())));
        assert_eq!(cache.rows.lock().unwrap().len(), MAX_ENTRIES);
    }

    #[test]
    fn resolve_cached_shares_one_spawn() {
        struct SlowResolver {
            calls: std::sync::atomic::AtomicUsize,
        }
        impl TrailerResolver for SlowResolver {
            fn resolve(&self, _youtube_id: &str) -> Option<TrailerResolved> {
                self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                std::thread::sleep(Duration::from_millis(80));
                Some(resolved())
            }
        }
        let resolver = SlowResolver {
            calls: std::sync::atomic::AtomicUsize::new(0),
        };
        let cache = TrailerCache::new();
        let flight = crate::shim_flight::Flight::default();
        std::thread::scope(|scope| {
            for _ in 0..2 {
                let (resolver, cache, flight) = (&resolver, &cache, &flight);
                scope.spawn(move || {
                    assert_eq!(
                        resolve_cached(resolver, cache, flight, "youtube123"),
                        Some(resolved())
                    );
                });
            }
        });
        assert_eq!(resolver.calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    /// YouTube refuses age-restricted trailers to every anonymous client, so a
    /// `login_required` answer is permanent for the process (six hours) and
    /// must not cost a Node spawn on every later open.
    #[test]
    fn an_age_gated_id_is_remembered_as_blocked() {
        let resolver = NodeTrailerResolver::new(
            "node".into(),
            std::path::PathBuf::from("js-service/trailer-decipher.js"),
        );
        assert!(!resolver.blocked("BBBBBBBBBBB"));
        resolver.block("BBBBBBBBBBB");
        assert!(resolver.blocked("BBBBBBBBBBB"));
        assert!(!resolver.blocked("CCCCCCCCCCC"));
    }

    #[test]
    fn parse_accepts_only_ok_https_lines() {
        let want = resolved();
        assert_eq!(
            parse_resolved(
                r#"{"ok":true,"url":"https://cdn.example/trailer.mp4?token=abc","itag":22,"height":720}"#
            ),
            Some(want)
        );
        assert_eq!(parse_resolved(r#"{"ok":false,"error":"stub"}"#), None);
        assert_eq!(parse_resolved("not json"), None);
        assert_eq!(
            parse_resolved(r#"{"ok":true,"url":"/library/parts/1/0/file.mp4"}"#),
            None
        );
    }

    #[test]
    fn parse_dash_pair() {
        let text = r#"{"ok":true,"kind":"dash","video":{"url":"https://example.com/v?sig=abc&exp=1","itag":137,"width":1920,"height":1080,"fps":24,"mime":"video/mp4; codecs=\"avc1.640028\"","bitrate":4000000,"range":{"init":{"start":0,"end":740},"index":{"start":741,"end":2000},"contentLength":42834313}},"audio":{"url":"https://example.com/a?sig=def&exp=1","itag":140,"mime":"audio/mp4; codecs=\"mp4a.40.2\"","bitrate":128000,"range":{"init":{"start":0,"end":600},"index":{"start":601,"end":1500},"contentLength":1000000}},"durationSec":145,"muxed":{"url":"https://example.com/m?sig=xyz","itag":18,"height":360}}"#;
        let r = parse_resolved(text).expect("a dash pair parses");
        assert!(r.is_dash);
        assert_eq!(r.height, 1080);
        let d = r.dash.as_ref().unwrap();
        assert_eq!(d.video_itag, 137);
        assert_eq!(d.audio_itag, 140);
        assert_eq!(d.video_init, (0, 740));
        assert_eq!(d.video_index, (741, 2000));
        assert_eq!(d.duration_ms, 145_000);
        assert_eq!(
            r.muxed_url.as_deref(),
            Some("https://example.com/m?sig=xyz")
        );
        assert_eq!(r.muxed_height, 360);
    }

    #[test]
    fn extract_error_reads_short_reason_without_url() {
        assert_eq!(
            extract_error(r#"{"ok":false,"error":"http 403"}"#).as_deref(),
            Some("http 403")
        );
        assert_eq!(
            extract_error(r#"{"ok":false,"error":"no muxed mp4 (formats=0)"}"#).as_deref(),
            Some("no muxed mp4 (formats=0)")
        );
        // A success body must not leak its signed URL through the error path.
        assert_eq!(
            extract_error(r#"{"ok":true,"url":"https://cdn.example/trailer.mp4?token=abc"}"#),
            None
        );
        assert_eq!(extract_error("not json"), None);
    }

    #[test]
    fn log_excerpt_collapses_and_truncates() {
        assert_eq!(log_excerpt("  http   403\n"), "http 403");
        let long = "a".repeat(500);
        assert!(log_excerpt(&long).len() <= 310);
    }

    #[test]
    fn pipe_reader_keeps_only_the_first_mib() {
        let flood = vec![b'x'; NODE_PIPE_KEEP_BYTES + 4096];
        let reader = spawn_pipe_reader(std::io::Cursor::new(flood));
        let kept = reader.join().expect("pipe reader thread");
        assert_eq!(kept.len(), NODE_PIPE_KEEP_BYTES);
        assert!(kept.bytes().all(|b| b == b'x'));
    }

    /// Regression: a child writing more than the ~64 KiB pipe buffer must
    /// not block just because nobody reads until it exits. The writer
    /// thread here can only finish (and so can the reader, at EOF) when
    /// `spawn_pipe_reader` drains concurrently.
    #[cfg(unix)]
    #[test]
    fn pipe_reader_drains_a_writer_past_the_pipe_buffer() {
        use std::io::Write;
        use std::os::unix::io::FromRawFd;
        let mut fds = [0; 2];
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        let mut write_end = unsafe { std::fs::File::from_raw_fd(fds[1]) };
        let read_end = unsafe { std::fs::File::from_raw_fd(fds[0]) };
        let reader = spawn_pipe_reader(read_end);
        let writer = std::thread::spawn(move || {
            let _ = write_end.write_all(&vec![b'e'; 256 * 1024]);
        });
        writer.join().expect("writer past the pipe buffer");
        // The writer's end closed when its thread vanished, so the reader
        // sees EOF and returns everything it kept.
        let kept = reader.join().expect("pipe reader thread");
        assert_eq!(kept.len(), 256 * 1024);
        assert!(kept.bytes().all(|b| b == b'e'));
    }

}
