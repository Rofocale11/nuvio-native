//! `GET /metrics`: Prometheus text format 0.0.4.
//!
//! A scrape only loads atomics, takes one [`seedpipe_store::PoolStats`] snapshot
//! and a few short std locks; it never messages a torrent actor. Labels take
//! values from fixed sets only (no info hashes or peers).

use std::{
    fmt::{Display, Write as _},
    sync::{Arc, atomic::Ordering},
};

use axum::{
    Extension,
    extract::State,
    http::header,
    response::{IntoResponse, Response},
};
use seedpipe_engine::{CounterVec, Engine, HistogramSnapshot, metrics as labels};

use crate::telemetry::ProfileName;

/// Process and host figures the host binary reads on each scrape. A field left
/// `None` (not readable on this platform) produces no sample: never a fake 0.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct HostSample {
    /// Resident set size.
    pub resident_memory_bytes: Option<u64>,
    /// High-water mark of the resident set size.
    pub resident_memory_peak_bytes: Option<u64>,
    /// Virtual memory size.
    pub virtual_memory_bytes: Option<u64>,
    pub open_fds: Option<u64>,
    /// The soft descriptor limit.
    pub max_fds: Option<u64>,
    /// User plus system CPU time.
    pub cpu_seconds: Option<f64>,
    /// Unix time the process started.
    pub start_time_seconds: Option<f64>,
    pub threads: Option<u64>,
    pub memory_total_bytes: Option<u64>,
    pub memory_available_bytes: Option<u64>,
    /// Largest piece cache this host allows.
    pub cache_limit_bytes: Option<u64>,
    /// Free space an unprivileged writer has on the state directory's file
    /// system, so a client can tell why saving torrents fails.
    pub state_free_bytes: Option<u64>,
}

/// Reads a [`HostSample`]; it runs in the `/metrics` handler, so it must be
/// cheap and must not block.
pub type HostSampler = Arc<dyn Fn() -> HostSample + Send + Sync>;

#[derive(Clone)]
pub(crate) struct HostMetrics(pub(crate) HostSampler);

pub(crate) async fn metrics(
    State(engine): State<Engine>,
    profile: Option<Extension<ProfileName>>,
    host: Option<Extension<HostMetrics>>,
) -> Response {
    let host = host.map(|Extension(HostMetrics(sample))| sample());
    let mut out = Writer::default();
    render(&engine, profile.map(|Extension(p)| p.0), &mut out);
    if let Some(host) = &host {
        render_host(host, &mut out);
    }
    (
        [
            (
                header::CONTENT_TYPE,
                "text/plain; version=0.0.4; charset=utf-8",
            ),
            (header::CACHE_CONTROL, "no-store"),
        ],
        out.finish(),
    )
        .into_response()
}

fn render(engine: &Engine, profile: Option<&'static str>, out: &mut Writer) {
    let config = engine.config();
    let totals = engine.metrics();
    let load = |counter: &std::sync::atomic::AtomicU64| counter.load(Ordering::Relaxed);
    let sched = &totals.sched;

    out.family(
        "seedpipe_build_info",
        Kind::Gauge,
        "Build of this server (always 1).",
    );
    // `commit` is empty when the build did not record one (a plain `cargo build`).
    let version = seedpipe_types::build::VERSION;
    let commit = seedpipe_types::build::COMMIT.unwrap_or("");
    match profile {
        Some(profile) => out.sample(
            "seedpipe_build_info",
            &[
                ("version", version),
                ("commit", commit),
                ("profile", profile),
            ],
            1,
        ),
        None => out.sample(
            "seedpipe_build_info",
            &[("version", version), ("commit", commit)],
            1,
        ),
    }
    out.gauge(
        "seedpipe_engine_uptime_seconds",
        "Time since the engine started.",
        engine.uptime().as_secs_f64(),
    );

    let torrents = engine.list();
    let (mut peers, mut seeders, mut asleep, mut dials, mut target) = (0, 0, 0, 0, 0);
    let (mut unchoked, mut on_wire, mut resident, mut partial, mut banned) = (0, 0u64, 0, 0, 0);
    for t in &torrents {
        let c = t.counters();
        peers += c.peers_open.load(Ordering::Relaxed);
        seeders += c.connected_seeders.load(Ordering::Relaxed);
        unchoked += c.unchoked.load(Ordering::Relaxed);
        on_wire += c.requests_on_wire.load(Ordering::Relaxed);
        resident += c.pieces_resident.load(Ordering::Relaxed);
        partial += c.pieces_partial.load(Ordering::Relaxed);
        banned += c.banned_ips.load(Ordering::Relaxed);
        if c.asleep.load(Ordering::Acquire) {
            asleep += 1;
        } else {
            dials += c.dials_in_flight();
            target += t.peer_target();
        }
    }
    out.gauge(
        "seedpipe_torrents",
        "Torrents loaded in the engine (awake or asleep).",
        torrents.len(),
    );
    out.gauge(
        "seedpipe_torrents_asleep",
        "Loaded torrents asleep: no peers, cache released.",
        asleep,
    );
    out.gauge(
        "seedpipe_torrents_stored",
        "Torrents in the persistent store, loaded or not.",
        engine.stored_count(),
    );
    out.gauge(
        "seedpipe_peers",
        "Connected peers, excluding ones being disconnected.",
        peers,
    );
    out.gauge(
        "seedpipe_peers_seeders",
        "Connected peers that have every piece.",
        seeders,
    );
    out.gauge(
        "seedpipe_peers_unchoked",
        "Connected peers unchoking us (sampled each second).",
        unchoked,
    );
    out.gauge(
        "seedpipe_banned_ips",
        "Bans for bad data (whole IPs plus single listen addresses), summed over loaded torrents.",
        banned,
    );
    out.counter(
        "seedpipe_peer_bans_total",
        "Peers disconnected and banned for sending bad data.",
        load(&sched.peer_bans),
    );
    out.gauge(
        "seedpipe_dials_in_flight",
        "Outbound peer connection attempts in progress.",
        dials,
    );
    out.gauge(
        "seedpipe_peer_target",
        "Connected-peer target summed over awake torrents.",
        target,
    );
    out.counter_vec(
        "seedpipe_peer_dials_total",
        "Outbound peer connection attempts, by outcome.",
        "result",
        &totals.peer_dials,
    );
    out.counter_vec(
        "seedpipe_known_peer_dials_total",
        "Outbound dials to peers remembered from earlier connections, by outcome.",
        "result",
        &totals.known_peer_dials,
    );
    out.counter(
        "seedpipe_peers_discovered_total",
        "Peer addresses found by discovery (trackers, DHT, PEX), repeats included.",
        load(&totals.peers_discovered),
    );
    out.family(
        "seedpipe_inbound_connections_total",
        Kind::Counter,
        "Inbound peer connections, by transport and outcome (accepted: handshake done and handed to the torrent).",
    );
    for (transport, by_result) in labels::TRANSPORTS.iter().zip(&totals.inbound) {
        for (result, n) in by_result.iter() {
            out.sample(
                "seedpipe_inbound_connections_total",
                &[("transport", transport), ("result", result)],
                n,
            );
        }
    }
    out.gauge(
        "seedpipe_magnets_resolving",
        "Magnets whose metadata is being fetched.",
        engine.magnets_resolving(),
    );
    out.counter_vec(
        "seedpipe_magnet_resolutions_total",
        "Magnet metadata lookups finished, by outcome.",
        "result",
        &totals.magnet_resolutions,
    );
    out.counter(
        "seedpipe_torrent_wakes_total",
        "Sleeping torrents woken up (by a stream or a peer request).",
        load(&totals.torrent_wakes),
    );
    out.counter_vec(
        "seedpipe_blocked_peers_total",
        "Peer addresses the IP blocklist refused, by direction (outbound: candidates and dials, repeats included).",
        "direction",
        &totals.blocked_peers,
    );
    out.counter_vec(
        "seedpipe_encrypted_connections_total",
        "Peer connections that completed an MSE/PE exchange, by direction (a magnet metadata fetch counts once the torrent takes the connection over).",
        "direction",
        &totals.encrypted_peers,
    );
    out.gauge(
        "seedpipe_blocklist_ranges",
        "Address ranges in the IP blocklist (0 without one or before it is first needed).",
        engine.blocklist_ranges().unwrap_or(0),
    );
    out.counter(
        "seedpipe_actor_panics_total",
        "Torrent actors that panicked; each was restarted, or after repeated panics its torrent failed.",
        load(&totals.actor_panics),
    );

    let readers = crate::telemetry::readers(engine, &torrents);
    out.gauge(
        "seedpipe_streams_active",
        "Player streams reading (not paused).",
        readers.active,
    );
    out.gauge(
        "seedpipe_streams_paused",
        "Player streams whose player stopped reading.",
        readers.paused,
    );
    out.gauge(
        "seedpipe_streams_waiting",
        "Active player streams waiting for data.",
        readers.waiting,
    );
    out.gauge(
        "seedpipe_streams_stalled",
        "Active player streams waiting past the stall warning threshold.",
        readers.stalled,
    );
    out.gauge(
        "seedpipe_streams_slow",
        "Active player streams downloading slower than playback.",
        readers.slow,
    );
    out.gauge(
        "seedpipe_prebuffers_active",
        "Prebuffer sessions in progress.",
        readers.prebuffers,
    );
    out.counter(
        "seedpipe_stall_warnings_total",
        "Stream waits that reached the stall warning threshold.",
        load(&totals.stall_warnings),
    );
    out.counter_vec(
        "seedpipe_stream_opens_total",
        "Streams opened, by kind.",
        "kind",
        &totals.stream_opens,
    );
    out.counter(
        "seedpipe_stream_served_bytes_total",
        "Bytes delivered to players.",
        load(&totals.stream_served_bytes),
    );
    out.counter(
        "seedpipe_stream_failures_total",
        "Player streams ended by the watchdog after the stall timeout.",
        totals.stream_failures.iter().map(|(_, n)| n).sum::<u64>(),
    );
    out.counter_vec(
        "seedpipe_stream_stall_failures_total",
        "Player streams ended by the watchdog, by cause (no holder, holder but no progress, hard limit).",
        "cause",
        &totals.stream_failures,
    );
    out.counter_vec(
        "seedpipe_stream_watchdog_escalations_total",
        "Stall watchdog steps reached by waiting streams (1 widen, 2 rediscover, 3 warn).",
        "level",
        &totals.watchdog_escalations,
    );
    out.histogram(
        "seedpipe_stream_first_byte_seconds",
        "Time from a player stream opening to its first byte served.",
        &totals.stream_first_byte.snapshot(),
    );

    out.counter(
        "seedpipe_downloaded_bytes_total",
        "Piece payload received from peers, excluding duplicates.",
        load(&totals.downloaded_bytes),
    );
    out.counter(
        "seedpipe_uploaded_bytes_total",
        "Piece payload uploaded to peers.",
        load(&totals.uploaded_bytes),
    );
    out.gauge(
        "seedpipe_upload_queued_bytes",
        "Upload payload queued to peers, pinning cached pieces (capped engine-wide).",
        engine.upload_queued_bytes(),
    );
    out.counter(
        "seedpipe_duplicate_received_bytes_total",
        "Blocks received that another peer had already delivered.",
        load(&totals.duplicate_bytes),
    );
    out.counter(
        "seedpipe_pieces_verified_total",
        "Pieces that passed their hash check.",
        load(&totals.pieces_verified),
    );
    out.counter(
        "seedpipe_hash_failures_total",
        "Pieces that failed their hash check.",
        load(&totals.hash_failures),
    );

    // Scheduler counters reach the totals about once a second per torrent.
    out.gauge(
        "seedpipe_requests_on_wire",
        "Block requests sent and awaiting data (sampled each second).",
        on_wire,
    );
    out.gauge(
        "seedpipe_pieces_resident",
        "Verified pieces held in memory (sampled each second).",
        resident,
    );
    out.gauge(
        "seedpipe_pieces_partial",
        "Pieces partly downloaded (sampled each second).",
        partial,
    );
    out.counter(
        "seedpipe_sched_requests_total",
        "Block requests sent to peers, duplicates included.",
        load(&sched.requests),
    );
    out.counter(
        "seedpipe_sched_duplicate_requests_total",
        "Block requests sent for a block already requested from another peer.",
        load(&sched.duplicate_requests),
    );
    out.counter(
        "seedpipe_sched_duplicate_request_bytes_total",
        "Bytes asked for by duplicate block requests.",
        load(&sched.duplicate_request_bytes),
    );
    out.counter_vec(
        "seedpipe_sched_cancels_total",
        "Block requests withdrawn: cancel sent to the peer, or retracted before sending.",
        "kind",
        &sched.cancels,
    );
    out.counter(
        "seedpipe_sched_cancelled_arrived_total",
        "Blocks that arrived after their request was cancelled.",
        load(&sched.cancelled_arrived),
    );
    out.counter_vec(
        "seedpipe_sched_blocks_received_total",
        "Blocks received for a piece in progress, accepted or already held.",
        "result",
        &sched.blocks_received,
    );
    out.counter(
        "seedpipe_sched_request_timeouts_total",
        "Block requests that timed out and were reassigned to another peer.",
        load(&sched.request_timeouts),
    );
    out.counter_vec(
        "seedpipe_sched_piece_resets_total",
        "Pieces dropped and restarted: failed hash, or abandoned under memory pressure.",
        "reason",
        &sched.piece_resets,
    );
    out.counter(
        "seedpipe_sched_evictions_total",
        "Verified pieces evicted from memory.",
        load(&sched.evictions),
    );

    let cache = engine.pool().stats();
    let slab = seedpipe_types::SLAB_LEN as u64;
    out.gauge(
        "seedpipe_cache_configured_bytes",
        "Configured piece cache size.",
        config.cache_bytes,
    );
    out.gauge(
        "seedpipe_cache_capacity_bytes",
        "Piece cache cap in effect (raised to hold 4 pieces of the largest torrent, and by the cache burst).",
        cache.cap * slab,
    );
    let burst = engine.burst_status();
    out.gauge(
        "seedpipe_cache_burst_limit_bytes",
        "Most the piece cache cap may burst to now: the configured burst within the platform's allowance (the configured cap when off).",
        burst.limit,
    );
    out.gauge(
        "seedpipe_cache_burst_target_bytes",
        "Piece cache cap the burst wants now (the configured cap unless a reader is download-bound).",
        burst.target,
    );
    out.gauge(
        "seedpipe_cache_charged_bytes",
        "Cache charged against the cap: reservations, orphans and provisional charges.",
        cache.used * slab,
    );
    out.gauge(
        "seedpipe_cache_live_bytes",
        "Cache slabs holding piece data.",
        cache.live * slab,
    );
    out.gauge(
        "seedpipe_cache_orphan_bytes",
        "Live cache slabs whose torrent reservation was already released.",
        cache.orphans * slab,
    );
    out.gauge(
        "seedpipe_cache_hot_free_bytes",
        "Free cache slabs still committed in memory for reuse.",
        cache.hot * slab,
    );
    out.gauge(
        "seedpipe_cache_arenas",
        "Cache memory arenas mapped.",
        cache.arenas,
    );
    out.counter(
        "seedpipe_cache_steals_total",
        "Verified pieces evicted from idle torrents for another torrent.",
        cache.steals,
    );
    out.counter(
        "seedpipe_cache_decommits_total",
        "Calls returning free cache pages to the OS.",
        cache.decommit_calls,
    );
    out.counter(
        "seedpipe_cache_arenas_unmapped_total",
        "Idle cache arenas unmapped.",
        cache.arenas_unmapped,
    );

    let port = engine.peer_port();
    out.gauge(
        "seedpipe_bt_listening",
        "1 when peers can connect in (a peer port is bound, the configured one or a fallback).",
        u8::from(port != 0),
    );
    out.gauge(
        "seedpipe_bt_port",
        "Peer port (0 when not listening).",
        port,
    );
    let dht_nodes = engine.dht_nodes();
    out.gauge(
        "seedpipe_dht_running",
        "1 when the DHT is running (it starts on first use).",
        u8::from(dht_nodes.is_some()),
    );
    out.gauge(
        "seedpipe_dht_nodes",
        "Nodes in the DHT routing tables (0 while not running).",
        dht_nodes.unwrap_or(0),
    );

    out.counter(
        "seedpipe_store_write_failures_total",
        "Writes of torrent records or metadata to the store that failed.",
        load(&totals.store_write_failures),
    );
    out.gauge(
        "seedpipe_store_last_save_timestamp_seconds",
        "Unix time of the last successful store write (0 = none since start).",
        load(&totals.store_last_save),
    );
    let persistence = engine.persistence();
    out.family(
        "seedpipe_persistence_enabled",
        Kind::Gauge,
        "1 when torrents and resume positions survive a restart; reason ok, off (not configured) or error (the store failed to open).",
    );
    out.sample(
        "seedpipe_persistence_enabled",
        &[("reason", persistence)],
        u8::from(persistence == "ok"),
    );
    out.gauge(
        "seedpipe_store_pending_records",
        "Torrent records not yet durable: unsaved, or with resume changes pending.",
        engine.pending_records(),
    );

    out.gauge(
        "seedpipe_config_peers_per_torrent",
        "Setting: connected peers per torrent.",
        config.peer_target,
    );
    out.gauge(
        "seedpipe_config_dials_per_torrent",
        "Setting: concurrent dials per torrent.",
        config.dial_concurrency,
    );
    out.gauge(
        "seedpipe_config_stall_warning_seconds",
        "Setting: stream wait that counts as a stall warning.",
        micros_to_seconds(config.sched.stall_ladder[2]),
    );
    out.gauge(
        "seedpipe_config_stall_timeout_seconds",
        "Setting: stream wait with no progress after which the stream fails.",
        micros_to_seconds(config.sched.stall_ladder[3]),
    );
    out.gauge(
        "seedpipe_config_stall_hard_limit_seconds",
        "Setting: stream wait on one piece after which the stream fails even while data arrives.",
        micros_to_seconds(
            config
                .sched
                .stall_hard_limit
                .max(config.sched.stall_ladder[3]),
        ),
    );
    out.gauge(
        "seedpipe_config_hash_threads",
        "Hash threads in use.",
        engine.hash_threads(),
    );
    out.gauge(
        "seedpipe_config_dht_enabled",
        "Setting: 1 when the DHT may be used.",
        u8::from(config.dht),
    );
    out.gauge(
        "seedpipe_config_public_trackers_enabled",
        "Setting: 1 when torrents that are not private also ask public trackers.",
        u8::from(config.dht && config.public_trackers),
    );
    out.gauge(
        "seedpipe_config_upnp_enabled",
        "Setting: 1 when the peer port is mapped by UPnP.",
        u8::from(config.upnp),
    );
    out.gauge(
        "seedpipe_config_natpmp_enabled",
        "Setting: 1 when the peer port is mapped by NAT-PMP or PCP.",
        u8::from(config.natpmp),
    );
    out.gauge(
        "seedpipe_config_lsd_enabled",
        "Setting: 1 when local service discovery (BEP 14) finds LAN peers.",
        u8::from(config.lsd),
    );
    let (download, upload) = engine.rate_limits();
    out.gauge(
        "seedpipe_config_download_limit_bytes_per_second",
        "Setting: engine-wide download limit (0: none).",
        download,
    );
    out.gauge(
        "seedpipe_config_upload_limit_bytes_per_second",
        "Setting: engine-wide upload limit (0: none).",
        upload,
    );
    render_http(out);
}

/// The HTTP listeners' connection slots (every listener in the process).
fn render_http(out: &mut Writer) {
    use crate::conn_limit::{DROPPED, OPEN, REFUSED_CLIENT, REFUSED_FULL};
    out.gauge(
        "seedpipe_http_connections",
        "Open HTTP connections.",
        OPEN.load(Ordering::Relaxed),
    );
    out.gauge(
        "seedpipe_http_connections_limit",
        "Most HTTP connections per listener.",
        crate::MAX_CONNECTIONS,
    );
    out.gauge(
        "seedpipe_http_connections_per_client_limit",
        "Most HTTP connections per listener from one non-loopback client.",
        crate::MAX_CONNECTIONS_PER_CLIENT,
    );
    let name = "seedpipe_http_connections_refused_total";
    out.family(
        name,
        Kind::Counter,
        "HTTP connections answered 503 at once: every slot taken (full) or the client's share taken (client).",
    );
    out.sample(
        name,
        &[("reason", "full")],
        REFUSED_FULL.load(Ordering::Relaxed),
    );
    out.sample(
        name,
        &[("reason", "client")],
        REFUSED_CLIENT.load(Ordering::Relaxed),
    );
    out.counter(
        "seedpipe_http_connections_dropped_total",
        "HTTP connections over a limit closed without an answer, because as many as may be were already being answered 503.",
        DROPPED.load(Ordering::Relaxed),
    );
    crate::http_metrics::render(out);
}

/// Tier 4: process and host figures. The `process_*` names and help follow the
/// Prometheus client conventions, so stock dashboards work.
fn render_host(h: &HostSample, out: &mut Writer) {
    out.gauge_opt(
        "process_resident_memory_bytes",
        "Resident memory size in bytes.",
        h.resident_memory_bytes,
    );
    out.gauge_opt(
        "process_virtual_memory_bytes",
        "Virtual memory size in bytes.",
        h.virtual_memory_bytes,
    );
    out.gauge_opt(
        "process_open_fds",
        "Number of open file descriptors.",
        h.open_fds,
    );
    out.gauge_opt(
        "process_max_fds",
        "Maximum number of open file descriptors.",
        h.max_fds,
    );
    if let Some(cpu) = h.cpu_seconds {
        out.counter(
            "process_cpu_seconds_total",
            "Total user and system CPU time spent in seconds.",
            cpu,
        );
    }
    out.gauge_opt(
        "process_start_time_seconds",
        "Start time of the process since unix epoch in seconds.",
        h.start_time_seconds,
    );
    out.gauge_opt(
        "seedpipe_process_resident_memory_peak_bytes",
        "Peak resident memory size in bytes since the process started.",
        h.resident_memory_peak_bytes,
    );
    out.gauge_opt(
        "seedpipe_process_threads",
        "Threads in the process.",
        h.threads,
    );
    out.gauge_opt(
        "seedpipe_host_memory_total_bytes",
        "Physical memory of the host (MemTotal).",
        h.memory_total_bytes,
    );
    out.gauge_opt(
        "seedpipe_host_memory_available_bytes",
        "Memory available for new allocations without swapping (MemAvailable).",
        h.memory_available_bytes,
    );
    out.gauge_opt(
        "seedpipe_host_cache_limit_bytes",
        "Largest piece cache this host allows (a quarter of its memory, at least 32 MiB).",
        h.cache_limit_bytes,
    );
    out.gauge_opt(
        "seedpipe_host_state_free_bytes",
        "Free space on the file system of the state directory, for an unprivileged writer.",
        h.state_free_bytes,
    );
}

fn micros_to_seconds(micros: u64) -> f64 {
    micros as f64 / 1e6
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    Counter,
    Gauge,
    Histogram,
}

impl Kind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Counter => "counter",
            Self::Gauge => "gauge",
            Self::Histogram => "histogram",
        }
    }
}

/// Builds the exposition text: [`Writer::family`] once per metric, then its
/// samples. Writing to a `String` cannot fail, so results are ignored.
#[derive(Default)]
pub(crate) struct Writer {
    out: String,
}

impl Writer {
    pub(crate) fn finish(self) -> String {
        self.out
    }

    /// `# HELP` and `# TYPE` for a family; its samples follow.
    pub(crate) fn family(&mut self, name: &str, kind: Kind, help: &str) {
        debug_assert!(kind != Kind::Counter || name.ends_with("_total"));
        let _ = writeln!(
            self.out,
            "# HELP {name} {}",
            help.replace('\\', "\\\\").replace('\n', "\\n")
        );
        let _ = writeln!(self.out, "# TYPE {name} {}", kind.as_str());
    }

    /// One sample of the current family; `labels` take bounded, fixed values.
    pub(crate) fn sample(&mut self, name: &str, labels: &[(&str, &str)], value: impl Display) {
        self.labeled(name, labels, None, value);
    }

    fn labeled(
        &mut self,
        name: &str,
        labels: &[(&str, &str)],
        le: Option<&str>,
        value: impl Display,
    ) {
        self.out.push_str(name);
        if !labels.is_empty() || le.is_some() {
            self.out.push('{');
            let le = le.map(|le| ("le", le));
            for (i, (key, value)) in labels.iter().chain(le.as_ref()).enumerate() {
                if i > 0 {
                    self.out.push(',');
                }
                let _ = write!(self.out, "{key}=\"");
                for c in value.chars() {
                    match c {
                        '\\' => self.out.push_str("\\\\"),
                        '"' => self.out.push_str("\\\""),
                        '\n' => self.out.push_str("\\n"),
                        c => self.out.push(c),
                    }
                }
                self.out.push('"');
            }
            self.out.push('}');
        }
        let _ = writeln!(self.out, " {value}");
    }

    pub(crate) fn gauge(&mut self, name: &str, help: &str, value: impl Display) {
        self.family(name, Kind::Gauge, help);
        self.sample(name, &[], value);
    }

    /// A gauge when `value` is known; nothing at all otherwise.
    pub(crate) fn gauge_opt(&mut self, name: &str, help: &str, value: Option<impl Display>) {
        if let Some(value) = value {
            self.gauge(name, help, value);
        }
    }

    pub(crate) fn counter(&mut self, name: &str, help: &str, value: impl Display) {
        self.family(name, Kind::Counter, help);
        self.sample(name, &[], value);
    }

    /// A counter family with one label taking each of `values`' fixed labels.
    pub(crate) fn counter_vec<const N: usize>(
        &mut self,
        name: &str,
        help: &str,
        label: &str,
        values: &CounterVec<N>,
    ) {
        self.family(name, Kind::Counter, help);
        for (value, n) in values.iter() {
            self.sample(name, &[(label, value)], n);
        }
    }

    /// A histogram family with one unlabeled series (durations in seconds).
    pub(crate) fn histogram<const N: usize>(
        &mut self,
        name: &str,
        help: &str,
        snapshot: &HistogramSnapshot<N>,
    ) {
        self.family(name, Kind::Histogram, help);
        self.histogram_series(name, &[], snapshot);
    }

    /// The `_bucket`, `_sum` and `_count` samples of one histogram series, after
    /// [`Writer::family`]. `labels` must not contain `le`.
    pub(crate) fn histogram_series<const N: usize>(
        &mut self,
        name: &str,
        labels: &[(&str, &str)],
        snapshot: &HistogramSnapshot<N>,
    ) {
        let bucket = format!("{name}_bucket");
        let mut le = String::new();
        for (&bound, &count) in snapshot.bounds_micros.iter().zip(&snapshot.cumulative) {
            le.clear();
            let _ = write!(le, "{}", micros_to_seconds(bound));
            self.labeled(&bucket, labels, Some(&le), count);
        }
        self.labeled(&bucket, labels, Some("+Inf"), snapshot.count);
        self.sample(
            &format!("{name}_sum"),
            labels,
            micros_to_seconds(snapshot.sum_micros),
        );
        self.sample(&format!("{name}_count"), labels, snapshot.count);
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{HashMap, HashSet};

    use super::*;

    /// Check the exposition rules this module promises.
    fn validate(text: &str) {
        let mut types: HashMap<String, String> = HashMap::new();
        let mut helps: HashSet<String> = HashSet::new();
        let mut series: HashSet<String> = HashSet::new();
        let mut current: Option<String> = None;
        // Histogram bucket checks: (series key without le) -> last cumulative.
        let mut last_bucket: HashMap<String, (f64, String)> = HashMap::new();
        let mut inf: HashMap<String, f64> = HashMap::new();
        for line in text.lines() {
            if let Some(rest) = line.strip_prefix("# HELP ") {
                let name = rest.split(' ').next().unwrap_or_default().to_string();
                assert!(helps.insert(name.clone()), "second HELP for {name}");
                assert!(!types.contains_key(&name), "HELP after TYPE for {name}");
                current = Some(name);
                continue;
            }
            if let Some(rest) = line.strip_prefix("# TYPE ") {
                let mut parts = rest.split(' ');
                let name = parts.next().unwrap_or_default().to_string();
                let kind = parts.next().unwrap_or_default().to_string();
                assert!(helps.contains(&name), "TYPE before HELP for {name}");
                assert_eq!(current.as_deref(), Some(name.as_str()));
                if kind == "counter" {
                    assert!(
                        name.ends_with("_total"),
                        "counter {name} must end in _total"
                    );
                }
                assert!(types.insert(name, kind).is_none(), "second TYPE");
                continue;
            }
            assert!(!line.starts_with('#'), "stray comment {line}");
            let (key, value) = line.rsplit_once(' ').unwrap_or_default();
            let value: f64 = match value {
                "+Inf" => f64::INFINITY,
                v => v.parse().unwrap_or_else(|_| panic!("bad value in {line}")),
            };
            let name = key.split('{').next().unwrap_or_default();
            let family = current
                .clone()
                .unwrap_or_else(|| panic!("sample before HELP: {line}"));
            let kind = types.get(&family).cloned().unwrap_or_default();
            if kind == "histogram" {
                let suffix = name.strip_prefix(family.as_str()).unwrap_or_default();
                assert!(
                    matches!(suffix, "_bucket" | "_sum" | "_count"),
                    "{name} is not part of histogram {family}"
                );
                if suffix == "_bucket" {
                    let (labels, le) = key
                        .rsplit_once(",le=\"")
                        .or_else(|| key.rsplit_once("{le=\""))
                        .unwrap_or_else(|| panic!("bucket without le: {line}"));
                    let le = le.trim_end_matches("\"}");
                    if let Some((prev, prev_le)) = last_bucket.get(labels) {
                        assert_ne!(prev_le, "+Inf", "bucket after +Inf: {line}");
                        assert!(value >= *prev, "buckets not cumulative: {line}");
                    }
                    last_bucket.insert(labels.to_string(), (value, le.to_string()));
                    if le == "+Inf" {
                        inf.insert(labels.to_string(), value);
                    }
                }
            } else {
                assert_eq!(name, family, "sample {name} outside its family");
            }
            assert!(series.insert(key.to_string()), "duplicate series {key}");
        }
        for (labels, (_, le)) in &last_bucket {
            assert_eq!(le, "+Inf", "{labels} must end with le=\"+Inf\"");
        }
        assert!(!inf.is_empty() || !types.values().any(|k| k == "histogram"));
        assert_eq!(helps.len(), types.len());
    }

    #[tokio::test]
    async fn exposition_is_well_formed() {
        let engine = Engine::start(seedpipe_engine::EngineConfig {
            listen: None,
            dht: false,
            upnp: false,
            ..Default::default()
        })
        .await;
        let mut out = Writer::default();
        render(&engine, Some("tv"), &mut out);
        static BOUNDS: [u64; 3] = [1_000, 50_000, 2_000_000];
        let h = seedpipe_engine::Histogram::new(&BOUNDS);
        for micros in [10, 2_000, 40_000, 3_000_000] {
            h.observe_micros(micros);
        }
        out.histogram(
            "seedpipe_test_wait_seconds",
            "A test histogram.",
            &h.snapshot(),
        );
        out.family("seedpipe_test_labeled_seconds", Kind::Histogram, "Labeled.");
        for class in ["a", "b"] {
            out.histogram_series(
                "seedpipe_test_labeled_seconds",
                &[("class", class)],
                &h.snapshot(),
            );
        }
        let text = out.finish();
        validate(&text);
        let build = format!(
            "seedpipe_build_info{{version=\"{}\",commit=\"{}\",profile=\"tv\"}} 1\n",
            seedpipe_types::build::VERSION,
            seedpipe_types::build::COMMIT.unwrap_or("")
        );
        assert!(text.contains(&build), "{build}");
        assert!(text.contains(",profile=\"tv\"} 1\n"));
        assert!(text.contains("seedpipe_test_wait_seconds_bucket{le=\"0.001\"} 1\n"));
        assert!(text.contains("seedpipe_test_wait_seconds_bucket{le=\"2\"} 3\n"));
        assert!(text.contains("seedpipe_test_wait_seconds_bucket{le=\"+Inf\"} 4\n"));
        assert!(text.contains("seedpipe_test_wait_seconds_sum 3.04201\n"));
        assert!(text.contains("seedpipe_test_labeled_seconds_count{class=\"b\"} 4\n"));
        assert!(text.contains("\nseedpipe_bt_listening 0\n"));
        for line in [
            "seedpipe_peer_dials_total{result=\"handshake_failed\"} 0\n",
            "seedpipe_inbound_connections_total{transport=\"utp\",result=\"rejected\"} 0\n",
            "seedpipe_stream_opens_total{kind=\"prebuffer\"} 0\n",
            "seedpipe_stream_watchdog_escalations_total{level=\"3\"} 0\n",
            "seedpipe_stream_stall_failures_total{cause=\"hard_limit\"} 0\n",
            "seedpipe_stream_first_byte_seconds_bucket{le=\"0.1\"} 0\n",
            "seedpipe_stream_first_byte_seconds_bucket{le=\"30\"} 0\n",
            "seedpipe_magnet_resolutions_total{result=\"timeout\"} 0\n",
            "\nseedpipe_dht_nodes 0\n",
            "\nseedpipe_store_pending_records 0\n",
            "\nseedpipe_persistence_enabled{reason=\"off\"} 0\n",
            "\nseedpipe_torrent_wakes_total 0\n",
            "\nseedpipe_actor_panics_total 0\n",
            "seedpipe_blocked_peers_total{direction=\"inbound\"} 0\n",
            "\nseedpipe_blocklist_ranges 0\n",
            "seedpipe_encrypted_connections_total{direction=\"outbound\"} 0\n",
            "\nseedpipe_config_download_limit_bytes_per_second 0\n",
            "seedpipe_sched_cancels_total{kind=\"retract\"} 0\n",
            "seedpipe_sched_blocks_received_total{result=\"duplicate\"} 0\n",
            "seedpipe_sched_piece_resets_total{reason=\"abandon\"} 0\n",
            "\nseedpipe_peer_bans_total 0\n",
            "\nseedpipe_pieces_resident 0\n",
            "\nseedpipe_banned_ips 0\n",
            "\nseedpipe_http_connections_limit 256\n",
            "seedpipe_http_connections_refused_total{reason=\"client\"} ",
            "\nseedpipe_http_connections_dropped_total ",
        ] {
            assert!(text.contains(line), "missing {line}");
        }
        engine.shutdown().await;
    }

    #[test]
    fn host_sample_emits_known_fields_only() {
        let mut out = Writer::default();
        render_host(&HostSample::default(), &mut out);
        assert_eq!(out.finish(), "", "an empty sample must add nothing");

        let mut out = Writer::default();
        render_host(
            &HostSample {
                resident_memory_bytes: Some(1 << 20),
                open_fds: Some(12),
                max_fds: Some(1024),
                cpu_seconds: Some(1.5),
                start_time_seconds: Some(1_764_500_000.25),
                cache_limit_bytes: Some(32 << 20),
                state_free_bytes: Some(5 << 30),
                ..Default::default()
            },
            &mut out,
        );
        let text = out.finish();
        validate(&text);
        for line in [
            "# HELP process_resident_memory_bytes Resident memory size in bytes.\n",
            "# TYPE process_resident_memory_bytes gauge\nprocess_resident_memory_bytes 1048576\n",
            "# TYPE process_open_fds gauge\nprocess_open_fds 12\n",
            "\nprocess_max_fds 1024\n",
            "# TYPE process_cpu_seconds_total counter\nprocess_cpu_seconds_total 1.5\n",
            "# TYPE process_start_time_seconds gauge\nprocess_start_time_seconds 1764500000.25\n",
            "\nseedpipe_host_cache_limit_bytes 33554432\n",
            "# TYPE seedpipe_host_state_free_bytes gauge\nseedpipe_host_state_free_bytes 5368709120\n",
        ] {
            assert!(text.contains(line), "missing {line}");
        }
        for absent in [
            "process_virtual_memory_bytes",
            "seedpipe_process_resident_memory_peak_bytes",
            "seedpipe_process_threads",
            "seedpipe_host_memory_total_bytes",
            "seedpipe_host_memory_available_bytes",
        ] {
            assert!(
                !text.contains(absent),
                "{absent} has no value and must be omitted"
            );
        }
    }

    async fn scrape(app: axum::Router) -> String {
        use tower::ServiceExt;
        let request = axum::http::Request::builder()
            .uri("/metrics")
            .body(axum::body::Body::empty())
            .unwrap_or_default();
        let response = match app.oneshot(request).await {
            Ok(response) => response,
            Err(never) => match never {},
        };
        assert_eq!(response.status(), axum::http::StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap_or_default();
        String::from_utf8(body.to_vec()).unwrap_or_default()
    }

    #[tokio::test]
    async fn with_host_metrics_adds_the_families() {
        let engine = Engine::start(seedpipe_engine::EngineConfig {
            listen: None,
            dht: false,
            upnp: false,
            ..Default::default()
        })
        .await;
        let plain = scrape(crate::router(engine.clone())).await;
        validate(&plain);
        assert!(!plain.contains("seedpipe_process_threads"));
        assert!(!plain.contains("process_open_fds"));

        let sampler: HostSampler = Arc::new(|| HostSample {
            threads: Some(7),
            memory_available_bytes: Some(4096),
            ..Default::default()
        });
        let text = scrape(crate::with_host_metrics(
            crate::router(engine.clone()),
            sampler,
        ))
        .await;
        validate(&text);
        assert!(text.contains("# HELP seedpipe_process_threads Threads in the process.\n"));
        assert!(
            text.contains("# TYPE seedpipe_process_threads gauge\nseedpipe_process_threads 7\n")
        );
        assert!(text.contains("\nseedpipe_host_memory_available_bytes 4096\n"));
        assert!(!text.contains("process_open_fds"));
        assert!(!text.contains("process_cpu_seconds_total"));
        engine.shutdown().await;
    }

    #[test]
    #[should_panic(expected = "not cumulative")]
    fn validator_catches_non_cumulative_buckets() {
        validate(concat!(
            "# HELP x_seconds h\n# TYPE x_seconds histogram\n",
            "x_seconds_bucket{le=\"1\"} 2\nx_seconds_bucket{le=\"+Inf\"} 1\n",
        ));
    }

    #[test]
    #[should_panic(expected = "second HELP")]
    fn validator_catches_repeated_families() {
        validate("# HELP x h\n# TYPE x gauge\nx 1\n# HELP x h\n# TYPE x gauge\nx 2\n");
    }
}
