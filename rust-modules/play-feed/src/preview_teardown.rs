//! off-frame teardown for hero trailer previews.
//!
//! A trailer autoplay is stopped by an ordinary key press (focus leaving the hero). Upstream's
//! `NativeStop::unblock_join_close` joins the demux reader on that frame. The reader is parked in a
//! googlevideo HTTPS range read, so the join held the UI frame for ~44 ms on the dev set (the
//! `join_demux:43.9ms` inside `dframe:56.8ms` of the 2026-11-27 detail-nav-deep run). A real stop's
//! Unload already runs off-frame; this module gives the demux join the same treatment for previews.
//!
//! The join cannot simply be deferred: `demux` holds raw `SendPtr`s into the two AU queues and the
//! `HttpStream` (`ff::demux`), and `Engine::drop` panics in test builds while `stream_th` is still
//! owned for exactly that reason. `ParkedDemux` therefore owns the whole set the reader touches —
//! thread, both queues and the socket — and only releases them after the thread has finished and
//! been joined. `NativeStop` moves the set here in `unblock_join_close`; `FeedResources` holds it
//! until the per-frame reaper (reached from `poll_player_release`) hands the finished set to a
//! worker that joins and frees it — the freeing (every queued AU, the socket close, the stream
//! drop) is several MB of allocator and curl teardown the frame thread used to pay ~40 ms after
//! the key press, in the middle of the detail page's reverse animation.

use std::thread::JoinHandle;

use crate::aq::AuQueue;
use crate::feed_resources::FeedResources;
use plx_net::stream::HttpStream;

/// A preview's demux reader, parked after `aq_abort` + transport shutdown have woken it, together
/// with every allocation it may still write through its raw pointers.
pub(crate) struct ParkedDemux {
    thread: Option<JoinHandle<()>>,
    aq_video: Option<Box<AuQueue>>,
    aq_audio: Option<Box<AuQueue>>,
    /// The `HttpStream` the reader's AVIO uses. Moving the `Box` does not move the pointee, so
    /// `hs_ptr` stays valid until `finish` closes it. Held for RAII, never read directly.
    #[allow(dead_code)]
    hs: Box<HttpStream>,
    hs_ptr: *mut HttpStream,
    parked_at: std::time::Instant,
}

// SAFETY: the parked set is the sole owner of everything the finished reader touched. It is
// created only after both queues were aborted (`unblock_join_close`), it leaves `FeedResources`
// by `take` (no second handle exists), and it is handed to the reap worker only once the reader
// thread has finished — the worker's first act is to join that thread, before any pointee is
// touched. The raw pointers inside (`hs_ptr`, the queues' AU nodes) therefore have no other
// thread that could reach them while the set lives on the worker, which is the same contract
// `send_ptr::SendPtr` states for the demux's own workers, with ownership instead of a borrow.
unsafe impl Send for ParkedDemux {}

impl ParkedDemux {
    pub(crate) fn new(
        thread: JoinHandle<()>,
        aq_video: Option<Box<AuQueue>>,
        aq_audio: Option<Box<AuQueue>>,
        hs: Box<HttpStream>,
        hs_ptr: *mut HttpStream,
    ) -> Self {
        // pin the wake-up that makes parking safe. `unblock_join_close` calls
        // `aq_abort` on both lanes before it parks, so a reader held in `aq_push_with_drain` has a
        // condvar broadcast and will unwind without the frame waiting for it.
        debug_assert!(
            aq_video
                .as_ref()
                .is_none_or(|q| unsafe { crate::aq::aq_is_aborted(&**q as *const AuQueue) })
                && aq_audio
                    .as_ref()
                    .is_none_or(|q| unsafe { crate::aq::aq_is_aborted(&**q as *const AuQueue) }),
            "a demux may only be parked after both queues have been aborted",
        );
        Self {
            thread: Some(thread),
            aq_video,
            aq_audio,
            hs,
            hs_ptr,
            parked_at: std::time::Instant::now(),
        }
    }

    pub(crate) fn thread_finished(&self) -> bool {
        self.thread.as_ref().is_none_or(JoinHandle::is_finished)
    }

    /// Join (a no-op once finished), then free what the reader held. One definition shared by the
    /// reaper and the safety-net `Drop`, so neither can double-close or double-destroy.
    fn finish(&mut self) {
        if let Some(thread) = self.thread.take() {
            plx_base::task::join("demux", thread);
        }
        let p = std::mem::take(&mut self.hs_ptr);
        if !p.is_null() {
            plx_net::stream::http_close(p);
        }
        crate::native_executor::drain_one(self.aq_video.as_mut());
        crate::native_executor::drain_one(self.aq_audio.as_mut());
        for q in [self.aq_video.as_mut(), self.aq_audio.as_mut()]
            .into_iter()
            .flatten()
        {
            crate::aq::aq_destroy(&mut **q);
        }
        self.aq_video = None;
        self.aq_audio = None;
    }
}

impl Drop for ParkedDemux {
    fn drop(&mut self) {
        // Only a missed reap reaches here with a live handle. `finish` joins (safe but blocking)
        // rather than freeing memory the reader may still write; the warning names that path.
        if self.thread.is_some() {
            plx_base::eventlog::log(
                "preview teardown: a parked demux was dropped before its reaper; joining it now",
            );
        }
        self.finish();
    }
}

/// Hand a finished park to a worker that joins and frees it, so the frame thread pays neither.
/// The reader thread has already finished (the reaper checks before handing over), so the worker's
/// join is immediate and everything it then frees — the queued AUs, the socket, the stream — is
/// unreachable by any other thread: the parked set is the sole owner, which is what makes the
/// hand-off safe. A refused spawn drops the closure un-run, and `ParkedDemux::drop`'s safety net
/// then finishes inline, exactly as a missed reap always has.
fn free_off_frame(mut parked: ParkedDemux) -> Option<JoinHandle<()>> {
    plx_base::task::spawn_small_keeping("preview-demux-reap", move || {
        // Speculative freeing with no deadline: stay below the frame thread (see
        // `task::yield_to_frame_thread` — a worker like this once starved `loop=` outright).
        plx_base::task::yield_to_frame_thread();
        let started = std::time::Instant::now();
        parked.finish();
        plx_base::eventlog::log(&format!(
            "preview teardown: parked demux freed off-frame in {}ms",
            started.elapsed().as_millis(),
        ));
    })
}

/// Reap a parked demux whose reader has finished. Called from the existing per-frame
/// `reap_abandoned_load` hook (run.rs's `poll_player_release`) and from `begin_native_open`.
/// The join was already free (finished thread); the freeing now runs on a worker
/// ([`free_off_frame`]), so the slot empties the moment the set is handed over and a following
/// native open is not refused for a park whose reader is gone. Returns whether a park completed.
pub(crate) fn reap(feed: &mut FeedResources) -> bool {
    feed.join_finished_parked_reap();
    let finished = feed
        .parked_demux_mut()
        .is_some_and(|parked| parked.thread_finished());
    if !finished {
        return false;
    }
    let parked = feed.take_parked_demux().expect("checked above");
    let waited = parked.parked_at.elapsed();
    match free_off_frame(parked) {
        Some(handle) => {
            feed.park_reap(handle);
            plx_base::eventlog::log(&format!(
                "preview teardown: demux joined off the stop frame after {}ms",
                waited.as_millis(),
            ));
        }
        // The closure was dropped un-run and `Drop` freed the set inline, on this frame: the
        // diagnosis log must say so in exactly the path it exists to measure.
        None => plx_base::eventlog::log(&format!(
            "preview teardown: reap worker refused; demux freed inline after {}ms",
            waited.as_millis(),
        )),
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finishing_a_park_is_idempotent_and_leaves_no_live_owner() {
        // The reaper, the Drop safety net and a second reap can all reach `finish`; each must be a
        // no-op after the first, or the socket would be double-closed and the queues double-freed.
        let mut parked = ParkedDemux::new(
            std::thread::spawn(|| {}),
            None,
            None,
            plx_net::stream::http_stream_boxed(),
            std::ptr::null_mut(),
        );
        parked.finish();
        assert!(parked.thread.is_none());
        assert!(parked.hs_ptr.is_null());
        parked.finish();
        drop(parked);
    }

    /// The hand-off itself: a finished park given to `free_off_frame` is freed on the worker and
    /// the worker completes (the freeing logic is pinned above; this pins that the set moves and
    /// the thread joining/finishing runs off the caller's thread without panicking).
    #[test]
    fn freeing_a_finished_park_completes_on_the_worker() {
        let parked = ParkedDemux::new(
            std::thread::spawn(|| {}),
            None,
            None,
            plx_net::stream::http_stream_boxed(),
            std::ptr::null_mut(),
        );
        let handle = free_off_frame(parked).expect("the reap worker must spawn");
        handle.join().expect("the reap worker must not panic");
    }

    fn sink() -> &'static dyn plx_os::tv::sink::VideoSink { &plx_os::tv::sink::NoSink }

    struct NoSideJob;

    impl plx_playback_contract::subtitle::SideReaderJobPort for NoSideJob {
        fn read_once(
            &self, _: &plx_playback_contract::subtitle::ReadCfg, _: &std::sync::Arc<crate::side_reader::SideStop>,
            _: &plx_playback_contract::subtitle::Anchor, _: &mut Option<i64>, _: &dyn Fn(i64) -> i64,
            _: &dyn Fn() -> i64, _: &dyn Fn() -> (i64, i64),
            _: &dyn Fn() -> plx_playback_contract::subtitle::CaptionRetention, _: &dyn Fn(i64),
            _: &dyn Fn(i64),
        ) -> crate::side_reader::RunEnd { crate::side_reader::RunEnd::Stopped }
        fn desired_sub_idx(&self) -> i32 { -1 }
        fn request_subtitle(&self, _: i32) {}
        fn clear_bitmaps(&self) {}
    }

    const HOOKS: crate::native_executor::NativeHooks = crate::native_executor::NativeHooks {
        prepare: crate::native_executor::PrepareHooks {
            sink, on_exported_window_create: || {}, load_refusal_latch: 0,
            receiver_lease_refused_latch: 0, receiver_seam_unavailable_latch: 0,
            side_reader_job: &NoSideJob,
        },
        launch: crate::native_executor::LaunchHooks {
            demux_transport: || unreachable!("no session, no demux"),
            load_thread: |_: crate::send_ptr::SendPtr<std::ffi::c_char>, _, _, _: crate::pcm_lead::PcmLead| {},
            sink,
        },
        feed: crate::native_executor::FeedHooks {
            sink, mirror_playstate: |_, _, _| {}, mute_for_preroll: |_| {}, feed_clock_us: || 0,
        },
        release: crate::native_executor::ReleaseHooks {
            raw_sink: sink,
            plane: plx_os::tv::plane::installed(),
            on_release_step: |_| {},
            on_exported_window_destroy: || {},
            spawn_unload: |_| None,
        },
    };

    fn parked_with(thread: std::thread::JoinHandle<()>) -> ParkedDemux {
        ParkedDemux::new(
            thread,
            None,
            None,
            plx_net::stream::http_stream_boxed(),
            std::ptr::null_mut(),
        )
    }

    /// `reap` itself: a finished park empties its slot at hand-off, keeps the worker handle for
    /// the exit disposition, and a later reap joins the finished worker. An unfinished reader
    /// is not reaped and stays parked.
    #[test]
    fn reap_hands_a_finished_park_to_a_worker_and_keeps_its_handle() {
        let mut feed = FeedResources::new(&crate::shared::FEED_SHARED, &HOOKS);
        feed.park_demux(parked_with(std::thread::spawn(|| {})));
        for _ in 0..200 {
            if feed.parked_demux_mut().is_some_and(|p| p.thread_finished()) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert!(reap(&mut feed));
        assert!(!feed.has_parked_demux(), "the slot empties at hand-off");
        assert!(feed.has_parked_reap(), "the worker handle stays until a later reap joins it");
        for _ in 0..200 {
            if !feed.has_parked_reap() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
            reap(&mut feed);
        }
        assert!(!feed.has_parked_reap(), "a later reap joins the finished worker");

        let (tx, rx) = std::sync::mpsc::channel::<()>();
        feed.park_demux(parked_with(std::thread::spawn(move || {
            let _ = rx.recv();
        })));
        assert!(!reap(&mut feed), "an unfinished reader is not reaped");
        assert!(feed.has_parked_demux(), "and stays parked");
        tx.send(()).expect("release the reader");
    }

    #[test]
    #[should_panic(expected = "a demux may only be parked after both queues have been aborted")]
    fn a_reader_cannot_be_parked_before_its_queues_are_aborted() {
        let q = crate::aq::aq_new(64);
        let _ = ParkedDemux::new(
            std::thread::spawn(|| {}),
            Some(q),
            None,
            plx_net::stream::http_stream_boxed(),
            std::ptr::null_mut(),
        );
    }
}
