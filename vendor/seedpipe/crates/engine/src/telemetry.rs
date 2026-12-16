use std::{collections::HashMap, sync::atomic::Ordering, time::Duration};

use seedpipe_types::{Clock, ReaderId, Tick, ticks};
use tokio::sync::{mpsc::error::TrySendError, oneshot};

use crate::{EngineError, StreamStatus, TorrentCounters, TorrentHandle, actor::ActorMsg};

const BUFFER_SCAN_PIECES: usize = 256;

#[derive(Default)]
pub(crate) struct SchedulerTelemetry {
    pub state: &'static str,
    pub connected: usize,
    pub unchoked: usize,
    pub inbound: usize,
    pub on_wire: u64,
    pub depth: u64,
    pub verified: usize,
    pub partial: usize,
    pub reserved_slabs: u64,
    /// The scheduler's cap (0 while asleep).
    pub cap_bytes: u64,
    pub readahead_secs: Option<f64>,
    pub timeouts: u64,
    pub evictions: u64,
    pub dropped_slow: u64,
    pub rescue_retracts: u64,
    pub rescue_dups: u64,
    pub down_bps: u64,
    pub up_bps: u64,
    pub readers: HashMap<ReaderId, (u64, u8)>,
}

pub struct TorrentTelemetry {
    pub state: &'static str,
    pub connected: usize,
    pub unchoked: usize,
    pub inbound: usize,
    pub peer_target: usize,
    pub dials_in_flight: usize,
    /// Peer addresses discovery has named so far, connected or not.
    pub known_peers: usize,
    /// Connected peers that have every piece.
    pub seeders: usize,
    /// Finished outbound dials by outcome, since the torrent was loaded.
    pub dial_results: Vec<(&'static str, u64)>,
    /// The same dials by where the address came from (origins with any),
    /// each by [`crate::metrics::DIAL_OUTCOMES`].
    pub dial_origins: Vec<(&'static str, [u64; crate::metrics::DIAL_OUTCOMES.len()])>,
    pub request_depth: u64,
    pub requests_on_wire: u64,
    pub verified_pieces: usize,
    pub partial_pieces: usize,
    pub reserved_bytes: u64,
    /// The memory cap this torrent's scheduler works with: the process-wide
    /// cap, above the configured one while the cache bursts. `None` while
    /// asleep (no scheduler).
    pub cap_bytes: Option<u64>,
    /// Seconds of consumption the readahead covers for this torrent's
    /// least-covered download-bound reader (`None`: no reader is): what the
    /// cache burst grows the cap for.
    pub bound_readahead_secs: Option<f64>,
    pub request_timeouts: u64,
    pub evictions: u64,
    /// Peers dropped as slow while a stream needed throughput (turnover toward
    /// fast seeders).
    pub dropped_slow: u64,
    /// Head requests on slow peers moved to a faster peer before they were
    /// sent, and raced by a copy on a faster peer once on the wire.
    pub rescue_retracts: u64,
    pub rescue_dups: u64,
    pub download_bytes_per_sec: u64,
    pub upload_bytes_per_sec: u64,
    pub downloaded_bytes: u64,
    pub uploaded_bytes: u64,
    pub duplicate_bytes: u64,
    pub hash_failures: u64,
    pub stall_warnings: u64,
    pub streams: Vec<StreamTelemetry>,
}

pub struct StreamTelemetry {
    pub reader: StreamStatus,
    pub buffer_ready_bytes: u64,
    pub buffer_scan_limited: bool,
    pub target_window_bytes: Option<u64>,
    pub watchdog_stage: Option<u8>,
}

impl TorrentHandle {
    /// The scheduler's debug report as text (unstable format), for diagnosing stalls.
    pub async fn debug_report(&self) -> Result<String, EngineError> {
        if self.inner.closing.load(Ordering::Acquire)
            || self.counters().asleep.load(Ordering::Acquire)
        {
            return Err(EngineError::NotFound);
        }
        let (reply, response) = oneshot::channel();
        self.inner
            .ctl
            .try_send(ActorMsg::Debug(reply))
            .map_err(|error| match error {
                TrySendError::Full(_) => EngineError::Busy,
                TrySendError::Closed(_) => EngineError::NotFound,
            })?;
        tokio::time::timeout(Duration::from_millis(250), response)
            .await
            .map_err(|_| EngineError::Busy)?
            .map_err(|_| EngineError::NotFound)
    }

    pub async fn telemetry(&self) -> Result<TorrentTelemetry, EngineError> {
        if self.inner.closing.load(Ordering::Acquire) {
            return Err(EngineError::NotFound);
        }
        let counters = self.counters();
        let asleep = counters.asleep.load(Ordering::Acquire);
        let stats = if asleep {
            SchedulerTelemetry {
                state: "asleep",
                timeouts: counters.request_timeouts.load(Ordering::Relaxed),
                evictions: counters.evictions.load(Ordering::Relaxed),
                dropped_slow: counters.dropped_slow.load(Ordering::Relaxed),
                rescue_retracts: counters.rescue_retracts.load(Ordering::Relaxed),
                rescue_dups: counters.rescue_dups.load(Ordering::Relaxed),
                ..SchedulerTelemetry::default()
            }
        } else {
            let (reply, response) = oneshot::channel();
            self.inner
                .ctl
                .try_send(ActorMsg::Telemetry(reply))
                .map_err(|error| match error {
                    TrySendError::Full(_) => EngineError::Busy,
                    TrySendError::Closed(_) => EngineError::NotFound,
                })?;
            tokio::time::timeout(Duration::from_millis(250), response)
                .await
                .map_err(|_| EngineError::Busy)?
                .map_err(|_| EngineError::NotFound)?
        };
        let streams = self
            .stream_statuses()
            .into_iter()
            .map(|reader| {
                let (ready, limited) = self.ready_ahead(&reader);
                let plan = stats.readers.get(&reader.id);
                StreamTelemetry {
                    reader,
                    buffer_ready_bytes: ready,
                    buffer_scan_limited: limited,
                    target_window_bytes: plan.map(|p| p.0),
                    watchdog_stage: plan.map(|p| p.1),
                }
            })
            .collect();
        Ok(TorrentTelemetry {
            state: stats.state,
            connected: stats.connected,
            unchoked: stats.unchoked,
            inbound: stats.inbound,
            peer_target: self.inner.peer_target,
            dials_in_flight: if stats.state == "asleep" {
                0
            } else {
                counters.dials_in_flight.load(Ordering::Relaxed)
            },
            known_peers: counters.known_peers.load(Ordering::Relaxed),
            seeders: counters
                .connected_seeders
                .load(Ordering::Relaxed)
                .min(stats.connected),
            dial_results: counters.dial_results().collect(),
            dial_origins: counters.dial_origins().collect(),
            request_depth: stats.depth,
            requests_on_wire: stats.on_wire,
            verified_pieces: stats.verified,
            partial_pieces: stats.partial,
            reserved_bytes: stats.reserved_slabs * seedpipe_types::SLAB_LEN as u64,
            cap_bytes: (stats.cap_bytes != 0).then_some(stats.cap_bytes),
            bound_readahead_secs: stats.readahead_secs,
            request_timeouts: stats.timeouts,
            evictions: stats.evictions,
            dropped_slow: stats.dropped_slow,
            rescue_retracts: stats.rescue_retracts,
            rescue_dups: stats.rescue_dups,
            download_bytes_per_sec: stats.down_bps,
            upload_bytes_per_sec: stats.up_bps,
            downloaded_bytes: counters.bytes_received.load(Ordering::Relaxed),
            uploaded_bytes: counters.bytes_sent.load(Ordering::Relaxed),
            duplicate_bytes: counters.dup_bytes.load(Ordering::Relaxed),
            hash_failures: counters.pieces_failed.load(Ordering::Relaxed),
            stall_warnings: counters.stalls.load(Ordering::Relaxed),
            streams,
        })
    }

    fn ready_ahead(&self, reader: &StreamStatus) -> (u64, bool) {
        let Some(file) = self.meta().file(reader.file) else {
            return (0, false);
        };
        let geometry = &self.meta().geometry;
        let start = file.offset + reader.pos.clamp(reader.start, reader.end);
        let end = file.offset + reader.end;
        let mut next = start;
        for _ in 0..BUFFER_SCAN_PIECES {
            if next == end {
                break;
            }
            let Some(piece) = geometry.piece_at(next) else {
                return (next - start, false);
            };
            if !self.has_piece(piece) {
                return (next - start, false);
            }
            next = geometry.piece_range(piece).end.min(end);
        }
        (next - start, next < end)
    }
}

#[derive(Default)]
pub(crate) struct TransferRates {
    since: Tick,
    received: u64,
    sent: u64,
    pub down: u64,
    pub up: u64,
}

impl TransferRates {
    pub fn new(clock: &impl Clock) -> Self {
        Self {
            since: clock.now(),
            ..Self::default()
        }
    }

    pub fn sample(&mut self, now: Tick, counters: &TorrentCounters) -> bool {
        let elapsed = now.saturating_sub(self.since);
        if elapsed < ticks::secs(1) {
            return false;
        }
        let received = counters.bytes_received.load(Ordering::Relaxed);
        let sent = counters.bytes_sent.load(Ordering::Relaxed);
        self.down = (received.saturating_sub(self.received) as f64 * 1e6 / elapsed as f64) as u64;
        self.up = (sent.saturating_sub(self.sent) as f64 * 1e6 / elapsed as f64) as u64;
        self.since = now;
        self.received = received;
        self.sent = sent;
        true
    }
}
