//! DASH (trailer) demux: Rust engine over the shim's static SegmentBase MPD.
//!
//! # why this is a new file
//!
//! Ported from the old fork's `media/src/ff.rs`. In this fork the physical FFmpeg demux lives in
//! `plx_play_feed`, and the strict MPD parser in the fork-owned crate `plx_nuvio_dash`. This module
//! is a child of `ff` (declared with `#[path = "dash.rs"] mod dash;` there), so it borrows the
//! demuxer's existing AVIO transport, packet framing and helper functions without making a single
//! one of them `pub` — the only edits to upstream `ff.rs` are that declaration and the `.mpd`
//! routing branch in `demux`.
//!
//! The bundled FFmpeg has no `dash` demuxer, so `.mpd` can never open via the progressive path.
//! `plx_nuvio_dash::parse_manifest` validates the one shape the shim generates (two AdaptationSets,
//! SegmentBase, https or loopback-proxy BaseURLs) and each track is then opened as a seekable
//! progressive fMP4 source through the bundled `mov` demuxer — two independent format contexts,
//! packets alternated onto the two AU lanes. No ABR for DASH v1: trailers are direct-play.

use super::*;
use plx_playback_contract::demux::DemuxMedia;

/// Fetch the MPD text from the shim loopback. The shim serves trailer DASH Parts with 200
/// regardless of token, so when no credential is captured the fetch falls back to an
/// unauthenticated loopback GET (1 MiB cap, UTF-8).
fn dash_fetch_manifest(
    origin: &Origin,
    path: &str,
    aq: *mut AuQueue,
    hs: *mut HttpStream,
    media: &mut dyn DemuxMedia,
    observer: Arc<dyn DemuxObserver>,
    transport: &DemuxTransport,
) -> Result<String, HlsExit> {
    const MAX_MANIFEST_BYTES: usize = 1024 * 1024;
    media.record("dash: fetching trailer manifest");
    let resource = crate::hls::Resource::new(origin.clone(), path)
        .map_err(|_| HlsExit::Failed("invalid DASH manifest URL"))?;
    // The shim serves the MPD over the Engine's plaintext loopback socket, so the HLS opener needs
    // its real `hs` — a null here would be a null deref in the redirect/socket path.
    let mut net = HlsNet {
        hs,
        curl: None,
        range: Arc::clone(&transport.range),
        credential_gate: transport.credential_gate,
        observer: Arc::clone(&observer),
        // Upstream's Live TV segment carry is never armed by a trailer DASH playlist.
        carry: None,
        maps: Default::default(),
    };
    let (mut src, size, _landed) = if let Ok(auth) = crate::hls::InheritedAuth::capture(&resource) {
        let request_path = auth
            .request_path(&resource)
            .map_err(|_| HlsExit::Failed("DASH manifest credential rejected"))?;
        hls_open_source(
            &resource,
            &request_path,
            aq,
            &mut net,
            None,
            &mut plx_base::checkpoint::NoCheckpoint,
        )?
    } else {
        // No credential on the Part URL (the shim's trailer Part answers 200 anyway): the same
        // loopback open without a token.
        let request_path = resource.path.clone();
        hls_open_source(
            &resource,
            &request_path,
            aq,
            &mut net,
            None,
            &mut plx_base::checkpoint::NoCheckpoint,
        )?
    };
    if size > MAX_MANIFEST_BYTES as i64 {
        return Err(HlsExit::Failed("DASH manifest exceeds size cap"));
    }
    let mut body = Vec::with_capacity(if size > 0 { size as usize } else { 4096 });
    let mut chunk = [0u8; 16 * 1024];
    loop {
        if unsafe { crate::aq::aq_is_aborted(aq) } {
            return Err(HlsExit::Aborted);
        }
        let n = hls_source_read(&mut src, aq, &mut chunk, None, observer.as_ref())?;
        if n == 0 {
            break;
        }
        if body.len().saturating_add(n) > MAX_MANIFEST_BYTES {
            return Err(HlsExit::Failed("DASH manifest exceeds size cap"));
        }
        body.extend_from_slice(&chunk[..n]);
    }
    if !hls_body_complete(size, body.len() as i64) {
        return Err(HlsExit::Failed("DASH manifest body ended before Content-Length"));
    }
    String::from_utf8(body).map_err(|_| HlsExit::Failed("DASH manifest is not UTF-8"))
}

/// Open one track's BaseURL (the `http://127.0.0.1` trailer-proxy URL, or the raw https
/// googlevideo URL when the proxy is unavailable) as an owned byte-range source through the same
/// credential-bound transport the rest of the feed uses. Never logs the URL body; only the
/// transport error.
fn dash_open_track<R: Fn(&str)>(
    label: &str,
    url: &str,
    aq: *mut AuQueue,
    record: &R,
    observer: &dyn DemuxObserver,
    transport: &DemuxTransport,
) -> Result<(Src, i64), HlsExit> {
    let reservation = transport.range.reserve_open().map_err(|e| {
        record(&format!("dash: {label} track reservation failed: {e:?}"));
        if e == range_io::OpenErr::Aborted {
            HlsExit::Aborted
        } else {
            HlsExit::Failed("DASH track reservation failed")
        }
    })?;
    if unsafe { crate::aq::aq_is_aborted(aq) } {
        return Err(HlsExit::Aborted);
    }
    // A trailer's tracks are NOT on the manifest's origin, and cannot be: the MPD is served by the
    // in-process shim over plaintext loopback, while every BaseURL in it is a signed
    // `https://*.googlevideo.com/videoplayback` URL (`shim_trailer.rs` passes no BaseURL overrides).
    // Confining this open to the manifest origin — what `open_reserved_on_origin` exists to do for
    // HLS, where the URL carries a Plex token — refuses every trailer with `OpenErr::Local` before
    // the first byte, which is exactly the "every trailer is playback failed" this fix answers.
    // Nothing of ours is exposed by leaving it unconfined: these URLs carry YouTube's signature.
    // Finite-range chunks, not one open-ended transfer: see `DASH_RANGE_CHUNK_BYTES`.
    let cs = transport
        .range
        .open_reserved_chunked(url, 0, reservation, DASH_RANGE_CHUNK_BYTES)
        .map_err(|e| {
            if let range_io::OpenErr::Status(st) = e {
                observer.publish(DemuxCallbackEffect::HttpStatus(st));
            }
            record(&format!("dash: {label} track open failed: {e:?}"));
            if e == range_io::OpenErr::Aborted {
                HlsExit::Aborted
            } else {
                HlsExit::Failed("DASH track open failed")
            }
        })?;
    let size = cs.size();
    observer.publish(DemuxCallbackEffect::FileSize(size));
    Ok((Src::Curl(cs), size))
}

/// Allocate the AVIO + format context on `input` and open it (the header read
/// `avformat_open_input` performs). Factored out of `dash_input` so the
/// bounded-probe fallback reopens a fresh context by the identical steps —
/// no bounded limit can leak from pass one into the full pass.
unsafe fn dash_alloc_and_open(input: &mut HlsInput, aq: *mut AuQueue) -> Result<(), HlsExit> {
    let buf = av_malloc(65536) as *mut u8;
    if buf.is_null() {
        return Err(HlsExit::Failed("DASH AVIO buffer allocation failed"));
    }
    input.avio = avio_alloc_context(
        buf,
        65536,
        0,
        &mut *input.state as *mut AvioState as *mut c_void,
        Some(read_cb),
        None,
        Some(seek_cb),
    );
    if input.avio.is_null() {
        free_ptr(buf as *mut c_void);
        return Err(HlsExit::Failed("DASH AVIO allocation failed"));
    }
    input.fmt = avformat_alloc_context();
    if input.fmt.is_null() {
        return Err(HlsExit::Failed("DASH format allocation failed"));
    }
    (*input.fmt).pb = input.avio;
    let opened = avformat_open_input(
        &mut input.fmt,
        std::ptr::null(),
        std::ptr::null_mut(),
        std::ptr::null_mut(),
    );
    if crate::aq::aq_is_aborted(aq) {
        return Err(HlsExit::Aborted);
    }
    if opened < 0 || input.fmt.is_null() {
        plx_base::eventlog::log(&open_input_failure_note(opened, crate::aq::aq_is_aborted(aq)));
        return Err(HlsExit::Failed("DASH track open/probe failed"));
    }
    Ok(())
}

/// Finite-range chunk size for trailer track fetches. googlevideo paces one large
/// open-ended response to roughly the rendition bitrate (host measurements, 2026-12-10:
/// a 1080p h264 track dripped at ~6.1 Mbps against its 4.3 Mbps bitrate, a 2160p VP9 at
/// ~28 Mbps against 26.5 — never ahead of realtime, sometimes below it, and a cold edge
/// once crawled at ~0.5 Mbps), so a track opened `bytes=0-` can never fill the AU queues
/// ahead of the playhead. Finite ranges arrive unpaced up to a measured threshold
/// between 11 and 12 MiB; 8 MiB stays under it with margin on every rendition measured.
/// The chunked transport that honours this lives in `plx_net::curlio` (`chunk_len`).
const DASH_RANGE_CHUNK_BYTES: i64 = 8 * 1024 * 1024;

/// Byte budget for the bounded first probe pass (see `dash_input`). 16 KiB is
/// far past a mov/WebM header (already fully read by `avformat_open_input`)
/// and far under the 5 MiB default whose packet analysis measured ~320 ms on
/// the sim's video track; anything the header cannot settle falls back full.
/// (Sim candidates measured: 64 KiB/1 s -> 102 ms, 4 KiB/50 ms and this pair
/// -> 18 ms per video demux; this pair keeps the most header headroom of the
/// equally fast candidates.)
const DASH_BOUNDED_PROBESIZE_BYTES: &std::ffi::CStr = c"16384";
/// Duration budget for the bounded pass, in AV_TIME_BASE units (microseconds
/// as `av_opt_set` passes the raw int64): 0.25 s of media instead of the 10 s
/// default. A track whose stream parameters need more than that fails
/// validation and takes the full fallback.
const DASH_BOUNDED_ANALYZEDURATION_US: &std::ffi::CStr = c"250000";

/// The fields of one discovered stream the demux actually consumes after
/// `avformat_find_stream_info` (codec_id/raster/extradata via codecpar, pts
/// conversion via the stream time_base), copied out of FFmpeg memory so the
/// sufficiency check runs as pure logic on owned values.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct DashStreamFacts {
    codec_type: c_int,
    codec_id: c_int,
    width: c_int,
    height: c_int,
    sample_rate: c_int,
    time_base_num: c_int,
    time_base_den: c_int,
}

unsafe fn dash_stream_facts(fmt: *const AVFormatContext) -> Vec<DashStreamFacts> {
    let mut facts = Vec::with_capacity((*fmt).nb_streams as usize);
    let streams = (*fmt).streams;
    if streams.is_null() {
        return facts;
    }
    for i in 0..(*fmt).nb_streams {
        let st = *streams.add(i as usize);
        if st.is_null() {
            continue;
        }
        let cp = stream_codecpar(st);
        if cp.is_null() {
            continue;
        }
        let tb = stream_time_base(st);
        facts.push(DashStreamFacts {
            codec_type: (*cp).codec_type,
            codec_id: (*cp).codec_id,
            width: (*cp).width,
            height: (*cp).height,
            sample_rate: (*cp).sample_rate,
            time_base_num: tb.num,
            time_base_den: tb.den,
        });
    }
    facts
}

/// Is a bounded probe's result enough to demux this track? Pure, so the
/// fallback rule is unit-testable without FFmpeg. Deliberately the exact
/// fields `dash_demux` consumes next: a real codec id (not `AV_CODEC_ID_NONE`
/// = 0), a raster for video, a sample rate for audio, and a usable
/// time_base (pts conversion divides by it). Anything missing — probe too
/// small to identify the stream, a container that needs packet analysis —
/// returns false and the caller runs the full probe.
fn bounded_streams_sufficient(label: &str, streams: &[DashStreamFacts]) -> bool {
    let usable_tb = |s: &DashStreamFacts| s.time_base_num > 0 && s.time_base_den > 0;
    match label {
        "video" => streams.iter().any(|s| {
            s.codec_type == AVMEDIA_TYPE_VIDEO
                && s.codec_id != 0
                && s.width > 0
                && s.height > 0
                && usable_tb(s)
        }),
        "audio" => streams.iter().any(|s| {
            s.codec_type == AVMEDIA_TYPE_AUDIO
                && s.codec_id != 0
                && s.sample_rate > 0
                && usable_tb(s)
        }),
        _ => false,
    }
}

/// First probe pass with `probesize`/`analyzeduration` bounded via the format
/// context's own AVOptions (no new FFI binding: `av_opt_set` is already in
/// the avutil table). Returns true only when the call succeeded AND the
/// discovered streams validate for `label`; every other outcome — option
/// absent, call failure, insufficient streams — returns false so the caller
/// reopens fresh and probes unbounded, exactly as before this hand-off.
unsafe fn dash_find_stream_info_bounded(input: &mut HlsInput, label: &str) -> bool {
    let fmt = input.fmt as *mut c_void;
    let r_probesize = av_opt_set(
        fmt,
        c"probesize".as_ptr(),
        DASH_BOUNDED_PROBESIZE_BYTES.as_ptr(),
        0,
    );
    let r_duration = av_opt_set(
        fmt,
        c"analyzeduration".as_ptr(),
        DASH_BOUNDED_ANALYZEDURATION_US.as_ptr(),
        0,
    );
    if r_probesize < 0 || r_duration < 0 {
        plx_base::eventlog::log(&format!(
            "dash: {label} find_stream_info bounded opts refused probesize_rc={r_probesize} analyzeduration_rc={r_duration}"
        ));
        return false;
    }
    let probe_started = std::time::Instant::now();
    let probe_rc = avformat_find_stream_info(input.fmt, std::ptr::null_mut());
    plx_base::eventlog::log(&format!(
        "dash: {label} find_stream_info ms={} ok={} mode=bounded",
        probe_started.elapsed().as_millis(),
        probe_rc >= 0
    ));
    if probe_rc < 0 {
        return false;
    }
    input.state.io_failed = false;
    bounded_streams_sufficient(label, &dash_stream_facts(input.fmt))
}

/// A seekable progressive fMP4 input (init + segments contiguous): the same AVIO construction as
/// the progressive open, with `seek_cb` so the `mov` demuxer can reach the `sidx`/moov like any
/// seekable MP4.
unsafe fn dash_input(
    label: &str,
    src: Src,
    size: i64,
    aq: *mut AuQueue,
    observer: Arc<dyn DemuxObserver>,
    transport: &DemuxTransport,
) -> Result<HlsInput, HlsExit> {
    let reserve_deadline = ReserveDeadlineState::new(None, false, Arc::clone(&observer));
    let mut input = HlsInput {
        state: Box::new(AvioState {
            src,
            range: Arc::clone(&transport.range),
            credential_gate: transport.credential_gate,
            observer,
            aq,
            off: 0,
            size,
            io_failed: false,
            body_active_us: 0,
            body_bytes: 0,
            first_byte_at: None,
            reserve_deadline,
            transport_watchdog: None,
            acquisition: None,
            bounce: Vec::new(),
            bounce_pos: 0,
            parked_at_end: false,
            body_silence: BODY_SILENCE,
            heal: HealBudget::default(),
        }),
        avio: std::ptr::null_mut(),
        fmt: std::ptr::null_mut(),
        pkt: std::ptr::null_mut(),
    };
    dash_alloc_and_open(&mut input, aq)?;
    input.state.io_failed = false;
    // The publish-time probe in the shim already proved this URL decodes, but its
    // result (`ProbeInfo`) carries no extradata/time_base, and this demux reads
    // codecpar (codec_id, raster, extradata) and the stream time_base after
    // discovery — so the probe cannot simply be skipped. Instead the first pass
    // here is BOUNDED (`probesize`/`analyzeduration` via `av_opt_set` on the
    // format context, whose header `avformat_open_input` already read, moov /
    // EBML included): for the fMP4/WebM tracks `publish_trailer` admits,
    // codecpar is complete from the header, and full packet analysis is the
    // measured ~320 ms this trims. If the bounded pass fails or leaves no
    // stream that validates (see `bounded_streams_sufficient`), the fallback
    // below reopens a FRESH context and runs today's unbounded
    // `avformat_find_stream_info` unchanged — a miss never falls through to a
    // half-probed demux. Timing instrumentation (uncommitted, for owner
    // review) keeps the per-track `ms=` line for both passes.
    if !dash_find_stream_info_bounded(&mut input, label) {
        plx_base::eventlog::log(&format!(
            "dash: {label} find_stream_info bounded-insufficient fallback=full"
        ));
        if crate::aq::aq_is_aborted(aq) {
            return Err(HlsExit::Aborted);
        }
        // Fresh context, exactly as the first open built it: close+free the
        // bounded one (the sequence `HlsInput::drop` proves), reset the AVIO
        // cursor state, then reopen so no bounded limit survives into the
        // full pass. The `src` itself is untouched inside `state`.
        avformat_close_input(&mut input.fmt);
        free_avio(input.avio);
        input.avio = std::ptr::null_mut();
        // Rewind the BYTE SOURCE, not just the logical cursor: `read_cb`
        // streams sequentially from the curl source's current position, so
        // resetting `state.off` alone left the reopen reading mid-file
        // (measured: `open_input failed r=-1094995529` INVALIDDATA).
        // `seek_cb(SEEK_SET, 0)` is the transport's own reposition — it
        // clears the bounce, reopens the source at byte 0 (refusing a 200
        // that is not byte 0) and resets `off`/`io_failed` itself.
        let rewound = seek_cb(&mut *input.state as *mut AvioState as *mut c_void, 0, SEEK_SET);
        if rewound < 0 {
            return Err(HlsExit::Failed("DASH track stream discovery failed"));
        }
        input.state.body_active_us = 0;
        input.state.body_bytes = 0;
        input.state.first_byte_at = None;
        input.state.heal = HealBudget::default();
        dash_alloc_and_open(&mut input, aq)?;
        if crate::aq::aq_is_aborted(aq) {
            return Err(HlsExit::Aborted);
        }
        input.state.io_failed = false;
        let probe_started = std::time::Instant::now();
        let probe_rc = avformat_find_stream_info(input.fmt, std::ptr::null_mut());
        plx_base::eventlog::log(&format!(
            "dash: {label} find_stream_info ms={} ok={} mode=full",
            probe_started.elapsed().as_millis(),
            probe_rc >= 0
        ));
        if probe_rc < 0 {
            return Err(HlsExit::Failed("DASH track stream discovery failed"));
        }
    }
    input.state.io_failed = false;
    input.pkt = av_packet_alloc();
    if input.pkt.is_null() {
        return Err(HlsExit::Failed("DASH packet allocation failed"));
    }
    Ok(input)
}

/// Everything the DASH demux borrows from the feed's single `demux` call. Grouped so the call
/// site stays small and the lifetimes of the session's media port and observer are explicit.
pub(super) struct DashContext<'a> {
    pub(super) origin: &'a Origin,
    pub(super) path: &'a str,
    pub(super) acodec: &'a str,
    pub(super) aq: *mut AuQueue,
    pub(super) aqa: *mut AuQueue,
    pub(super) hs: *mut HttpStream,
    pub(super) media: &'a mut dyn DemuxMedia,
    pub(super) observer: Arc<dyn DemuxObserver>,
    pub(super) transport: &'a DemuxTransport,
}

pub(super) fn dash_demux(ctx: DashContext<'_>) -> Result<(), HlsExit> {
    let DashContext { origin, path, acodec, aq, aqa, hs, media, observer, transport } = ctx;
    media.record("dash: demux start");
    if unsafe { crate::aq::aq_is_aborted(aq) } {
        return Err(HlsExit::Aborted);
    }
    let xml = dash_fetch_manifest(origin, path, aq, hs, media, Arc::clone(&observer), transport)?;
    let manifest = plx_nuvio_dash::parse_manifest(&xml).map_err(|e| {
        media.record(&format!("dash: manifest rejected: {e}"));
        HlsExit::Failed("DASH manifest rejected")
    })?;
    media.record(&format!(
        "dash: manifest video={} {}x{} audio={} dur_ms={:?}",
        manifest.video.mime,
        manifest.video.width,
        manifest.video.height,
        manifest.audio.mime,
        manifest.duration_ms
    ));
    if let Some(ms) = manifest.duration_ms {
        media.publish(DemuxEffect::DurationNs(ms.saturating_mul(1_000_000)));
    }
    // Open + probe both tracks concurrently: two independent URLs, and the old serial
    // order paid two TLS opens and two probe windows back-to-back on the preview startup
    // path. The audio side runs on a scoped thread (joined before this scope exits — a
    // video failure still waits for it, so nothing leaks past the demux thread); its log
    // lines are collected and replayed into `media` on this thread after the join.
    // Error priority is unchanged: a video failure surfaces first when both tracks fail.
    // The publish-time probe's result is still not handed here (it carries no
    // extradata/time_base, and the demux reads both from this context's own
    // codecpar) — instead `dash_input` bounds its first probe pass and falls
    // back to the full unbounded probe on any miss; see there.
    let audio_logs: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
    fn open_one<R: Fn(&str)>(
        label: &str,
        url: &str,
        aq: *mut AuQueue,
        record: &R,
        observer: &Arc<dyn DemuxObserver>,
        transport: &DemuxTransport,
    ) -> Result<HlsInput, HlsExit> {
        let (src, size) = dash_open_track(label, url, aq, record, observer.as_ref(), transport)?;
        unsafe { dash_input(label, src, size, aq, Arc::clone(observer), transport) }
    }
    // `HlsInput` is not `Send` (its `Src` holds a `dyn RangeReader`), so the audio result
    // crosses threads through a slot as a `SendPtr` to a boxed input — the file's existing
    // hand-off pattern — and is recovered into an owned `Box` on this thread after the join.
    let audio_slot: Arc<std::sync::Mutex<Option<Result<crate::SendPtr<HlsInput>, HlsExit>>>> =
        Arc::new(std::sync::Mutex::new(None));
    let audio_slot_thread = Arc::clone(&audio_slot);
    let (vinput, ainput) = std::thread::scope(|scope| {
        let audio_observer = Arc::clone(&observer);
        let audio_record = |line: &str| {
            audio_logs.lock().unwrap_or_else(|e| e.into_inner()).push(line.to_string());
        };
        fn aq_of(p: crate::SendPtr<AuQueue>) -> *mut AuQueue { p.0 }
        let aq_send = crate::SendPtr(aq);
        let audio_handle = scope.spawn(move || {
            let result = open_one("audio", &manifest.audio.base_url, aq_of(aq_send), &audio_record, &audio_observer, transport)
                .map(|input| crate::SendPtr(Box::into_raw(Box::new(input))));
            *audio_slot_thread.lock().unwrap_or_else(|e| e.into_inner()) = Some(result);
        });
        let video_record = |line: &str| media.record(line);
        let video = open_one("video", &manifest.video.base_url, aq, &video_record, &observer, transport);
        let _ = audio_handle.join();
        for line in audio_logs.lock().unwrap_or_else(|e| e.into_inner()).iter() {
            media.record(line);
        }
        let audio: Result<HlsInput, HlsExit> = match audio_slot.lock().unwrap_or_else(|e| e.into_inner()).take() {
            Some(Ok(ptr)) => Ok(*unsafe { Box::from_raw(ptr.0) }),
            Some(Err(e)) => Err(e),
            None => Err(HlsExit::Failed("DASH audio open thread panicked")),
        };
        // Video error wins over audio error, exactly as the serial order surfaced it.
        match (video, audio) {
            (Err(e), _) => Err(e),
            (Ok(_v), Err(e)) => Err(e),
            (Ok(v), Ok(a)) => Ok((v, a)),
        }
    })?;
    let mut vinput = vinput;
    let mut ainput = ainput;

    let vstreams = unsafe { (*vinput.fmt).streams };
    let vi = unsafe {
        av_find_best_stream(vinput.fmt, AVMEDIA_TYPE_VIDEO, -1, -1, std::ptr::null_mut(), 0)
    };
    if vi < 0 {
        media.record("dash: video track has no video stream");
        return Err(HlsExit::Failed("DASH video track has no video stream"));
    }
    let vst = unsafe { *vstreams.add(vi as usize) };
    let vcp = unsafe { stream_codecpar(vst) };
    let astreams = unsafe { (*ainput.fmt).streams };
    let ai = unsafe {
        audio_stream_matching(ainput.fmt, acodec).unwrap_or_else(|| {
            av_find_best_stream(ainput.fmt, AVMEDIA_TYPE_AUDIO, -1, -1, std::ptr::null_mut(), 0)
        })
    };
    if ai < 0 {
        media.record("dash: audio track has no audio stream");
        return Err(HlsExit::Failed("DASH audio track has no audio stream"));
    }
    let ast = unsafe { *astreams.add(ai as usize) };
    let acp = unsafe { stream_codecpar(ast) };
    let aac_adts = if unsafe { (*acp).codec_id } == AV_CODEC_ID_AAC {
        unsafe { adts_params(acp) }
    } else {
        None
    };

    let Some(framing) = VideoFraming::of_codec_id(unsafe { (*vcp).codec_id }) else {
        // avcodec_get_name can return NULL for an id this build does not name, and
        // CStr::from_ptr(NULL) is UB; cname is only logged here, so answer "unknown"
        // rather than a blank codec token.
        let cname = unsafe {
            let name_ptr = avcodec_get_name((*vcp).codec_id);
            if name_ptr.is_null() {
                std::borrow::Cow::Borrowed("unknown")
            } else {
                std::ffi::CStr::from_ptr(name_ptr).to_string_lossy()
            }
        };
        media.record(&format!(
            "dash: no framing for video codec {cname} (codec_id={}); refusing the stream",
            unsafe { (*vcp).codec_id }
        ));
        return Err(HlsExit::Failed("DASH video codec has no framing"));
    };
    let is_hevc = framing == VideoFraming::AnnexB { hevc: true };
    let is_av1 = framing == VideoFraming::Av1;
    let is_vp9 = framing == VideoFraming::Vp9;
    let (param_blob, nal_len_size) = if is_av1 || is_vp9 {
        (Vec::new(), 0)
    } else {
        unsafe {
            parse_extradata(
                (*vcp).extradata,
                (*vcp).extradata_size.max(0) as usize,
                is_hevc,
            )
        }
    };
    let av1_ed: &[u8] = if unsafe { (*vcp).extradata.is_null() } || unsafe { (*vcp).extradata_size } <= 0 {
        &[]
    } else {
        unsafe { std::slice::from_raw_parts((*vcp).extradata, (*vcp).extradata_size as usize) }
    };
    let av1_cfg = if is_av1 { parse_av1c(av1_ed) } else { Vec::new() };
    let av1_framing = if is_av1 {
        Av1Framing::from_trigger(plx_base::devtrig::read("av1obu").as_deref())
    } else {
        Av1Framing::DEFAULT
    };
    media.publish(DemuxEffect::ContainerHdr(if is_vp9 {
        Some(unsafe { container_hdr(vcp) })
    } else {
        None
    }));
    let dur = unsafe { fmt_duration(vinput.fmt) };
    if dur > 0 && manifest.duration_ms.is_none() {
        media.publish(DemuxEffect::DurationNs(dur.saturating_mul(1000)));
    }
    media.publish(DemuxEffect::VideoRaster {
        width: unsafe { (*vcp).width },
        height: unsafe { (*vcp).height },
    });
    // avcodec_get_name can return NULL for an id this build does not name, and
    // CStr::from_ptr(NULL) is UB; cname is only logged (codec=\S+ downstream yet),
    // so answer "unknown" rather than a blank codec token.
    let cname = unsafe {
        let name_ptr = avcodec_get_name((*vcp).codec_id);
        if name_ptr.is_null() {
            std::borrow::Cow::Borrowed("unknown")
        } else {
            std::ffi::CStr::from_ptr(name_ptr).to_string_lossy()
        }
    };
    media.record(&format!(
        "dash: v=#{vi} codec={cname} codec_id={} {}x{} a=#{ai} dur_ns={}",
        unsafe { (*vcp).codec_id },
        unsafe { (*vcp).width },
        unsafe { (*vcp).height },
        observer.duration_ns().unwrap_or(0)
    ));

    let mut aubuf: Vec<u8> = Vec::with_capacity(4 * 1024 * 1024);
    // Reused AAC->ADTS framing scratch (the old code allocated a fresh Vec per audio AU).
    let mut adts_buf: Vec<u8> = Vec::with_capacity(64 * 1024);
    let mut dv_area = DvActiveArea::default();
    let mut video_done = false;
    let mut audio_done = false;
    // Media time of the last video AU pushed. The audio lane is paced against THIS, not against
    // a wall clock or a byte count: the two fMP4 tracks have different AU rates (~24 frames/s of
    // 4K VP9 vs ~43 AAC frames/s), so one audio AU per video frame let audio media time fall
    // further behind every second until Starfish's audio clock ran out of data and went silent.
    let mut latest_video_pts_ns = 0i64;
    while !video_done || !audio_done {
        if unsafe { crate::aq::aq_is_aborted(aq) } {
            return Err(HlsExit::Aborted);
        }
        if !video_done {
            // Read one relevant video packet.
            loop {
                let r = unsafe { av_read_frame(vinput.fmt, vinput.pkt) };
                if unsafe { crate::aq::aq_is_aborted(aq) } {
                    return Err(HlsExit::Aborted);
                }
                if r < 0 {
                    let _ = frame_read_failed(&mut vinput.state, r);
                    if vinput.state.io_failed {
                        return Err(HlsExit::Failed("DASH video track transport failed"));
                    }
                    video_done = true;
                    break;
                }
                if unsafe { (*vinput.pkt).stream_index } != vi {
                    unsafe { av_packet_unref(vinput.pkt) };
                    continue;
                }
                let pkt_bytes: &[u8] = if unsafe { (*vinput.pkt).data.is_null() } {
                    &[]
                } else {
                    unsafe {
                        std::slice::from_raw_parts(
                            (*vinput.pkt).data,
                            (*vinput.pkt).size.max(0) as usize,
                        )
                    }
                };
                let kf = if is_av1 {
                    Keyframe::of(av1_packet_to_tu(pkt_bytes, unsafe { (*vinput.pkt).flags } & AV_PKT_FLAG_KEY != 0, &av1_cfg, av1_framing, &mut aubuf))
                } else if is_vp9 {
                    Keyframe::of(vp9_packet_to_frame(pkt_bytes, unsafe { (*vinput.pkt).flags } & AV_PKT_FLAG_KEY != 0, &mut aubuf))
                } else {
                    unsafe {
                        packet_to_annexb(
                            (*vinput.pkt).data,
                            (*vinput.pkt).size.max(0) as usize,
                            nal_len_size,
                            is_hevc,
                            false,
                            &mut dv_area,
                            (*vinput.pkt).flags & AV_PKT_FLAG_KEY != 0,
                            &param_blob,
                            &mut aubuf,
                        )
                    }
                };
                let is_key = kf.is_key();
                let pts = unsafe { pts_ns(vinput.pkt, vst) };
                let pushed = crate::aq::aq_push_with_drain(
                    aq,
                    aubuf.as_ptr(),
                    aubuf.len() as c_int,
                    pts,
                    if is_key { 1 } else { 0 },
                    1,
                    || vinput.state.drain_wire(),
                );
                unsafe { av_packet_unref(vinput.pkt) };
                if pushed != 0 {
                    return Err(HlsExit::Aborted);
                }
                PUSHED_ANY.store(true, Ordering::Relaxed);
                latest_video_pts_ns = pts;
                media.publish(DemuxEffect::VideoTailNs(pts));
                break;
            }
        }
        if !audio_done && FEED_AUDIO.load(Ordering::Relaxed) {
            // Read as many audio AUs as it takes to reach the video lane's media time (bounded),
            // not exactly one. The old fork's 1:1 loop made audio fall ~16 s behind a 4K trailer.
            let mut pushed_this_tick = 0usize;
            loop {
                let r = unsafe { av_read_frame(ainput.fmt, ainput.pkt) };
                if unsafe { crate::aq::aq_is_aborted(aq) } {
                    return Err(HlsExit::Aborted);
                }
                if r < 0 {
                    let _ = frame_read_failed(&mut ainput.state, r);
                    if ainput.state.io_failed {
                        return Err(HlsExit::Failed("DASH audio track transport failed"));
                    }
                    audio_done = true;
                    break;
                }
                if unsafe { (*ainput.pkt).stream_index } != ai {
                    unsafe { av_packet_unref(ainput.pkt) };
                    continue;
                }
                let pts = unsafe { pts_ns(ainput.pkt, ast) };
                let pushed = if let Some((freq_idx, chan_cfg)) = aac_adts {
                    let plen = unsafe { (*ainput.pkt).size.max(0) as usize };
                    dash_adts_frame(
                        &mut adts_buf,
                        freq_idx,
                        chan_cfg,
                        unsafe { std::slice::from_raw_parts((*ainput.pkt).data, plen) },
                    );
                    crate::aq::aq_push_with_drain(
                        aqa,
                        adts_buf.as_ptr(),
                        adts_buf.len() as c_int,
                        pts,
                        1,
                        2,
                        || ainput.state.drain_wire(),
                    )
                } else {
                    crate::aq::aq_push_with_drain(
                        aqa,
                        unsafe { (*ainput.pkt).data },
                        unsafe { (*ainput.pkt).size },
                        pts,
                        1,
                        2,
                        || ainput.state.drain_wire(),
                    )
                };
                unsafe { av_packet_unref(ainput.pkt) };
                if pushed != 0 {
                    return Err(HlsExit::Aborted);
                }
                media.publish(DemuxEffect::AudioTailNs(pts));
                pushed_this_tick += 1;
                if !audio_needs_catch_up(pts, latest_video_pts_ns)
                    || pushed_this_tick >= MAX_AUDIO_AUS_PER_TICK
                {
                    break;
                }
            }
        } else if !audio_done {
            audio_done = true;
        }
    }
    media.record("dash: demux ended");
    let _ = hs; // the engine's plaintext handle is unused for the shim's loopback/HTTPS tracks
    Ok(())
}

/// Frame one AAC AU as ADTS into a reused scratch buffer (header + payload, byte-identical
/// to the former per-AU allocation).
fn dash_adts_frame(buf: &mut Vec<u8>, freq_idx: u8, chan_cfg: u8, payload: &[u8]) {
    buf.clear();
    buf.extend_from_slice(&adts_header(freq_idx, chan_cfg, payload.len()));
    buf.extend_from_slice(payload);
}

/// More audio AUs are needed to bring the audio lane's media time up to the video lane's. Kept
/// pure so the pacing rule — the thing that made trailer audio cut out — is directly testable
/// without a demux or a television.
fn audio_needs_catch_up(audio_pts_ns: i64, video_pts_ns: i64) -> bool {
    video_pts_ns > 0 && audio_pts_ns >= 0 && audio_pts_ns < video_pts_ns
}

/// One demux iteration never pushes more than this many audio AUs, even if the audio track's pts
/// are far behind: a broken manifest must not turn this into an unbounded read loop on the demux
/// thread. The real trailer needs about two per video frame.
const MAX_AUDIO_AUS_PER_TICK: usize = 12;

#[cfg(test)]
mod pacing_tests {
    use super::*;

    #[test]
    fn audio_lagging_video_is_caught_up() {
        // 4K VP9 frame = 42 ms, AAC AU = 23.2 ms: two AUs close the gap.
        assert!(audio_needs_catch_up(23_219_955, 42_000_000));
        assert!(!audio_needs_catch_up(46_439_909, 42_000_000));
    }

    #[test]
    fn audio_ahead_or_before_the_timeline_is_not_caught_up() {
        assert!(!audio_needs_catch_up(50_000_000, 42_000_000), "audio already ahead");
        assert!(!audio_needs_catch_up(23_219_955, 0), "no video pushed yet");
        assert!(!audio_needs_catch_up(-1, 42_000_000), "unknown audio pts");
    }

    #[test]
    fn adts_scratch_frame_is_byte_identical_and_reused() {
        let mut buf = Vec::with_capacity(64 * 1024);
        let payload = [0x11u8, 0x22, 0x33];
        dash_adts_frame(&mut buf, 4, 2, &payload);
        let mut expected = adts_header(4, 2, payload.len()).to_vec();
        expected.extend_from_slice(&payload);
        assert_eq!(buf, expected);
        let cap = buf.capacity();
        dash_adts_frame(&mut buf, 4, 2, &payload);
        assert_eq!(buf.capacity(), cap, "the scratch buffer is reused, not reallocated");
        assert_eq!(buf, expected);
    }

    #[test]
    fn the_catch_up_loop_stops_when_audio_reaches_video_or_hits_the_budget() {
        let video_ns = 42_000_000;
        let mut pushed = 0usize;
        let mut audio_pts = 0i64;
        while audio_needs_catch_up(audio_pts, video_ns) && pushed < MAX_AUDIO_AUS_PER_TICK {
            audio_pts += 23_219_955;
            pushed += 1;
        }
        assert!(pushed > 0 && pushed <= MAX_AUDIO_AUS_PER_TICK);
        assert!(!audio_needs_catch_up(audio_pts, video_ns) || pushed == MAX_AUDIO_AUS_PER_TICK);

        // A far-behind lane stops at the budget rather than reading without bound.
        let mut far = 0usize;
        while audio_needs_catch_up(0, i64::MAX) && far < MAX_AUDIO_AUS_PER_TICK {
            far += 1;
        }
        assert_eq!(far, MAX_AUDIO_AUS_PER_TICK);
    }

    fn fact(codec_type: c_int, codec_id: c_int, width: c_int, height: c_int, sample_rate: c_int) -> DashStreamFacts {
        DashStreamFacts { codec_type, codec_id, width, height, sample_rate, time_base_num: 1, time_base_den: 90000 }
    }

    #[test]
    fn bounded_limits_are_small_and_parse() {
        // The whole point of the bounded pass: the header is already read, so
        // these only need to cover packet-level identification, not the
        // default 5 MiB / 10 s analysis the full probe pays per demux.
        let probesize: i64 = DASH_BOUNDED_PROBESIZE_BYTES.to_str().unwrap().parse().unwrap();
        let duration: i64 = DASH_BOUNDED_ANALYZEDURATION_US.to_str().unwrap().parse().unwrap();
        assert_eq!(probesize, 16384);
        assert_eq!(duration, 250_000);
        assert!(probesize < 5_000_000, "must be far under the default probesize");
        assert!(duration < 10_000_000, "must be far under the default analyzeduration");
    }

    #[test]
    fn header_complete_video_stream_passes_bounded_validation() {
        // mp4/mov + WebM headers (`avformat_open_input`) already carry codec,
        // raster and time_base: this is the shape that skips the full probe.
        let streams = [fact(AVMEDIA_TYPE_VIDEO, 27, 1920, 1080, 0)];
        assert!(bounded_streams_sufficient("video", &streams));
        // ...but not as an audio pass: labels are not interchangeable.
        assert!(!bounded_streams_sufficient("audio", &streams));
    }

    #[test]
    fn header_complete_audio_stream_passes_bounded_validation() {
        let streams = [fact(AVMEDIA_TYPE_AUDIO, 86018, 0, 0, 48000)];
        assert!(bounded_streams_sufficient("audio", &streams));
        assert!(!bounded_streams_sufficient("video", &streams));
    }

    #[test]
    fn incomplete_streams_fall_back_to_the_full_probe() {
        // No streams at all (probe too small to identify anything).
        assert!(!bounded_streams_sufficient("video", &[]));
        assert!(!bounded_streams_sufficient("audio", &[]));
        // Unknown codec id: identification did not finish.
        assert!(!bounded_streams_sufficient("video", &[fact(AVMEDIA_TYPE_VIDEO, 0, 1920, 1080, 0)]));
        // Video with no raster yet (needs packet analysis to settle).
        assert!(!bounded_streams_sufficient("video", &[fact(AVMEDIA_TYPE_VIDEO, 27, 0, 0, 0)]));
        // Audio with no sample rate yet.
        assert!(!bounded_streams_sufficient("audio", &[fact(AVMEDIA_TYPE_AUDIO, 86018, 0, 0, 0)]));
        // A zero time_base would divide-by-zero pts conversion downstream.
        let mut bad_tb = fact(AVMEDIA_TYPE_VIDEO, 27, 1920, 1080, 0);
        bad_tb.time_base_den = 0;
        assert!(!bounded_streams_sufficient("video", &[bad_tb]));
        // Unknown labels never validate.
        assert!(!bounded_streams_sufficient("subtitle", &[fact(AVMEDIA_TYPE_VIDEO, 27, 1920, 1080, 0)]));
    }
}
