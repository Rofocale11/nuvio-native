//! Prebuffer sessions (DESIGN §9): warm a file's start before a player connects,
//! so playback begins from memory. A session holds an internal reader that nobody
//! polls: the scheduler plans and fetches its readahead as it would a player's,
//! and protects it, while the caller watches the progress.
//!
//! A session ends when its lease runs out (no prebuffer call for 60 s), when it is
//! cancelled, or when a player opens the file: at once if the player starts inside
//! the warm range (the player inherits the plan through the scheduler's linger),
//! else 5 s later.
//!
//! Each file has one shared session, which every caller of
//! [`TorrentHandle::prebuffer`] refreshes and moves. A caller that must not be
//! moved by others (two clients warming different positions, CDX-11) opens a
//! session of its own with [`TorrentHandle::prebuffer_session`] and addresses
//! it by id; a torrent has at most four such sessions at once.

use std::{
    sync::{Arc, atomic::Ordering},
    time::Duration,
};

use seedpipe_sched::{AutoBuffer, BufferAsk};
use seedpipe_types::{Clock, FileIdx, ReaderId};

use crate::{
    EngineError, StreamEntry, StreamHealth, TorrentHandle, actor::ActorMsg, actor::ready_from,
    lock, reader::ReaderState,
};

/// Seconds of media a fixed prebuffer warmed by default before Auto, and what
/// Auto warms when the prober cannot read the file's media rate.
pub const DEFAULT_PREBUFFER_SECS: f64 = 10.0;
/// Media rate assumed before the container is probed (bytes/s).
pub(crate) const DEFAULT_NEEDED: u64 = 1_000_000;
/// Smallest target (bytes), before the bounds of the window and the file.
const MIN_TARGET: u64 = 1 << 20;
/// Longest prebuffer asked for, in seconds of media.
const MAX_SECS: f64 = 600.0;
/// Most live sessions of callers' own per torrent: each holds a protected
/// readahead window.
const MAX_OWN_SESSIONS: usize = 4;

/// Progress of one prebuffer session.
#[derive(Clone, Debug, PartialEq)]
pub struct PrebufferStatus {
    /// The session's id (its reader's id in the torrent status).
    pub id: ReaderId,
    /// Whether the session is the file's shared one, rather than its own.
    pub shared: bool,
    pub file: FileIdx,
    /// File-relative offset the session warms from.
    pub start: u64,
    /// Contiguous verified bytes from `start`, up to `target_bytes`.
    pub ready_bytes: u64,
    /// Bytes to warm: `seconds` of media at the media rate (1 MB/s while unknown),
    /// at least 1 MiB, at most what the scheduler protects for the reader and what
    /// is left of the file.
    pub target_bytes: u64,
    /// `ready_bytes >= target_bytes`, with the target what was asked or all the
    /// cache can hold of it (`memory_limited`).
    pub ready: bool,
    /// What the caller asked for: `seconds` of media at the media rate (1 MB/s
    /// while unknown), at least 1 MiB, at most the rest of the file.
    pub asked_bytes: u64,
    /// The target is below what was asked and the cache cannot grow any
    /// further (it is at the cache burst's limit, or there is no burst): the
    /// memory cache holds only `target_bytes` of it.
    pub memory_limited: bool,
    pub health: StreamHealth,
    /// Media bitrate estimate (bytes/s), if known.
    pub needed_bps: Option<u64>,
    /// Torrent download rate (bytes/s).
    pub download_bps: u64,
    /// Time to reach the target at the current download rate (None when ready or
    /// nothing is arriving).
    pub eta: Option<Duration>,
    /// The caller asked for Auto ([`BufferAsk::Auto`]).
    pub auto: bool,
    /// Seconds of media the session holds before it is ready: what was asked,
    /// or Auto's choice from the media and download rates, which moves as they
    /// do. None while Auto waits for the media rate (the container probe).
    pub seconds: Option<f64>,
}

/// One session, kept by the torrent handle.
pub(crate) struct Session {
    file: FileIdx,
    start: u64,
    ask: BufferAsk,
    id: ReaderId,
    state: Arc<ReaderState>,
    /// The file's shared session (moved by every caller) or one of its own.
    shared: bool,
}

impl TorrentHandle {
    /// Start warming `file` from `start` (file-relative) for `ask` (seconds of
    /// media, or Auto), or refresh the session already warming it (moving its
    /// start and length to these). Returns its progress. Each call (and each
    /// [`Self::prebuffer_status`]) extends the lease (60 s by default).
    pub fn prebuffer(
        &self,
        file: FileIdx,
        start: u64,
        ask: impl Into<BufferAsk>,
    ) -> Result<PrebufferStatus, EngineError> {
        self.warm(file, start, ask.into(), Target::Shared)
    }

    /// Open a session of the caller's own warming `file` from `start`: other
    /// callers do not move it. Address it by its id afterwards. Fails with
    /// [`EngineError::Busy`] while the torrent has four such sessions.
    pub fn prebuffer_session(
        &self,
        file: FileIdx,
        start: u64,
        ask: impl Into<BufferAsk>,
    ) -> Result<PrebufferStatus, EngineError> {
        self.warm(file, start, ask.into(), Target::New)
    }

    /// Refresh session `id` of `file`, moving it to `start` and `ask`.
    /// [`EngineError::NotFound`] when no such session is live.
    pub fn prebuffer_refresh(
        &self,
        id: ReaderId,
        file: FileIdx,
        start: u64,
        ask: impl Into<BufferAsk>,
    ) -> Result<PrebufferStatus, EngineError> {
        self.warm(file, start, ask.into(), Target::Id(id))
    }

    fn warm(
        &self,
        file: FileIdx,
        start: u64,
        ask: BufferAsk,
        target: Target,
    ) -> Result<PrebufferStatus, EngineError> {
        if let Some(refused) = self.inner.refusal() {
            return Err(refused);
        }
        let f = self.inner.meta.file(file).ok_or(EngineError::NoSuchFile)?;
        if start >= f.len {
            return Err(EngineError::BadRange);
        }
        // A bad number of seconds is no preference: Auto.
        let ask = match ask {
            BufferAsk::Secs(s) if s.is_finite() && s >= 0.0 => BufferAsk::Secs(s.min(MAX_SECS)),
            _ => BufferAsk::Auto,
        };
        let (offset, end) = (f.offset, f.offset + f.len);
        let now = self.inner.clock.now();
        let mut sessions = lock(&self.inner.prebuffers);
        sessions.retain(|s| !s.state.is_gone());
        let existing = sessions.iter_mut().find(|s| {
            s.file == file
                && match target {
                    Target::Shared => s.shared,
                    Target::New => false,
                    Target::Id(id) => s.id == id,
                }
        });
        if let Some(s) = existing {
            s.state.lease_until.store(
                now.saturating_add(self.inner.prebuffer_lease),
                Ordering::Release,
            );
            // Asked for again: a player that opened the file elsewhere earlier no
            // longer ends this session (a player that starts inside it still does).
            s.state.handoff_by.store(0, Ordering::Release);
            s.ask = ask;
            store_ask(&s.state, ask);
            if s.start != start {
                s.start = start;
                let pos = offset + start;
                s.state.pos.store(pos, Ordering::Release);
                if self
                    .inner
                    .ctl
                    .try_send(ActorMsg::ReaderMoved { id: s.id, pos })
                    .is_err()
                {
                    s.state.moved_dirty.store(true, Ordering::Release);
                }
            }
            return Ok(self.session_status(s));
        }
        if matches!(target, Target::Id(_)) {
            return Err(EngineError::NotFound);
        }
        if matches!(target, Target::New)
            && sessions.iter().filter(|s| !s.shared).count() >= MAX_OWN_SESSIONS
        {
            return Err(EngineError::Busy);
        }
        let id = self.inner.claim_reader()?;
        let state = Arc::new(ReaderState::new(file, end, now, true));
        let pos = offset + start;
        state.pos.store(pos, Ordering::Release);
        store_ask(&state, ask);
        state.lease_until.store(
            now.saturating_add(self.inner.prebuffer_lease),
            Ordering::Release,
        );
        self.inner
            .ctl
            .try_send(ActorMsg::ReaderOpen {
                id,
                file,
                pos,
                state: state.clone(),
            })
            .map_err(|_| EngineError::Busy)?;
        {
            let mut streams = lock(&self.inner.streams);
            streams.retain(|e| e.state.strong_count() > 0);
            streams.push(StreamEntry {
                id,
                file,
                start,
                end: f.len,
                opened: now,
                state: Arc::downgrade(&state),
                track_resume: true,
            });
        }
        tracing::info!(
            torrent = %self.inner.meta.name,
            stream = id.0,
            file = file.0,
            start,
            ?ask,
            "prebuffer started"
        );
        self.inner
            .counters
            .engine
            .stream_opens
            .inc(crate::metrics::STREAM_PREBUFFER);
        let session = Session {
            file,
            start,
            ask,
            id,
            state,
            shared: matches!(target, Target::Shared),
        };
        let status = self.session_status(&session);
        sessions.push(session);
        Ok(status)
    }

    /// Progress of the shared session warming `file`, if one is live; refreshes
    /// its lease.
    pub fn prebuffer_status(&self, file: FileIdx) -> Option<PrebufferStatus> {
        self.status_where(|s| s.file == file && s.shared)
    }

    /// Progress of session `id` of `file`, if it is live; refreshes its lease.
    pub fn prebuffer_session_status(&self, id: ReaderId, file: FileIdx) -> Option<PrebufferStatus> {
        self.status_where(|s| s.file == file && s.id == id)
    }

    fn status_where(&self, matches: impl Fn(&Session) -> bool) -> Option<PrebufferStatus> {
        let now = self.inner.clock.now();
        let mut sessions = lock(&self.inner.prebuffers);
        sessions.retain(|s| !s.state.is_gone());
        let s = sessions.iter().find(|s| matches(s))?;
        s.state.lease_until.store(
            now.saturating_add(self.inner.prebuffer_lease),
            Ordering::Release,
        );
        Some(self.session_status(s))
    }

    /// Progress of the session warming `file`, if one is live, without refreshing
    /// its lease: for observers that poll on their own schedule (the web console
    /// samples every second), which must not keep a session alive that its owner
    /// abandoned. Otherwise the same as [`Self::prebuffer_status`].
    /// The shared session is preferred to one of a caller's own.
    pub fn prebuffer_peek(&self, file: FileIdx) -> Option<PrebufferStatus> {
        let sessions = lock(&self.inner.prebuffers);
        let live = |s: &&Session| s.file == file && !s.state.is_gone();
        let s = sessions
            .iter()
            .filter(live)
            .find(|s| s.shared)
            .or_else(|| sessions.iter().find(live))?;
        Some(self.session_status(s))
    }

    /// End the shared session warming `file`, if any. What it fetched stays
    /// cached (and protected for the scheduler's linger) but is no longer kept
    /// warm.
    pub fn cancel_prebuffer(&self, file: FileIdx) {
        self.cancel_where(|s| s.file == file && s.shared);
    }

    /// End session `id` of `file`; false when it was not live.
    pub fn cancel_prebuffer_session(&self, id: ReaderId, file: FileIdx) -> bool {
        self.cancel_where(|s| s.file == file && s.id == id)
    }

    fn cancel_where(&self, matches: impl Fn(&Session) -> bool) -> bool {
        let mut sessions = lock(&self.inner.prebuffers);
        sessions.retain(|s| !s.state.is_gone());
        let Some(i) = sessions.iter().position(matches) else {
            return false;
        };
        let s = sessions.swap_remove(i);
        drop(sessions);
        // The flag ends it even if the message is lost (inbox full): the actor's
        // sweep closes readers marked closed.
        s.state.closed.store(true, Ordering::Release);
        let _ = self.inner.ctl.try_send(ActorMsg::ReaderClosed(s.id));
        tracing::info!(stream = s.id.0, file = s.file.0, "prebuffer cancelled");
        true
    }

    fn session_status(&self, s: &Session) -> PrebufferStatus {
        let meta = &self.inner.meta;
        let (offset, len) = meta.file(s.file).map_or((0, 0), |f| (f.offset, f.len));
        let st = &s.state;
        let needed = Some(st.needed_bps.load(Ordering::Relaxed)).filter(|&n| n > 0);
        let download = st.download_bps.load(Ordering::Relaxed);
        let window = match st.window.load(Ordering::Relaxed) {
            0 => self.inner.min_window,
            w => w,
        };
        let remaining = len.saturating_sub(s.start);
        let probed = st.media_probed.load(Ordering::Relaxed);
        let seconds = buffer_secs(s.ask, needed, download, probed);
        // While Auto waits for the media rate, show the default's size.
        let secs = seconds.unwrap_or(DEFAULT_PREBUFFER_SECS);
        let target = target_bytes(secs, needed, window, remaining);
        let asked = target_bytes(secs, needed, u64::MAX, remaining);
        // Within a piece of what was asked counts as all of it: the window is
        // planned in whole pieces.
        let piece = meta.geometry.piece_len() as u64;
        let short = target.saturating_add(piece) < asked;
        let memory_limited = short
            && self.inner.engine.upgrade().is_none_or(|engine| {
                let burst = lock(&engine.burst).status(&engine.pool);
                burst.cap >= burst.limit
            });
        let from = offset + s.start;
        let ready_bytes = ready_from(&meta.geometry, &self.inner.shared(), from, from + target);
        // Ready once it holds what was asked, or all the cache can hold of it:
        // while the cache may still grow toward it, the target is not final.
        let ready = seconds.is_some() && ready_bytes >= target && (!short || memory_limited);
        let eta = (!ready && download > 0)
            .then(|| Duration::from_secs_f64((target - ready_bytes) as f64 / download as f64));
        PrebufferStatus {
            id: s.id,
            shared: s.shared,
            file: s.file,
            start: s.start,
            ready_bytes,
            target_bytes: target,
            ready,
            asked_bytes: asked,
            memory_limited,
            health: st.health(),
            needed_bps: needed,
            download_bps: download,
            eta,
            auto: s.ask == BufferAsk::Auto,
            seconds,
        }
    }
}

/// Tell the actor what was asked.
fn store_ask(state: &ReaderState, ask: BufferAsk) {
    let secs = match ask {
        BufferAsk::Secs(s) => s,
        BufferAsk::Auto => f64::NAN,
    };
    state
        .prebuffer_secs
        .store(secs.to_bits(), Ordering::Relaxed);
}

/// Seconds of media a prebuffer holds: what was asked, or Auto's choice from the
/// media rate `needed` and the download rate (bytes/s). Auto without a media rate:
/// None while the container is being probed (`probed` false), then
/// [`DEFAULT_PREBUFFER_SECS`] (a container the prober cannot read). Auto is rounded
/// up to whole seconds, so the scheduler's target moves only when it matters.
pub(crate) fn buffer_secs(
    ask: BufferAsk,
    needed: Option<u64>,
    download: u64,
    probed: bool,
) -> Option<f64> {
    match ask {
        BufferAsk::Secs(s) => Some(s),
        BufferAsk::Auto => match needed {
            Some(n) => AutoBuffer::default()
                .secs(Some(n as f64), download as f64)
                .map(f64::ceil),
            None => probed.then_some(DEFAULT_PREBUFFER_SECS),
        },
    }
}

/// Which session a call warms.
#[derive(Clone, Copy)]
enum Target {
    /// The file's shared session, opened if none is live.
    Shared,
    /// A new session of the caller's own.
    New,
    /// This live session.
    Id(ReaderId),
}

/// `seconds` of media at `needed` bytes/s (1 MB/s unknown), at least 1 MiB, then
/// at most `window` (the readahead the scheduler protects: a larger target could be
/// evicted before the player arrives, R2) and `remaining` (the rest of the file).
fn target_bytes(seconds: f64, needed: Option<u64>, window: u64, remaining: u64) -> u64 {
    let rate = needed.unwrap_or(DEFAULT_NEEDED) as f64;
    let want = (seconds * rate).min(u64::MAX as f64 / 2.0) as u64;
    want.max(MIN_TARGET).min(window).min(remaining)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auto_waits_for_the_probe_then_follows_the_rates() {
        let auto = BufferAsk::Auto;
        // Fixed seconds are what was asked, probe or not.
        assert_eq!(buffer_secs(BufferAsk::Secs(7.5), None, 0, false), Some(7.5));
        // Auto: not decided while the container is probed, then the default
        // for a container the prober cannot read.
        assert_eq!(buffer_secs(auto, None, 9_000_000, false), None);
        assert_eq!(
            buffer_secs(auto, None, 9_000_000, true),
            Some(DEFAULT_PREBUFFER_SECS)
        );
        // A known rate: the rule, rounded up to whole seconds.
        assert_eq!(
            buffer_secs(auto, Some(8_000_000), 20_000_000, false),
            Some(3.0)
        );
        assert_eq!(
            buffer_secs(auto, Some(8_000_000), 5_000_000, true),
            Some(18.0)
        );
        assert_eq!(buffer_secs(auto, Some(8_000_000), 0, true), Some(30.0));
    }

    const MIB: u64 = 1 << 20;

    #[test]
    fn target_is_clamped() {
        // 10 s at 2.5 MB/s.
        assert_eq!(
            target_bytes(10.0, Some(2_500_000), 64 * MIB, u64::MAX),
            25_000_000
        );
        // Unknown rate: 1 MB/s.
        assert_eq!(target_bytes(10.0, None, 64 * MIB, u64::MAX), 10_000_000);
        // Floor 1 MiB, but never past the window or the file.
        assert_eq!(target_bytes(0.0, None, 64 * MIB, u64::MAX), MIB);
        assert_eq!(target_bytes(0.1, None, 512 * 1024, u64::MAX), 512 * 1024);
        assert_eq!(
            target_bytes(60.0, Some(8_000_000), 18 * MIB, u64::MAX),
            18 * MIB
        );
        assert_eq!(target_bytes(10.0, None, 64 * MIB, 3000), 3000);
        assert_eq!(
            target_bytes(1e300, Some(u64::MAX), 7 * MIB, u64::MAX),
            7 * MIB
        );
    }
}
