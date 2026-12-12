//! Audio decoded in the app and fed as PCM: the lossless FLAC, ALAC and integer LPCM, and DTS, MP3, Vorbis
//! and TrueHD, the lossy entries, converted to stereo 48 kHz S16 and only where the attempt decodes the track in
//! the app (`Caps::app_decodes_lossy_track`; `devcaps::APP_DECODED` is the set). One converter, [`PcmConverter`],
//! serves both: lossy it downmixes, resamples to 48 kHz and writes S16; lossless above the PCM input's table it
//! resamples to the table's top and writes S32.
//!
//! Fork Nuvio: the third output shape is AC-3 ([`PcmDecoder::open_ac3`]): the same lossy decode
//! remapped to its layout and encoded to AC-3 5.1 by the bundled native encoder, for a Load that
//! declares AC-3 (the viewer's Audio Conversion pick). It never downmixes; anything it cannot
//! take (a rate but 48 kHz, a layout with no AC-3 form) refuses at the first frame.
//!
//! libpf has no FLAC or ALAC input — its Load vocabulary is AAC / AC3 / AC3 PLUS / DTS / MP3 / MPEG
//! / OPUS / VORBIS / WMA / PCM (read from `libpf-1.0` on a webOS 4.4.3 OLED55B8) — but it does take
//! raw PCM through `contents.pcmInfo` (`plx_play_feed::with_pcm_info`). At a rate of the input's table
//! (8 to 48 kHz) the PCM decoded from these is bit-exact: at 16 bits as S16, and at 24 bits too, carried
//! left-justified in S32 exactly as FFmpeg's decoders produce it; a decode that would need narrowing is
//! refused, never truncated. A track above the table (88.2, 96, 176.4, 192 kHz and up) is resampled by the
//! app, by `speed_audio::Resampler`, to the table's top rate (44.1 kHz for a multiple of it, else 48 kHz) and
//! carried as S32 whatever its own depth, at unity gain, without dither or limiter; the clipped samples and
//! the peak are counted and logged once per stream.
//!
//! The Load is built before the demuxer opens the file, so it declares the shape from the PMS
//! track facts (`route::stream_pcm`), and [`PcmDecoder::open`] refuses a stream whose own rate or
//! channel count contradicts that declaration — a wrong rate is wrong pitch, not an error anyone
//! would see.

use std::os::raw::c_int;

use plx_media_codecs::ffi::{
    AVCodecContext, AVCodecParameters, AVPacket, AVRational, OFF_ACODEC_BIT_RATE,
    OFF_ACODEC_CH_LAYOUT, OFF_ACODEC_FRAME_SIZE, OFF_ACODEC_INITIAL_PADDING, OFF_ACODEC_SAMPLE_FMT, // Fork Nuvio: OFF_ACODEC_* for the AC-3 encode lane
    OFF_ACODEC_SAMPLE_RATE, OFF_ACODEC_TIME_BASE, OFF_AFRAME_CH_MASK, OFF_AFRAME_CH_ORDER,
    OFF_AFRAME_NB_CHANNELS, OFF_AFRAME_NB_SAMPLES, OFF_AFRAME_SAMPLE_RATE, OFF_FRAME_DATA,
    OFF_FRAME_FORMAT, OFF_FRAME_PTS,
};
use plx_media_codecs::speed_audio::SampleFormat;
#[cfg(test)]
use plx_media_codecs::speed_audio::Resampler;
pub use plx_media_codecs::pcm::*;

/// `av_opt_set`'s `search_flags`: look in the object's children (the decoder's private options,
/// where `core_only` lives) too. A value FFmpeg has not changed since the flag was added.
const AV_OPT_SEARCH_CHILDREN: c_int = 1;


pub struct PcmDecoder {
    ctx: *mut AVCodecContext,
    frame: *mut std::ffi::c_void,
    out: PcmOut,
    buf: Vec<u8>,
    // Fork Nuvio: the AC-3 encode lane (`open_ac3`): decoded frames are remapped to the
    // target layout and encoded instead of converted to PCM. `conv` stays None there, so
    // `append_frame` branches on `enc_wanted` first. The encoder itself opens lazily on the
    // first decoded frame (`enc` None until then): the stream parameters can name a DTS-HD
    // 7.1 layout the `core_only` decoder never produces, and only the frame's own shape is
    // the shape that must be encoded.
    enc_wanted: bool,
    enc: Option<Ac3Enc>,
    // Fork Nuvio: the lazy encoder open's failure, latched so a build without the encoder
    // refuses on the first frame instead of re-attempting the whole open (and its log line)
    // on every packet until the error budget ends the stream.
    enc_failed: Option<String>,
    /// Some when the bytes are not the decoder's own: a lossy codec (DTS, MP3, Vorbis, TrueHD), converted to
    /// [`STEREO_48K`], or a lossless one above the table, resampled to `out.rate` as S32. None is the bit-exact path.
    conv: Option<PcmConverter>,
    /// The codec is a lossy one (`conv` is then the lossy shape): its bad packets are skipped, a lossless one ends the stream.
    lossy: bool,
    /// `core_only` took on a lossy decoder (FFmpeg accepted the option). Reported in the log line
    /// and held by a host test; the decode works without it, only costlier.
    core_only: bool,
    errors: ErrorBudget,
    /// The pts of the packet being decoded until its first frame is converted (a later frame of the same
    /// packet follows the converter's own clock), and the stamp of the first block of it the converter produced.
    packet_pts: Option<i64>,
    stamp: Option<i64>,
}

// Owned by the one demux thread that opened it.
unsafe impl Send for PcmDecoder {}

impl PcmDecoder {
    /// Open the FFmpeg decoder for `par`'s codec, refusing a stream that is not the declared shape
    /// or whose codec is not one of the app-decoded set.
    pub unsafe fn open(par: *const AVCodecParameters, out: PcmOut) -> Result<PcmDecoder, String> {
        // Fork Nuvio: avcodec_get_name can return NULL for an id this build does not name, and
        // CStr::from_ptr(NULL) is UB; "unknown" misses the app-decoded lookup below (no such
        // entry) exactly as "" would, but keeps the refusal sentences that embed `name` readable
        // instead of leaving a blank codec in them.
        let name_ptr = plx_media_codecs::ffi::avcodec_get_name((*par).codec_id);
        let name = if name_ptr.is_null() {
            std::borrow::Cow::Borrowed("unknown")
        } else {
            std::ffi::CStr::from_ptr(name_ptr).to_string_lossy()
        };
        let Some(entry) = plx_os::devcaps::app_decoded_by_ffmpeg_name(&name) else {
            return Err(format!("{name} is not an app-decoded codec"));
        };
        // A lossless stream must be the declared shape (a wrong rate is wrong pitch); a lossy one
        // is converted to its one output shape whatever the source is.
        if entry.lossy {
            if out != STEREO_48K {
                return Err(format!("{name} is converted to stereo 48 kHz but the Load declared {out:?}"));
            }
        } else {
            let rate = (*par).sample_rate;
            let channels = (*par).ch_layout.nb_channels;
            if rate as u32 != out.source_rate || channels as u32 != out.channels {
                return Err(format!(
                    "the file is {rate}Hz {channels}ch but the Load declared {}Hz {}ch",
                    out.source_rate, out.channels
                ));
            }
            if out.resamples() && (out.bits != 32 || !(1..=2).contains(&out.channels)) {
                return Err(format!(
                    "the file is {rate}Hz but the Load declared {}Hz {}-bit {}ch: only mono or stereo S32 is resampled",
                    out.rate, out.bits, out.channels
                ));
            }
        }
        // Fork Nuvio: the decoder setup is shared with `open_ac3` (the encode lane decodes the
        // same way, then encodes instead of converting).
        let (ctx, frame, core_only) = Self::open_decoder(par, entry.lossy, &name)?;
        let conv = if entry.lossy {
            Some(PcmConverter::lossy())
        } else {
            out.resamples().then(|| PcmConverter::resampled(out))
        };
        Ok(PcmDecoder {
            ctx, frame, out, buf: Vec::new(), enc_wanted: false, enc: None, enc_failed: None, conv, lossy: entry.lossy, core_only, errors: ErrorBudget::default(),
            packet_pts: None, stamp: None,
        })
    }

    // Fork Nuvio: the decoder half shared by `open` (PCM out) and `open_ac3` (AC-3 out): find,
    // allocate, parameters, `core_only` for a lossy codec, open, one frame to fill.
    unsafe fn open_decoder( // Fork Nuvio: shared by open/open_ac3 (the `lossy` gate is the caller's entry.lossy)
        par: *const AVCodecParameters, lossy: bool, name: &str,
    ) -> Result<(*mut AVCodecContext, *mut std::ffi::c_void, bool), String> {
        let codec = plx_media_codecs::ffi::avcodec_find_decoder((*par).codec_id);
        if codec.is_null() {
            return Err(format!("this FFmpeg has no {name} decoder (ci/build-ffmpeg.sh)"));
        }
        let mut ctx = plx_media_codecs::ffi::avcodec_alloc_context3(codec);
        if ctx.is_null() {
            return Err("avcodec_alloc_context3 failed".into());
        }
        let r = plx_media_codecs::ffi::avcodec_parameters_to_context(ctx, par);
        let mut core_only = false;
        if r >= 0 && lossy {
            // DTS: the 5.1 core only. The extensions (XLL, XBR, X96) are costly and the output is
            // stereo anyway; best-effort, so an FFmpeg without the option still decodes the core.
            // MP3, Vorbis and TrueHD have no such option: `av_opt_set` fails, `core_only` stays false.
            core_only = plx_media_codecs::ffi::av_opt_set(
                ctx as *mut std::ffi::c_void, c"core_only".as_ptr(), c"1".as_ptr(), AV_OPT_SEARCH_CHILDREN,
            ) >= 0;
        }
        let r = if r < 0 { r } else { plx_media_codecs::ffi::avcodec_open2(ctx, codec, std::ptr::null_mut()) };
        if r < 0 {
            plx_media_codecs::ffi::avcodec_free_context(&mut ctx);
            return Err(format!("could not open the {name} decoder ({r})"));
        }
        let frame = plx_media_codecs::ffi::av_frame_alloc();
        if frame.is_null() {
            plx_media_codecs::ffi::avcodec_free_context(&mut ctx);
            return Err("av_frame_alloc failed".into());
        }
        Ok((ctx, frame, core_only))
    }

    /// Fork Nuvio: open the AC-3 encode lane for `par`'s stream: the same decoder as [`Self::open`],
    /// but decoded frames are remapped to an AC-3 layout and encoded with the bundled native
    /// encoder (`ac3`, FLTP) instead of downmixed to stereo PCM. Only a lossy stream at 48 kHz,
    /// which is exactly the shape the route's encode gate opens this for; the encoder itself
    /// opens lazily on the first decoded frame, from that frame's own shape (a DTS-HD 7.1
    /// stream's parameters name 8 channels its `core_only` decode never produces). Anything
    /// the lane cannot take refuses rather than silently downmixing (the Load already declared
    /// AC-3, so there is no PCM fallback behind this point).
    pub unsafe fn open_ac3(par: *const AVCodecParameters) -> Result<PcmDecoder, String> {
        let name_ptr = plx_media_codecs::ffi::avcodec_get_name((*par).codec_id);
        let name = if name_ptr.is_null() {
            std::borrow::Cow::Borrowed("unknown")
        } else {
            std::ffi::CStr::from_ptr(name_ptr).to_string_lossy()
        };
        let Some(entry) = plx_os::devcaps::app_decoded_by_ffmpeg_name(&name) else {
            return Err(format!("{name} is not an app-decoded codec"));
        };
        if !entry.lossy {
            return Err(format!("{name} is not encoded to AC-3: only the lossy app-decode set is"));
        }
        let rate = (*par).sample_rate;
        if rate != 48_000 {
            return Err(format!("{name} is {rate}Hz: the AC-3 encode lane takes 48 kHz only"));
        }
        let (ctx, frame, core_only) = Self::open_decoder(par, true, &name)?;
        Ok(PcmDecoder {
            ctx, frame, out: STEREO_48K, buf: Vec::new(), enc_wanted: true, enc: None, enc_failed: None, conv: None, lossy: true, core_only,
            errors: ErrorBudget::default(), packet_pts: None, stamp: None,
        })
    }

    /// Fork Nuvio: flush the AC-3 encoder at end of stream: the samples it still holds back
    /// (under one 1536-sample frame) come out as the last packet(s), stamped by the encoder
    /// sample clock like every other AU. `None` when nothing was held (or not the encode lane).
    pub fn flush_ac3(&mut self) -> Option<(i64, Vec<u8>)> {
        let enc = self.enc.as_mut()?;
        enc.batch_stamp_ns = None;
        let mut out = Vec::new();
        if unsafe { enc.drain(&mut out, true) }.is_err() {
            return None;
        }
        (!out.is_empty()).then(|| (enc.batch_stamp_ns.unwrap_or(0), out))
    }

    /// The batcher for this decoder's output: blocks shorter than [`MIN_AU_MS`] are gathered into one AU.
    pub fn au_batcher(&self) -> AuBatcher {
        AuBatcher::new(self.out)
    }

    /// Whether the decoder is a lossy one running its core only (see the field).
    pub fn core_only(&self) -> bool {
        self.core_only
    }

    /// Decode one packet (stamped `pts`, content time in ns) into interleaved little-endian PCM of the declared
    /// width, and return the content time of the first of the bytes with them. Bit-exact (the rate is a table
    /// rate), the lossless codecs have no decoder delay: one packet is one frame, so the packet's pts is the PCM's
    /// and is what comes back. Through a converter ([`PcmConverter`]: a lossy codec, or a lossless one resampled)
    /// the stamp is the converter's own, `anchor + frames written / rate`, so it counts the frames the filter
    /// held back: the decimator's lookahead lateness (about a millisecond) is corrected by that stamp. A DTS, MP3
    /// or TrueHD frame is the same. Vorbis' decoder delay is NOT: the first packet yields nothing and the rest
    /// come out about half a block, tens of milliseconds, after their packet's pts, until a 20 ms drift re-anchors
    /// the clock; whether that matters for sync is not determined. The pts is content time and stays so: the set renders a PCM Load
    /// through a mixer channel that lacks the lip sync its own decoder gets (`pcm_lead::pcm_output_lead` is the
    /// table: on LG's `liblxa` stack 400 ms, less the output's own delay on a wireless one, the one
    /// stack that was filmed; 2018's `audiosink_new` the same figures and `lgaudiosink` 400 ms on every
    /// output, both read from the firmware; none on 2016/2017's `adecsink`, Realtek and MStar), and
    /// the correction is NOT made here but at the audio lane's one Feed (`player::engine`,
    /// `PCM_SINK_LEAD_NS`), so every producer of PCM gets it once and none stamps its own. The
    /// app-decoded codecs here are not filmed.
    ///
    /// A LOSSY stream (DTS, MP3, Vorbis, TrueHD) skips a packet or frame that fails, as the speed decoder does, and
    /// ends only after [`MAX_CONSECUTIVE_DECODE_ERRORS`] in a row; a lossless one, bit-exact or resampled, is whole
    /// or nothing, so its first failure ends it.
    pub unsafe fn decode(&mut self, pkt: *const AVPacket, pts: i64) -> Result<(i64, &[u8]), String> {
        self.buf.clear();
        self.packet_pts = Some(pts);
        self.stamp = None;
        match self.decode_packet(pkt) {
            Ok(()) => self.errors.ok(),
            Err(why) if self.lossy && self.errors.skip() => {
                plx_base::eventlog::log(&format!("ff: a packet was skipped — {why}"));
            }
            Err(why) => return Err(why),
        }
        Ok((self.stamp.unwrap_or(pts), &self.buf))
    }

    unsafe fn decode_packet(&mut self, pkt: *const AVPacket) -> Result<(), String> {
        let r = plx_media_codecs::ffi::avcodec_send_packet(self.ctx, pkt);
        if r < 0 {
            return Err(format!("avcodec_send_packet failed ({r})"));
        }
        loop {
            let r = plx_media_codecs::ffi::avcodec_receive_frame(self.ctx, self.frame);
            if r == plx_media_codecs::ffi::AVERROR_EAGAIN || r == plx_media_codecs::ffi::AVERROR_EOF {
                return Ok(());
            }
            if r < 0 {
                return Err(format!("avcodec_receive_frame failed ({r})"));
            }
            self.append_frame()?;
        }
    }

    /// The demuxer sought: what the decode carried from the old position is dropped, so the first
    /// sound at the new one is not blended with the last of the old. The decoder is flushed
    /// (`avcodec_flush_buffers`: a DTS synthesis filter bank or an MP3 bit reservoir carries state from frame
    /// to frame, which is a click at every seek), the frame buffer emptied, the error count started again and a converter's
    /// filter tail and clock forgotten ([`PcmConverter::reset`]).
    pub fn reset_stream(&mut self) {
        unsafe { plx_media_codecs::ffi::avcodec_flush_buffers(self.ctx) };
        self.buf.clear();
        self.errors = ErrorBudget::default();
        if let Some(conv) = self.conv.as_mut() {
            conv.reset();
        }
        // Fork Nuvio: the encoder drops its priming and partial frame with the seek, and the
        // next packet re-anchors its clock.
        if let Some(enc) = self.enc.as_mut() {
            unsafe { enc.reset() };
        }
    }
}

/// How many bad packets in a row a lossy stream is allowed before it is declared dead.
const MAX_CONSECUTIVE_DECODE_ERRORS: u32 = 50;

/// PURE: the count of consecutive failures a lossy stream has had.
#[derive(Default)]
struct ErrorBudget(u32);

impl ErrorBudget {
    /// A failure: whether it may be skipped (the budget is not spent).
    fn skip(&mut self) -> bool {
        self.0 += 1;
        self.0 <= MAX_CONSECUTIVE_DECODE_ERRORS
    }

    fn ok(&mut self) {
        self.0 = 0;
    }
}

impl PcmDecoder {
    /// The ONE place a decoded frame becomes the declared PCM, appended to `buf`. (Anything that
    /// ever converts the decoder's output — downmix, resample — belongs here and nowhere else.)
    unsafe fn append_frame(&mut self) -> Result<(), String> {
        // Fork Nuvio: the encode lane remaps and encodes instead of converting to PCM.
        if self.enc_wanted {
            return self.append_frame_ac3();
        }
        let base = self.frame as *const u8;
        let nb = *(base.add(OFF_AFRAME_NB_SAMPLES) as *const c_int) as usize;
        let format = *(base.add(OFF_FRAME_FORMAT) as *const c_int);
        let data = base.add(OFF_FRAME_DATA) as *const *const u8;
        if let Some(conv) = self.conv.as_mut() {
            let rate = *(base.add(OFF_AFRAME_SAMPLE_RATE) as *const c_int);
            if rate <= 0 {
                return Err(format!("decoder reported sample rate {rate}"));
            }
            let Some((fmt, planar)) = SampleFormat::from_av(format) else {
                return Err(format!("unexpected decoder sample format {format}"));
            };
            let (channels, mask) = if self.lossy {
                let channels = (*(base.add(OFF_AFRAME_NB_CHANNELS) as *const c_int)).max(0) as usize;
                // `data[]` holds eight planes: a DTS core has at most six channels, TrueHD's 7.1 bed eight.
                if channels == 0 || channels > 8 {
                    return Err(format!("unexpected decoder channel count {channels}"));
                }
                (channels, plx_media_codecs::ffi::frame_channel_mask(base))
            } else {
                // resampled lossless: S16 or S32 only, the channels the Load declared (`open` checked the file's)
                if sample_width(format).is_none() {
                    return Err(format!("unexpected decoder sample format {format}"));
                }
                (self.out.channels as usize, 0)
            };
            let width = fmt.bytes();
            let planes: Vec<&[u8]> = if planar {
                (0..channels).map(|c| std::slice::from_raw_parts(*data.add(c), nb * width)).collect()
            } else {
                vec![std::slice::from_raw_parts(*data, nb * width * channels)]
            };
            let stamp = conv.convert(self.packet_pts.take(), rate as u32, fmt, planar, channels, mask, nb, &planes, &mut self.buf);
            self.stamp = self.stamp.or(stamp);
            return Ok(());
        }
        let ch = self.out.channels as usize;
        let Some(width) = sample_width(format) else {
            return Err(format!("unexpected decoder sample format {format}"));
        };
        let out_width = self.out.bits as usize / 8;
        if !width_is_exact(width, out_width) {
            return Err(format!(
                "the file decodes to {}-bit samples but the Load declared {} bits",
                width * 8, self.out.bits
            ));
        }
        let planar = matches!(format, AV_SAMPLE_FMT_S16P | AV_SAMPLE_FMT_S32P);
        let planes: Vec<&[u8]> = if planar {
            (0..ch).map(|c| std::slice::from_raw_parts(*data.add(c), nb * width)).collect()
        } else {
            vec![std::slice::from_raw_parts(*data, nb * width * ch)]
        };
        interleave_into(&mut self.buf, &planes, planar, width, nb, ch, out_width);
        Ok(())
    }

    /// Fork Nuvio: the encode lane's frame path (see [`Ac3Enc`]): remap this decoded frame to
    /// the target layout, encode it, and append whatever complete AC-3 frames came out. The
    /// stamp is the sample clock's: the anchor (the first input packet's pts, taken once)
    /// plus the encoder's packet index times one frame, minus its priming — each AU stamped
    /// by the first packet it carries, never by a later packet's sparse container pts.
    unsafe fn append_frame_ac3(&mut self) -> Result<(), String> {
        let base = self.frame as *const u8;
        let nb = *(base.add(OFF_AFRAME_NB_SAMPLES) as *const c_int);
        if nb <= 0 {
            return Err(format!("decoder reported {nb} samples"));
        }
        let nb = nb as usize;
        let format = *(base.add(OFF_FRAME_FORMAT) as *const c_int);
        let rate = *(base.add(OFF_AFRAME_SAMPLE_RATE) as *const c_int);
        let channels = (*(base.add(OFF_AFRAME_NB_CHANNELS) as *const c_int)).max(0) as usize;
        let mask = plx_media_codecs::ffi::frame_channel_mask(base);
        let Some((fmt, planar)) = SampleFormat::from_av(format) else {
            return Err(format!("unexpected decoder sample format {format}"));
        };
        if rate != 48_000 {
            return Err(format!("decoder reported sample rate {rate}; the AC-3 encode lane takes 48000"));
        }
        if channels == 0 || channels > 8 {
            return Err(format!("unexpected decoder channel count {channels}"));
        }
        // Lazily open the encoder from THIS frame's shape: the stream parameters can name a
        // wider layout than the `core_only` decode produces (DTS-HD 7.1 → 5.1 core), and a
        // maskless parameter set (TS-sourced DTS) learns its layout here, from the frame.
        if let Some(why) = &self.enc_failed {
            return Err(why.clone());
        }
        if self.enc.is_none() {
            let opened = ac3_target_layout(channels as c_int, mask)
                .ok_or_else(|| format!("decoder layout {mask:#x}/{channels}ch has no AC-3 layout"))
                .and_then(|(dst_channels, dst_mask)| Ac3Enc::open(channels, mask, dst_channels, dst_mask));
            match opened {
                Ok(enc) => self.enc = Some(enc),
                Err(why) => {
                    self.enc_failed = Some(why.clone());
                    return Err(why);
                }
            }
        }
        let width = fmt.bytes();
        let data = base.add(OFF_FRAME_DATA) as *const *const u8;
        let planes: Vec<&[u8]> = if planar {
            (0..channels).map(|c| std::slice::from_raw_parts(*data.add(c), nb * width)).collect()
        } else {
            vec![std::slice::from_raw_parts(*data, nb * width * channels)]
        };
        let mut encoded = Vec::new();
        {
            let enc = self.enc.as_mut().expect("encode lane");
            if channels != enc.src_channels || mask != enc.src_mask {
                return Err(format!(
                    "decoder layout {mask:#x}/{channels}ch left the shape the encoder opened with ({:#x}/{}ch)",
                    enc.src_mask, enc.src_channels
                ));
            }
            if enc.anchor_ns.is_none() {
                enc.anchor_ns = Some(self.packet_pts.unwrap_or(0));
            }
            enc.batch_stamp_ns = None;
            enc.encode(&planes, fmt, planar, nb, &mut encoded)?;
            self.stamp = self.stamp.or(enc.batch_stamp_ns);
        }
        self.buf.extend_from_slice(&encoded);
        Ok(())
    }
}

impl Drop for PcmDecoder {
    fn drop(&mut self) {
        // one line a stream with a converter: what it did, and what it clipped
        if let Some(conv) = &self.conv {
            let (report, (from, to)) = (conv.report(), conv.rates());
            if report.frames_out > 0 {
                plx_base::eventlog::log(&format!(
                    "ff: PCM resampler {from}->{to}Hz: {} frames, {} clipped, peak {:.4}",
                    report.frames_out, report.clipped, report.peak
                ));
            }
        }
        unsafe {
            plx_media_codecs::ffi::av_frame_free(&mut self.frame);
            plx_media_codecs::ffi::avcodec_free_context(&mut self.ctx);
            // Fork Nuvio: the encoder's own context/packet/frame die with the decoder.
            if let Some(mut enc) = self.enc.take() {
                enc.free();
            }
        }
    }
}

// Fork Nuvio: the AC-3 encode lane. Everything below in this section serves `PcmDecoder::open_ac3`
// (the Audio Conversion = AC-3 5.1 pick): layout mapping, the native encoder wrapper, and the
// frame remap. The encoder is FFmpeg's own (`ac3`, FLTP only, 256-sample initial padding it
// already subtracts in packet pts — `ac3enc.c` in the bundled source).

/// `AVChannelLayout` mask bits, in `AVChannelLayout`'s own numbering (proven with the headers
/// in `ci/ffabi-assert.c`'s neighbours).
const CH_FL: u64 = 1 << 0;
const CH_FR: u64 = 1 << 1;
const CH_FC: u64 = 1 << 2;
const CH_LFE: u64 = 1 << 3;
const CH_BL: u64 = 1 << 4;
const CH_BR: u64 = 1 << 5;
const CH_BC: u64 = 1 << 8;
const CH_SL: u64 = 1 << 9;
const CH_SR: u64 = 1 << 10;

const CH_5_1_BACK: u64 = CH_FL | CH_FR | CH_FC | CH_LFE | CH_BL | CH_BR;
const CH_5_1_SIDE: u64 = CH_FL | CH_FR | CH_FC | CH_LFE | CH_SL | CH_SR;
const CH_5_0_BACK: u64 = CH_FL | CH_FR | CH_FC | CH_BL | CH_BR;
const CH_5_0_SIDE: u64 = CH_FL | CH_FR | CH_FC | CH_SL | CH_SR;
const CH_QUAD: u64 = CH_FL | CH_FR | CH_BL | CH_BR;
const CH_4_0: u64 = CH_FL | CH_FR | CH_FC | CH_BC;
const CH_3_1: u64 = CH_FL | CH_FR | CH_FC | CH_LFE;
const CH_SURROUND: u64 = CH_FL | CH_FR | CH_FC;
const CH_2_1: u64 = CH_FL | CH_FR | CH_LFE;

/// The channel names (mask bits) in stream order: the mask's set bits ascending, or — when the
/// decoder stated no mask — the order the counts are universally read in (the same assumption
/// the stereo downmix makes by count). At most eight, the decoder frame's plane count here.
fn ac3_channel_names(mask: u64, channels: usize) -> Vec<u64> {
    if mask != 0 {
        let mut names: Vec<u64> = (0..16).filter_map(|b| {
            let bit = 1u64 << b;
            (mask & bit != 0).then_some(bit)
        }).collect();
        names.truncate(channels.max(1).min(8));
        return names;
    }
    let assumed: &[u64] = match channels {
        0 | 1 => &[CH_FL],
        2 => &[CH_FL, CH_FR],
        3 => &[CH_FL, CH_FR, CH_FC],
        4 => &[CH_FL, CH_FR, CH_BL, CH_BR],
        5 => &[CH_FL, CH_FR, CH_FC, CH_BL, CH_BR],
        6 => &[CH_FL, CH_FR, CH_FC, CH_LFE, CH_BL, CH_BR],
        7 => &[CH_FL, CH_FR, CH_FC, CH_LFE, CH_BL, CH_BR, CH_BC],
        _ => &[CH_FL, CH_FR, CH_FC, CH_LFE, CH_BL, CH_BR, CH_SL, CH_SR],
    };
    assumed.to_vec()
}

/// Fork Nuvio: the AC-3 layout a source of `channels` with native mask `mask` encodes to, as
/// `(channels, mask)`. Side/back pairs fold onto each other (7.1 → 5.1 back), a back centre
/// folds onto the back pair, and anything without a front pair has no AC-3 layout here.
fn ac3_target_layout(channels: i32, mask: u64) -> Option<(usize, u64)> {
    if !(3..=8).contains(&channels) {
        return None;
    }
    let names = ac3_channel_names(mask, channels as usize);
    let has = |bit: u64| names.contains(&bit);
    let back_pair = (has(CH_BL) || has(CH_SL), has(CH_BR) || has(CH_SR));
    if has(CH_FL) && has(CH_FR) && has(CH_FC) && has(CH_LFE) && back_pair.0 && back_pair.1 {
        return Some(if has(CH_BL) || has(CH_BR) { (6, CH_5_1_BACK) } else { (6, CH_5_1_SIDE) });
    }
    if has(CH_FL) && has(CH_FR) && has(CH_FC) && back_pair.0 && back_pair.1 {
        return Some(if has(CH_BL) || has(CH_BR) { (5, CH_5_0_BACK) } else { (5, CH_5_0_SIDE) });
    }
    if has(CH_FL) && has(CH_FR) && has(CH_BL) && has(CH_BR) {
        return Some((4, CH_QUAD));
    }
    if has(CH_FL) && has(CH_FR) && has(CH_FC) && has(CH_BC) {
        return Some((4, CH_4_0));
    }
    if has(CH_FL) && has(CH_FR) && has(CH_FC) && has(CH_LFE) {
        return Some((4, CH_3_1));
    }
    if has(CH_FL) && has(CH_FR) && has(CH_FC) {
        return Some((3, CH_SURROUND));
    }
    if has(CH_FL) && has(CH_FR) && has(CH_LFE) {
        return Some((3, CH_2_1));
    }
    None
}

/// Fork Nuvio: the remap matrix from the source layout to the target: one row per target
/// channel (mask bits ascending), coefficients over the source channels in stream order.
/// Same-named channels pass at unity; a side folds onto its back (or the reverse) and a back
/// centre onto both backs, each at -3 dB so two full-scale contributors cannot clip.
fn ac3_coeffs(src_mask: u64, src_channels: usize, dst_mask: u64) -> Vec<[f32; 8]> {
    const M3DB: f32 = std::f32::consts::FRAC_1_SQRT_2;
    let names = ac3_channel_names(src_mask, src_channels);
    let at = |bit: u64| names.iter().position(|&n| n == bit);
    let mut rows = Vec::new();
    for b in 0..16 {
        let dst = 1u64 << b;
        if dst_mask & dst == 0 {
            continue;
        }
        let mut row = [0.0f32; 8];
        let put = |row: &mut [f32; 8], bit: u64, gain: f32| {
            if let Some(i) = at(bit) {
                row[i] += gain;
            }
        };
        match dst {
            CH_BL => { put(&mut row, CH_BL, 1.0); put(&mut row, CH_SL, M3DB); put(&mut row, CH_BC, M3DB); }
            CH_BR => { put(&mut row, CH_BR, 1.0); put(&mut row, CH_SR, M3DB); put(&mut row, CH_BC, M3DB); }
            CH_SL => { put(&mut row, CH_SL, 1.0); put(&mut row, CH_BL, M3DB); put(&mut row, CH_BC, M3DB); }
            CH_SR => { put(&mut row, CH_SR, 1.0); put(&mut row, CH_BR, M3DB); put(&mut row, CH_BC, M3DB); }
            CH_BC => { put(&mut row, CH_BC, 1.0); put(&mut row, CH_BL, M3DB); put(&mut row, CH_BR, M3DB); }
            _ => put(&mut row, dst, 1.0),
        }
        rows.push(row);
    }
    rows
}

/// Fork Nuvio: one decoded sample as -1.0..1.0-class float (the same reading
/// `speed_audio::SampleFormat::read` does, for the formats a lossy decoder produces).
fn ac3_read_sample(fmt: SampleFormat, planes: &[&[u8]], planar: bool, channels: usize, c: usize, i: usize) -> f32 {
    let (plane, idx) = if planar { (planes[c], i) } else { (planes[0], i * channels + c) };
    let w = fmt.bytes();
    let b = &plane[idx * w..(idx + 1) * w];
    match fmt {
        SampleFormat::U8 => (b[0] as f32 - 128.0) / 128.0,
        SampleFormat::S16 => i16::from_ne_bytes([b[0], b[1]]) as f32 / 32_768.0,
        SampleFormat::S32 => i32::from_ne_bytes([b[0], b[1], b[2], b[3]]) as f32 / 2_147_483_648.0,
        SampleFormat::Flt => f32::from_ne_bytes([b[0], b[1], b[2], b[3]]),
        SampleFormat::Dbl => f64::from_ne_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]) as f32,
    }
}

/// Fork Nuvio: the bundled AC-3 encoder plus the remap state for one stream. Owned by the one
/// demux thread that opened it (inside [`PcmDecoder`]).
struct Ac3Enc {
    ctx: *mut AVCodecContext,
    pkt: *mut AVPacket,
    frame: *mut std::ffi::c_void,
    src_channels: usize,
    src_mask: u64,
    dst_channels: usize,
    dst_mask: u64,
    coeffs: Vec<[f32; 8]>,
    /// Cumulative input samples SENT to the encoder, at 48 kHz: the encoder frame pts clock.
    next_pts: i64,
    /// Content pts of the first input frame fed, taken once (the sample clock's anchor).
    anchor_ns: Option<i64>,
    /// The encoder's priming in samples (`initial_padding`, read back at open): packet *k*
    /// carries input samples `[k*1536 − delay, …)`, so its content stamp is the anchor plus
    /// that offset — never a later packet's container pts (sparse on Opus, jittered elsewhere).
    delay_samples: i64,
    /// Complete AC-3 frames emitted so far (the stamp clock's packet index).
    packets_emitted: u64,
    /// Stamp of the first packet emitted in the current batch (one `decode` call), in ns.
    batch_stamp_ns: Option<i64>,
    /// Scratch target planes (FLTP), reused frame to frame.
    planes: Vec<Vec<f32>>,
    // Fork Nuvio: remapped samples waiting for a whole encoder frame. ac3enc rejects a
    // non-final frame that is not exactly 1536 samples ("frame_size was not respected"), and
    // decoded frames arrive in 512s (DTS), 40s (TrueHD) or 960s (Opus), so the lane gathers
    // across packets and pads the tail at flush.
    acc: Vec<Vec<f32>>,
    acc_frames: usize,
}

/// Fork Nuvio: samples per AC-3 encode frame (`AC3_BLOCK_SIZE` × six blocks in `ac3enc.c`).
/// `open` reads the context's own `frame_size` back and refuses the lane if a future FFmpeg
/// moves it, so this constant can never silently desync from the encoder.
const AC3_FRAME_SAMPLES: usize = 1536;

// Owned by the one demux thread that opened it.
unsafe impl Send for Ac3Enc {}

impl Ac3Enc {
    /// Fork Nuvio: open the native `ac3` encoder for `dst` at 48 kHz FLTP. The parameters
    /// carry the shape (the sanctioned path); the context's `time_base` — not a parameter —
    /// is poked through the proven offset, as the demuxer's other context fields are.
    unsafe fn open(src_channels: usize, src_mask: u64, dst_channels: usize, dst_mask: u64) -> Result<Ac3Enc, String> {
        let codec = plx_media_codecs::ffi::avcodec_find_encoder_by_name(b"ac3\0".as_ptr() as *const std::ffi::c_char);
        if codec.is_null() {
            return Err("this FFmpeg has no ac3 encoder (ci/build-ffmpeg.sh)".into());
        }
        let mut par = plx_media_codecs::ffi::avcodec_parameters_alloc();
        if par.is_null() {
            return Err("avcodec_parameters_alloc failed".into());
        }
        (*par).codec_type = 1; // AVMEDIA_TYPE_AUDIO (proven in ci/ffabi-assert.c's neighbours)
        (*par).codec_id = 86_019; // AV_CODEC_ID_AC3 (same proof)
        (*par).format = 8; // AV_SAMPLE_FMT_FLTP, the float encoder's only format
        (*par).bit_rate = i64::from([0, 0, 0, 256_000, 384_000, 512_000, 640_000][dst_channels.min(6)]);
        (*par).sample_rate = 48_000;
        (*par).ch_layout.order = 1; // AV_CHANNEL_ORDER_NATIVE
        (*par).ch_layout.nb_channels = dst_channels as c_int;
        (*par).ch_layout.u_mask = dst_mask;
        let mut ctx = plx_media_codecs::ffi::avcodec_alloc_context3(codec);
        if ctx.is_null() {
            plx_media_codecs::ffi::avcodec_parameters_free(&mut par);
            return Err("avcodec_alloc_context3 failed".into());
        }
        let r = plx_media_codecs::ffi::avcodec_parameters_to_context(ctx, par);
        plx_media_codecs::ffi::avcodec_parameters_free(&mut par);
        if r < 0 {
            plx_media_codecs::ffi::avcodec_free_context(&mut ctx);
            return Err(format!("avcodec_parameters_to_context (ac3) failed ({r})"));
        }
        {
            let base = ctx as *mut u8;
            *(base.add(OFF_ACODEC_TIME_BASE) as *mut AVRational) = AVRational { num: 1, den: 48_000 };
            *(base.add(OFF_ACODEC_SAMPLE_FMT) as *mut c_int) = 8;
            *(base.add(OFF_ACODEC_SAMPLE_RATE) as *mut c_int) = 48_000;
            *(base.add(OFF_ACODEC_BIT_RATE) as *mut i64) = i64::from([0, 0, 0, 256_000, 384_000, 512_000, 640_000][dst_channels.min(6)]);
            let layout = base.add(OFF_ACODEC_CH_LAYOUT);
            *(layout as *mut c_int) = 1;
            *(layout.add(4) as *mut c_int) = dst_channels as c_int;
            *(layout.add(8) as *mut u64) = dst_mask;
            let r2 = plx_media_codecs::ffi::avcodec_open2(ctx, codec, std::ptr::null_mut());
            if r2 < 0 {
                plx_media_codecs::ffi::avcodec_free_context(&mut ctx);
                return Err(format!("could not open the ac3 encoder ({r2})"));
            }
            if r2 >= 0 {
                let pkt = plx_media_codecs::ffi::av_packet_alloc();
                let frame = plx_media_codecs::ffi::av_frame_alloc();
                if !pkt.is_null() && !frame.is_null() {
                    // The priming the encoder already subtracts in packet pts (256 samples
                    // for ac3enc); read back so a build that changed it logs the truth.
                    let delay = *(base.add(OFF_ACODEC_INITIAL_PADDING) as *const c_int);
                    plx_base::eventlog::log(&format!("ff: ac3 encoder open (delay {delay} samples)"));
                    // The accumulator below is built for exactly this frame size; a build
                    // that moved it refuses the lane here instead of desyncing silently.
                    if *(base.add(OFF_ACODEC_FRAME_SIZE) as *const c_int) != AC3_FRAME_SAMPLES as c_int {
                        let mut p = pkt;
                        plx_media_codecs::ffi::av_packet_free(&mut p);
                        let mut f = frame;
                        plx_media_codecs::ffi::av_frame_free(&mut f);
                        plx_media_codecs::ffi::avcodec_free_context(&mut ctx);
                        return Err("the ac3 encoder's frame size is not 1536 samples".into());
                    }
                    return Ok(Ac3Enc {
                        ctx, pkt, frame, src_channels, src_mask, dst_channels, dst_mask,
                        coeffs: ac3_coeffs(src_mask, src_channels, dst_mask),
                        next_pts: 0, anchor_ns: None, delay_samples: i64::from(delay),
                        packets_emitted: 0, batch_stamp_ns: None,
                        planes: vec![Vec::new(); dst_channels],
                        acc: vec![Vec::new(); dst_channels], acc_frames: 0,
                    });
                }
                if !pkt.is_null() {
                    let mut p = pkt;
                    plx_media_codecs::ffi::av_packet_free(&mut p);
                }
                if !frame.is_null() {
                    let mut f = frame;
                    plx_media_codecs::ffi::av_frame_free(&mut f);
                }
            }
        }
        plx_media_codecs::ffi::avcodec_free_context(&mut ctx);
        Err("av_packet_alloc/av_frame_alloc failed".into())
    }

    /// Fork Nuvio: drain every packet the encoder currently holds into `out`, stamping the
    /// first. With `flush`, the null frame goes in first (end of stream).
    unsafe fn drain(&mut self, out: &mut Vec<u8>, flush: bool) -> Result<(), String> {
        if flush {
            // Fork Nuvio: a partial tail encodes as one last block padded with silence (the
            // encoder rejects a short non-final frame), then the null frame flushes it.
            while self.acc_frames >= AC3_FRAME_SAMPLES {
                self.send_block(out)?;
            }
            if self.acc_frames > 0 {
                for plane in &mut self.acc {
                    plane.resize(AC3_FRAME_SAMPLES, 0.0);
                }
                self.acc_frames = AC3_FRAME_SAMPLES;
                self.send_block(out)?;
            }
            // A flush the encoder has already taken answers negatively; draining is the point.
            let _ = plx_media_codecs::ffi::avcodec_send_frame(self.ctx, std::ptr::null());
        }
        // Counted locally and committed only on a clean drain: a batch that errors midway
        // is dropped whole by the caller, and its packets must not advance the stamp clock.
        let base = self.packets_emitted;
        let mut emitted: u64 = 0;
        loop {
            let r = plx_media_codecs::ffi::avcodec_receive_packet(self.ctx, self.pkt);
            if r == plx_media_codecs::ffi::AVERROR_EAGAIN || r == plx_media_codecs::ffi::AVERROR_EOF {
                self.packets_emitted = base + emitted;
                return Ok(());
            }
            if r < 0 {
                return Err(format!("avcodec_receive_packet (ac3) failed ({r})"));
            }
            if self.batch_stamp_ns.is_none() {
                // The sample clock, not the packet's container pts: packet k covers input
                // samples from k*1536 − delay, clamped to the anchor for the priming packet.
                let anchor = self.anchor_ns.unwrap_or(0);
                let samples = i128::from(base + emitted) * (AC3_FRAME_SAMPLES as i128) - i128::from(self.delay_samples);
                let stamp = anchor + (samples * 1_000_000_000 / 48_000) as i64;
                self.batch_stamp_ns = Some(stamp.max(anchor));
            }
            emitted += 1;
            let data = std::slice::from_raw_parts((*self.pkt).data, (*self.pkt).size.max(0) as usize);
            out.extend_from_slice(data);
            plx_media_codecs::ffi::av_packet_unref(self.pkt);
        }
    }

    /// Fork Nuvio: encode one decoded frame (`planes` are its channels in `fmt`): remap it
    /// into the accumulator and send every whole 1536-sample block it completes.
    #[allow(clippy::too_many_arguments)]
    unsafe fn encode(
        &mut self, planes: &[&[u8]], fmt: SampleFormat, planar: bool, frames: usize, out: &mut Vec<u8>,
    ) -> Result<(), String> {
        // Remap to the target planes, appended to the accumulator.
        for (dst, plane) in self.planes.iter_mut().enumerate() {
            plane.clear();
            plane.resize(frames, 0.0);
            let row = &self.coeffs[dst];
            for i in 0..frames {
                let mut v = 0.0f32;
                for (src, &g) in row.iter().enumerate() {
                    if g != 0.0 {
                        v += g * ac3_read_sample(fmt, planes, planar, self.src_channels, src, i);
                    }
                }
                plane[i] = v;
            }
            self.acc[dst].extend_from_slice(plane);
        }
        self.acc_frames += frames;
        while self.acc_frames >= AC3_FRAME_SAMPLES {
            self.send_block(out)?;
        }
        Ok(())
    }

    /// Fork Nuvio: send exactly one encoder frame (the accumulator's first 1536 samples per
    /// channel) and drain whatever it completes. The caller guarantees a whole block (the
    /// flush path pads the tail to one).
    unsafe fn send_block(&mut self, out: &mut Vec<u8>) -> Result<(), String> {
        let base = self.frame as *mut u8;
        plx_media_codecs::ffi::av_frame_unref(self.frame);
        *(base.add(OFF_AFRAME_NB_SAMPLES) as *mut c_int) = AC3_FRAME_SAMPLES as c_int;
        *(base.add(OFF_FRAME_FORMAT) as *mut c_int) = 8; // AV_SAMPLE_FMT_FLTP
        *(base.add(OFF_AFRAME_SAMPLE_RATE) as *mut c_int) = 48_000;
        *(base.add(OFF_AFRAME_CH_ORDER) as *mut c_int) = 1;
        *(base.add(OFF_AFRAME_NB_CHANNELS) as *mut c_int) = self.dst_channels as c_int;
        *(base.add(OFF_AFRAME_CH_MASK) as *mut u64) = self.dst_mask;
        *(base.add(OFF_FRAME_PTS) as *mut i64) = self.next_pts;
        let r = plx_media_codecs::ffi::av_frame_get_buffer(self.frame, 0);
        if r < 0 {
            return Err(format!("av_frame_get_buffer (ac3) failed ({r})"));
        }
        let data = base.add(OFF_FRAME_DATA) as *mut *mut f32;
        for (c, plane) in self.acc.iter().enumerate() {
            let dst = std::slice::from_raw_parts_mut(*data.add(c), AC3_FRAME_SAMPLES);
            dst.copy_from_slice(&plane[..AC3_FRAME_SAMPLES]);
        }
        let mut r = plx_media_codecs::ffi::avcodec_send_frame(self.ctx, self.frame);
        if r == plx_media_codecs::ffi::AVERROR_EAGAIN {
            self.drain(out, false)?;
            r = plx_media_codecs::ffi::avcodec_send_frame(self.ctx, self.frame);
        }
        if r < 0 {
            return Err(format!("avcodec_send_frame (ac3) failed ({r})"));
        }
        self.next_pts += AC3_FRAME_SAMPLES as i64;
        self.acc_frames -= AC3_FRAME_SAMPLES;
        for plane in &mut self.acc {
            plane.drain(..AC3_FRAME_SAMPLES);
        }
        self.drain(out, false)
    }

    /// Fork Nuvio: a seek: drop the priming/partial frame and restart the pts clock.
    unsafe fn reset(&mut self) {
        plx_media_codecs::ffi::avcodec_flush_buffers(self.ctx);
        plx_media_codecs::ffi::av_frame_unref(self.frame);
        self.next_pts = 0;
        self.anchor_ns = None;
        self.batch_stamp_ns = None;
        self.packets_emitted = 0;
        for plane in &mut self.acc {
            plane.clear();
        }
        self.acc_frames = 0;
    }

    unsafe fn free(&mut self) {
        plx_media_codecs::ffi::av_frame_free(&mut self.frame);
        plx_media_codecs::ffi::av_packet_free(&mut self.pkt);
        plx_media_codecs::ffi::avcodec_free_context(&mut self.ctx);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s16(v: &[i16]) -> Vec<u8> {
        v.iter().flat_map(|x| x.to_ne_bytes()).collect()
    }
    fn s32(v: &[i32]) -> Vec<u8> {
        v.iter().flat_map(|x| x.to_ne_bytes()).collect()
    }

    // Fork Nuvio: the AC-3 encode lane's layout mapping. DTS 5.1 (mask 0x3f) and
    // TrueHD 7.1 (0x63f) are the shapes that matter; an unstated mask reads by count.
    #[test]
    fn ac3_target_layout_maps_the_shapes_the_lane_takes() {
        assert_eq!(ac3_target_layout(6, 0x3f), Some((6, CH_5_1_BACK)));
        assert_eq!(ac3_target_layout(6, CH_5_1_SIDE), Some((6, CH_5_1_SIDE)));
        assert_eq!(ac3_target_layout(8, 0x63f), Some((6, CH_5_1_BACK)), "7.1 folds to 5.1 back");
        assert_eq!(ac3_target_layout(6, 0), Some((6, CH_5_1_BACK)), "unstated 6ch reads as 5.1");
        assert_eq!(ac3_target_layout(8, 0), Some((6, CH_5_1_BACK)), "unstated 8ch reads as 7.1");
        assert_eq!(ac3_target_layout(5, CH_5_0_BACK), Some((5, CH_5_0_BACK)));
        assert_eq!(ac3_target_layout(4, CH_QUAD), Some((4, CH_QUAD)));
        assert_eq!(ac3_target_layout(2, CH_FL | CH_FR), None, "stereo never takes the lane");
        assert_eq!(ac3_target_layout(9, 0), None);
    }

    #[test]
    fn ac3_coeffs_fold_sides_onto_backs_at_minus_3db() {
        // 7.1 (FL FR FC LFE BL BR SL SR) -> 5.1 back: BL keeps BL at unity and gains SL.
        let rows = ac3_coeffs(0x63f, 8, CH_5_1_BACK);
        assert_eq!(rows.len(), 6);
        let bl = rows[4];
        assert_eq!(bl[4], 1.0, "BL passes");
        assert!((bl[6] - std::f32::consts::FRAC_1_SQRT_2).abs() < 1e-6, "SL folds in: {bl:?}");
        assert_eq!(rows[0], [1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0], "FL is direct");
        // 5.1 back -> 5.1 back is the identity.
        let id = ac3_coeffs(CH_5_1_BACK, 6, CH_5_1_BACK);
        for (i, row) in id.iter().enumerate() {
            assert_eq!(row[i], 1.0, "row {i} direct");
            assert_eq!(row.iter().filter(|&&v| v != 0.0).count(), 1, "row {i} pure: {row:?}");
        }
    }

    #[test]
    fn packed_s16_passes_through_bit_exact() {
        let src = s16(&[1, -2, 32767, -32768]);
        let mut out = Vec::new();
        interleave_into(&mut out, &[&src], false, 2, 2, 2, 2);
        let le: Vec<u8> = [1i16, -2, 32767, -32768].iter().flat_map(|x| x.to_le_bytes()).collect();
        assert_eq!(out, le);
    }

    #[test]
    fn planar_is_interleaved_frame_by_frame() {
        let (l, r) = (s16(&[10, 11, 12]), s16(&[-10, -11, -12]));
        let mut out = Vec::new();
        interleave_into(&mut out, &[&l, &r], true, 2, 3, 2, 2);
        let want: Vec<u8> = [10i16, -10, 11, -11, 12, -12].iter().flat_map(|x| x.to_le_bytes()).collect();
        assert_eq!(out, want);
    }

    #[test]
    fn a_24_bit_source_in_s32_keeps_every_bit() {
        // FFmpeg left-justifies 24-bit FLAC in S32: the low byte is zero, the value is exact.
        let samples = [0x7fff_ff00_u32 as i32, 0x8000_0100_u32 as i32, 0x0012_3400];
        let src = s32(&samples);
        let mut out = Vec::new();
        interleave_into(&mut out, &[&src], false, 4, 3, 1, 4);
        let want: Vec<u8> = samples.iter().flat_map(|x| x.to_le_bytes()).collect();
        assert_eq!(out, want);
    }

    #[test]
    fn widening_16_to_32_is_the_same_value() {
        let src = s16(&[-1, 1]);
        let mut out = Vec::new();
        interleave_into(&mut out, &[&src], false, 2, 1, 2, 4);
        let want: Vec<u8> = [-1i32 << 16, 1 << 16].iter().flat_map(|x| x.to_le_bytes()).collect();
        assert_eq!(out, want);
    }

    /// The Load declared the width from the PMS facts; a file that decodes wider than that would be
    /// truncated by [`interleave_into`], which is not bit-exact. It is refused instead.
    #[test]
    fn a_decode_wider_than_the_declared_width_is_refused_not_truncated() {
        assert!(width_is_exact(2, 2) && width_is_exact(2, 4) && width_is_exact(4, 4));
        assert!(!width_is_exact(4, 2), "24-bit audio declared as 16");
    }

    /// **Tiny blocks become AUs of about 10 ms**: TrueHD's 40-frame access units are gathered, each AU
    /// carries the pts of its first block, a block already long enough passes through whole under its
    /// own pts, the tail comes out at the end of the stream and a seek drops it.
    #[test]
    fn small_blocks_are_gathered_into_ten_millisecond_aus_and_big_ones_pass_whole() {
        let mut b = AuBatcher::new(STEREO_48K);
        let block = vec![7u8; 40 * 4]; // 40 frames: 0.83 ms
        let mut aus: Vec<(i64, usize)> = Vec::new();
        for i in 0..30 {
            if let Some((pts, au)) = b.push(i * 833_333, &block) {
                assert!(au.iter().all(|&v| v == 7));
                aus.push((pts, au.len()));
            }
        }
        assert_eq!(aus, [(0, 480 * 4), (12 * 833_333, 480 * 4)], "480 frames each, stamped by their first block");
        assert_eq!(b.take().map(|(p, a)| (p, a.len())), Some((24 * 833_333, 6 * 40 * 4)), "the tail at the end of the stream");
        assert!(b.take().is_none(), "and only once");
        let big = vec![1u8; 512 * 4]; // a DTS frame: 10.7 ms
        assert_eq!(b.push(5_000, &big).map(|(p, a)| (p, a.len())), Some((5_000, 512 * 4)), "passes whole");
        assert!(b.push(9_000, &[]).is_none(), "an empty block is nothing");
        b.push(10_000, &block);
        b.clear();
        assert!(b.take().is_none(), "a seek drops what was gathered");
        assert_eq!(b.push(20_000, &block).map(|a| a.0), None);
        let mut lossless = AuBatcher::new(PcmOut::exact(96_000, 32, 2));
        assert!(lossless.push(0, &vec![0u8; 960 * 8]).is_some(), "10 ms of 96 kHz 32-bit stereo is its own AU");
        assert!(lossless.push(1, &vec![0u8; 100 * 8]).is_none());
    }

    /// **A gap in the content time splits the AU.** Matroska stamps in milliseconds, so the 0.83 ms
    /// blocks of a TrueHD stream jitter by up to a millisecond around where their length puts them and
    /// are still one run; a skipped packet or a jump of tens of milliseconds is not, and one stamp must
    /// not span it (the audio after it would play early). The gathered part goes out first, short, and
    /// the block that revealed the gap starts the next AU.
    #[test]
    fn a_gap_in_the_content_time_ends_the_au_but_millisecond_jitter_does_not() {
        let block = vec![3u8; 40 * 4]; // 40 frames = 833_333 ns
        let mut b = AuBatcher::new(STEREO_48K);
        let jitter = [0i64, 1_000_000, -900_000, 700_000, -600_000, 900_000];
        for (i, j) in jitter.iter().enumerate() {
            assert!(b.push(i as i64 * 833_333 + j, &block).is_none(), "block {i}: jitter is not a gap");
        }
        // a 30 ms hole after six blocks
        let after = 6 * 833_333 + 30_000_000;
        let (pts, len) = b.push(after, &block).map(|(p, a)| (p, a.len())).expect("the gap ends the AU");
        assert_eq!((pts, len), (jitter[0], 6 * 40 * 4), "the six blocks before it, stamped by the first");
        let (pts, len) = b.take().map(|(p, a)| (p, a.len())).expect("the block after the gap is pending");
        assert_eq!((pts, len), (after, 40 * 4), "and stamped by its own time");
        // running time moves backwards (a duplicate packet): also a gap
        b.push(1_000_000_000, &block);
        assert!(b.push(500_000_000, &block).is_some());
    }

    fn flt(v: &[f32]) -> Vec<u8> {
        v.iter().flat_map(|x| x.to_ne_bytes()).collect()
    }
    fn s16_le(out: &[u8]) -> Vec<i16> {
        out.chunks(2).map(|b| i16::from_le_bytes([b[0], b[1]])).collect()
    }

    /// **The lossy shape's conversion**: any layout in, interleaved stereo S16 LE at 48 kHz out.
    /// A planar 5.1 of silence plus a full-scale front-left becomes a stereo frame whose left is
    /// the scaled front-left and whose right is silent, so the downmix really ran.
    #[test]
    fn a_planar_51_is_downmixed_to_interleaved_stereo_s16() {
        let mut conv = PcmConverter::lossy();
        let one = flt(&[1.0, 1.0]);
        let zero = flt(&[0.0, 0.0]);
        let planes: Vec<&[u8]> = vec![&one, &zero, &zero, &zero, &zero, &zero];
        let mut out = Vec::new();
        conv.convert(None, 48_000, plx_media_codecs::speed_audio::SampleFormat::Flt, true, 6, 0, 2, &planes, &mut out);
        let v = s16_le(&out);
        assert_eq!(v.len(), 4, "two stereo frames");
        assert!(v[0] > 8_000 && v[0] < 32_767, "front-left scaled so a full-scale 5.1 cannot clip: {}", v[0]);
        assert_eq!((v[1], v[3]), (0, 0), "nothing on the right");
        assert_eq!(v[0], v[2]);
    }

    /// The layout reaches the mix: a quad (FL FR SL SR) with sound only on its left surround comes
    /// out on the left, where mixing by count (a 4-channel layout has no surrounds) would drop it.
    #[test]
    fn the_frames_own_channel_layout_decides_where_a_surround_goes() {
        let mut conv = PcmConverter::lossy();
        let sl_only = [flt(&[0.0]), flt(&[0.0]), flt(&[0.0]), flt(&[0.0])];
        let (fl, fr, sl, sr) = (sl_only[0].clone(), sl_only[1].clone(), flt(&[0.5]), sl_only[3].clone());
        let planes: Vec<&[u8]> = vec![&fl, &fr, &sl, &sr];
        let quad = (1u64 << 0) | (1 << 1) | (1 << 9) | (1 << 10);
        let mut out = Vec::new();
        conv.convert(None, 48_000, plx_media_codecs::speed_audio::SampleFormat::Flt, true, 4, quad, 1, &planes, &mut out);
        let v = s16_le(&out);
        assert!(v[0] > 1_000 && v[1] == 0, "the left surround is on the left only: {v:?}");
    }

    #[test]
    fn a_44100_source_comes_out_at_48000_in_the_same_duration() {
        let mut conv = PcmConverter::lossy();
        let block = flt(&vec![0.25; 4410]);
        let mut out = Vec::new();
        for _ in 0..10 {
            conv.convert(None, 44_100, plx_media_codecs::speed_audio::SampleFormat::Flt, false, 1, 0, 4410, &[&block], &mut out);
        }
        let frames = out.len() / 4;
        assert!((47_990..=48_010).contains(&frames), "1 s of 44.1 kHz is ~48000 frames, got {frames}");
    }

    #[test]
    fn a_rate_change_mid_stream_is_followed_not_played_at_the_old_pitch() {
        let mut conv = PcmConverter::lossy();
        let mut out = Vec::new();
        let a = flt(&vec![0.1; 480]);
        conv.convert(None, 48_000, plx_media_codecs::speed_audio::SampleFormat::Flt, false, 1, 0, 480, &[&a], &mut out);
        assert_eq!(out.len() / 4, 480);
        let b = flt(&vec![0.1; 441]);
        let before = out.len();
        conv.convert(None, 44_100, plx_media_codecs::speed_audio::SampleFormat::Flt, false, 1, 0, 441, &[&b], &mut out);
        let got = (out.len() - before) / 4;
        assert!((470..=482).contains(&got), "10 ms of 44.1 kHz is ~480 frames, got {got}");
    }

    #[test]
    fn samples_past_full_scale_clamp_instead_of_wrapping() {
        let mut conv = PcmConverter::lossy();
        let src = flt(&[2.0, -2.0, 1.0, -1.0]);
        let mut out = Vec::new();
        conv.convert(None, 48_000, plx_media_codecs::speed_audio::SampleFormat::Flt, false, 1, 0, 4, &[&src], &mut out);
        assert_eq!(s16_le(&out), vec![32_767, 32_767, -32_768, -32_768, 32_767, 32_767, -32_768, -32_768]);
    }

    /// A lossy stream survives the odd bad packet (the speed decoder skips them too) but not a
    /// dead one: a run of consecutive failures ends it, and any success starts the count again.
    #[test]
    fn a_lossy_stream_skips_isolated_bad_packets_and_gives_up_on_a_run() {
        let mut b = ErrorBudget::default();
        for _ in 0..MAX_CONSECUTIVE_DECODE_ERRORS {
            assert!(b.skip(), "within the budget");
        }
        assert!(!b.skip(), "one past it: the stream is dead");
        let mut b = ErrorBudget::default();
        for _ in 0..10 * MAX_CONSECUTIVE_DECODE_ERRORS {
            assert!(b.skip());
            b.ok();
        }
    }

    #[test]
    fn a_reset_forgets_the_resampler_tail_so_a_seek_does_not_blend_positions() {
        let mut conv = PcmConverter::lossy();
        let mut out = Vec::new();
        let a = flt(&vec![1.0; 441]);
        conv.convert(None, 44_100, plx_media_codecs::speed_audio::SampleFormat::Flt, false, 1, 0, 441, &[&a], &mut out);
        conv.reset();
        out.clear();
        let b = flt(&vec![-1.0; 441]);
        conv.convert(None, 44_100, plx_media_codecs::speed_audio::SampleFormat::Flt, false, 1, 0, 441, &[&b], &mut out);
        let first = i16::from_le_bytes([out[0], out[1]]);
        assert_eq!(first, -32_768, "the first frame after a seek is the new position's, not a blend with the old tail");
    }

    // ---- the converter: stamps, seeks, saturation, the lossless-resampled shape ----

    fn s32_le(out: &[u8]) -> Vec<i32> {
        out.chunks(4).map(|b| i32::from_le_bytes([b[0], b[1], b[2], b[3]])).collect()
    }

    /// `frames` interleaved stereo S32 frames of repeatable noise, up to half scale.
    fn noise(frames: usize, seed: u32) -> Vec<i32> {
        let mut x = seed;
        (0..frames * 2).map(|_| { x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223); (x as i32) / 2 }).collect()
    }

    /// Content time of `frames` frames at `rate` Hz after `base`: the exact (i128) value the clock must give.
    fn after(base: i64, frames: u64, rate: u32) -> i64 {
        base + (i128::from(frames) * 1_000_000_000 / i128::from(rate)) as i64
    }

    /// Feed interleaved stereo S32 `input` to `conv` in blocks of `block` frames, each stamped where its position in
    /// the stream puts it (from `base`, at `rate`); the (stamp, bytes) of every block that wrote.
    fn run_blocks(conv: &mut PcmConverter, input: &[i32], rate: u32, block: usize, base: i64) -> Vec<(i64, Vec<u8>)> {
        let mut got = Vec::new();
        for (i, b) in input.chunks(block * 2).enumerate() {
            let bytes = s32(b);
            let mut out = Vec::new();
            let pts = after(base, (i * block) as u64, rate);
            if let Some(stamp) = conv.convert(Some(pts), rate, SampleFormat::S32, false, 2, 0, b.len() / 2, &[&bytes], &mut out) {
                got.push((stamp, out));
            }
        }
        got
    }

    /// The stamps of `blocks` are `base` plus the frames written before each, at `rate`, to the nanosecond.
    fn assert_stamps_step_by_frames_written(blocks: &[(i64, Vec<u8>)], base: i64, rate: u32, frame_bytes: usize, what: &str) {
        let mut written = 0u64;
        for (n, (stamp, bytes)) in blocks.iter().enumerate() {
            assert_eq!(*stamp, after(base, written, rate), "{what}: block {n} is stamped where {written} frames at {rate} Hz put it");
            written += (bytes.len() / frame_bytes) as u64;
        }
    }

    /// **A seek starts the filter and the clock again**: after `reset` the output is a fresh converter's for the same
    /// input (nothing of the old position's tail is blended in), the first block is stamped at its own pts, and the
    /// stamps step by exactly the frames written over the output rate, in whole nanoseconds, however many blocks.
    #[test]
    fn a_seek_starts_the_filter_and_the_clock_again_and_stamps_step_by_the_frames_written() {
        // 192, 176.4 and 384 kHz run through the relaxed front and a FULL stage: a reset starts all of them again
        for (source_rate, rate) in [(96_000u32, 48_000u32), (88_200, 44_100), (192_000, 48_000), (176_400, 44_100), (384_000, 48_000)] {
            let shape = PcmOut { rate, bits: 32, channels: 2, source_rate };
            let block = (source_rate / 100) as usize; // 10 ms, a whole number of nanoseconds
            let input = noise(block * 12, 7);
            let mut conv = PcmConverter::resampled(shape);
            let first = run_blocks(&mut conv, &input, source_rate, block, 1_000_000_000);
            assert!(first.len() >= 11, "{source_rate}: a block that fits the filter writes");
            assert_eq!(first[0].0, 1_000_000_000, "{source_rate}: the first block is stamped at the anchor");
            assert_stamps_step_by_frames_written(&first, 1_000_000_000, rate, 8, "first run");
            conv.reset();
            let again = run_blocks(&mut conv, &input, source_rate, block, 60_000_000_000);
            let mut fresh = PcmConverter::resampled(shape);
            let want = run_blocks(&mut fresh, &input, source_rate, block, 60_000_000_000);
            assert_eq!(again, want, "{source_rate}: after a seek the output is a fresh converter's");
            assert_eq!(again[0].0, 60_000_000_000, "{source_rate}: the anchor restarts at the new position");
            assert_stamps_step_by_frames_written(&again, 60_000_000_000, rate, 8, "after the seek");
            let bytes = |v: &[(i64, Vec<u8>)]| v.iter().flat_map(|(_, b)| b.clone()).collect::<Vec<u8>>();
            assert_eq!(bytes(&first), bytes(&again), "{source_rate}: the old tail did not reach the new position");
            // a seek to where the clock already was (no gap to hide behind): the reset alone starts the filter and the anchor again
            let resume = after(60_000_000_000, (block * 12) as u64, source_rate);
            conv.reset();
            let contiguous = run_blocks(&mut conv, &input, source_rate, block, resume);
            let mut fresh = PcmConverter::resampled(shape);
            assert_eq!(contiguous, run_blocks(&mut fresh, &input, source_rate, block, resume), "{source_rate}: reset, not the gap check, starts it again");
            assert_eq!(contiguous[0].0, resume, "{source_rate}: and anchors at the new pts");
        }
    }

    /// **A jump in the content time re-anchors; jitter does not.** Matroska stamps in milliseconds, so a block that sits
    /// 5 ms from where the frames fed put it is the same run (its stamp still comes from the frames written); one that
    /// sits more than [`AU_GAP_TOLERANCE_NS`] away is a discontinuity: the clock re-anchors at its pts and the filter
    /// starts again.
    #[test]
    fn a_jump_past_the_gap_tolerance_re_anchors_and_millisecond_jitter_does_not() {
        let shape = PcmOut { rate: 48_000, bits: 32, channels: 2, source_rate: 96_000 };
        let mut conv = PcmConverter::resampled(shape);
        let data = noise(960, 3);
        let bytes = s32(&data);
        let block = |conv: &mut PcmConverter, pts: i64| {
            let mut out = Vec::new();
            let stamp = conv.convert(Some(pts), 96_000, SampleFormat::S32, false, 2, 0, 960, &[&bytes], &mut out);
            (stamp, out.len() / 8)
        };
        let (s0, n0) = block(&mut conv, 0);
        assert_eq!(s0, Some(0));
        let (s1, n1) = block(&mut conv, 10_000_000 + 5_000_000);
        assert_eq!(s1, Some(after(0, n0 as u64, 48_000)), "5 ms off the clock is jitter: still stamped by the frames written");
        let (s2, _) = block(&mut conv, 20_000_000 - 5_000_000);
        assert_eq!(s2, Some(after(0, (n0 + n1) as u64, 48_000)), "and 5 ms early is too");
        let (s3, n3) = block(&mut conv, 2_000_000_000);
        assert_eq!(s3, Some(2_000_000_000), "2 s past it: a discontinuity, re-anchored at the block's own pts");
        assert!(n3 < 480, "the filter started again: {n3} frames, its lookahead held back");
        let (s4, _) = block(&mut conv, 2_010_000_000);
        assert_eq!(s4, Some(after(2_000_000_000, n3 as u64, 48_000)), "and stepping from the new anchor");
        let (s5, _) = block(&mut conv, 2_010_000_000 + 10_000_000 + AU_GAP_TOLERANCE_NS + 1);
        assert_eq!(s5, Some(2_010_000_000 + 10_000_000 + AU_GAP_TOLERANCE_NS + 1), "one nanosecond past the tolerance is a gap");
    }

    /// The decimator holds back its lookahead; the lossy path's stamps used to be the packet's, a half filter (about a
    /// millisecond) early for the audio that follows. They are now the anchor plus the frames written: the first block of
    /// a contiguous stream is stamped exactly at the anchor, the second at the anchor plus the first's frame count.
    #[test]
    fn the_lossy_clock_stamps_from_the_anchor_and_the_frames_written() {
        let mut conv = PcmConverter::lossy();
        let block = flt(&vec![0.25; 960 * 2]);
        let mut written = 0u64;
        for n in 0..4 {
            let mut out = Vec::new();
            // the packets' own stamps are a millisecond early and late alternately, as Matroska's are
            let pts = after(123_456_789, n * 960, 96_000) + if n % 2 == 0 { -1_000_000 } else { 1_000_000 };
            let pts = if n == 0 { 123_456_789 } else { pts };
            let stamp = conv.convert(Some(pts), 96_000, SampleFormat::Flt, false, 2, 0, 960, &[&block], &mut out).expect("a block of 10 ms writes");
            assert_eq!(stamp, after(123_456_789, written, 48_000), "lossy block {n}");
            written += (out.len() / 4) as u64;
        }
        assert_eq!(conv.report().frames_out, written);
    }

    /// **Full scale saturates, it never wraps.** A +-1.0 square wave at 96 kHz comes out of the low-pass overshooting full
    /// scale at its edges: the S32 output stops at exactly `i32::MAX` / `i32::MIN` (no sign flip anywhere in a flat half),
    /// the report counts the clipped samples and a peak above 1.0; a half-scale one clips nothing.
    #[test]
    fn full_scale_saturates_to_the_i32_range_and_is_counted() {
        let shape = PcmOut { rate: 48_000, bits: 32, channels: 2, source_rate: 96_000 };
        let square = |level: i32| -> Vec<i32> {
            (0..960 * 20).flat_map(|i| { let v = if (i / 480) % 2 == 0 { level } else { level.wrapping_neg().max(i32::MIN + 1) }; [v, v] }).collect()
        };
        // +1.0 is not an i32, -1.0 is exactly i32::MIN
        let full: Vec<i32> = (0..960 * 20).flat_map(|i| { let v = if (i / 480) % 2 == 0 { i32::MAX } else { i32::MIN }; [v, v] }).collect();
        let mut conv = PcmConverter::resampled(shape);
        let got = run_blocks(&mut conv, &full, 96_000, 960, 0);
        let out: Vec<i32> = got.iter().flat_map(|(_, b)| s32_le(b)).collect();
        let left: Vec<i32> = out.iter().step_by(2).copied().collect();
        assert_eq!((left.iter().max(), left.iter().min()), (Some(&i32::MAX), Some(&i32::MIN)), "saturated at the i32 limits");
        let report = conv.report();
        assert!(report.clipped > 0 && report.peak > 1.0, "{report:?}: the overshoot at the edges is counted");
        assert_eq!(report.frames_out as usize, left.len());
        // the same stream through the resampler alone, saturated by the definition: the S32 bytes are exactly that, so the
        // overshoot is clamped where a wrapped one would have flipped its sign
        let as_f64: Vec<[f64; 2]> = full.chunks(2).map(|c| [f64::from(c[0]) / 2_147_483_648.0, f64::from(c[1]) / 2_147_483_648.0]).collect();
        let mut reference = Vec::new();
        Resampler::new(96_000, 48_000).run(&as_f64, &mut reference);
        let scaled: Vec<f64> = reference.iter().flatten().map(|v| (v * 2_147_483_648.0).round()).collect();
        let beyond = scaled.iter().filter(|&&v| v > 2_147_483_647.0 || v < -2_147_483_648.0).count() as u64;
        assert!(beyond > 0, "the overshoot reaches past full scale in the reference too");
        assert_eq!(report.clipped, beyond, "every sample past the i32 range is counted once");
        let want: Vec<i32> = scaled.iter().map(|v| v.clamp(-2_147_483_648.0, 2_147_483_647.0) as i32).collect();
        assert_eq!(out, want, "saturated, never wrapped");
        // and the middle of every flat half keeps its sign (a half is 240 frames at 48 kHz, its edges ring for 41 either side)
        let mut checked = 0;
        for half in 1..left.len() / 240 - 1 {
            let slice = &left[half * 240 + 60..half * 240 + 180];
            let positive = slice[0] > 0;
            assert!(slice.iter().all(|&v| (v > 0) == positive), "half {half}: no sign flip in a flat half");
            checked += 1;
        }
        assert!(checked >= 10);
        // half scale: no clipping, nothing near full scale
        let mut conv = PcmConverter::resampled(shape);
        run_blocks(&mut conv, &square(i32::MAX / 2), 96_000, 960, 0);
        let report = conv.report();
        assert_eq!(report.clipped, 0, "{report:?}");
        assert!(report.peak > 0.5 && report.peak < 0.6, "{report:?}: the overshoot of a half-scale square wave is under 10%");
    }

    /// At a table rate the bit-exact path stays: the declared shape asks for no converter at all, so the decoder's
    /// bytes reach the lane unchanged (`interleave_into`, with the tests above and `ff_pcm_decode_tests`).
    #[test]
    fn a_shape_at_the_declared_rate_needs_no_converter() {
        for out in [PcmOut::exact(48_000, 16, 2), PcmOut::exact(44_100, 32, 1), PcmOut::exact(8_000, 16, 1), STEREO_48K] {
            assert!(!out.resamples(), "{out:?}");
        }
        for (rate, source_rate) in [(48_000, 96_000), (48_000, 192_000), (44_100, 88_200), (44_100, 705_600), (48_000, i32::MAX as u32)] {
            assert!(PcmOut { rate, bits: 32, channels: 2, source_rate }.resamples(), "{source_rate} to {rate}");
        }
        assert_eq!(PcmOut::exact(44_100, 32, 1), PcmOut { rate: 44_100, bits: 32, channels: 1, source_rate: 44_100 });
    }

    /// **A 16-bit source through the resampling shape is S32 at scale 2^31**: a DC of 0x4000 (half scale on the 16-bit grid) comes out
    /// at 0x40000000 give or take a least significant bit, not as a 16-bit value, and a mono stream keeps its one channel, equal to the
    /// left channel of the stereo run (the stereo kernel's other channel carries a copy that is not written).
    #[test]
    fn a_16_bit_source_resamples_to_s32_at_scale_2_pow_31_and_mono_keeps_one_channel() {
        let left = vec![0x4000i16; 4000];
        let stereo: Vec<i16> = left.iter().flat_map(|&l| [l, 0x1000]).collect();
        let run = |channels: usize, data: &[i16]| {
            let mut conv = PcmConverter::resampled(PcmOut { rate: 48_000, bits: 32, channels: channels as u32, source_rate: 96_000 });
            let bytes = s16(data);
            let mut out = Vec::new();
            conv.convert(Some(0), 96_000, SampleFormat::S16, false, channels, 0, data.len() / channels, &[&bytes], &mut out);
            s32_le(&out)
        };
        let two = run(2, &stereo);
        let mono = run(1, &left);
        assert!(two.len() > 1_000 && two.len() % 2 == 0);
        for pair in two[200..two.len() - 200].chunks(2) {
            assert!((i64::from(pair[0]) - 0x4000_0000).abs() <= 1, "left: {:#x}", pair[0]);
            assert!((i64::from(pair[1]) - 0x1000_0000).abs() <= 1, "right: {:#x}", pair[1]);
        }
        let stereo_left: Vec<i32> = two.iter().step_by(2).copied().collect();
        assert_eq!(mono, stereo_left, "mono is the stereo run's left channel, one sample a frame");
        // planar input reads the same
        let mut conv = PcmConverter::resampled(PcmOut { rate: 48_000, bits: 32, channels: 2, source_rate: 96_000 });
        let (l, r) = (s16(&vec![0x4000i16; 4000]), s16(&vec![0x1000i16; 4000]));
        let mut planar = Vec::new();
        conv.convert(Some(0), 96_000, SampleFormat::S16, true, 2, 0, 4000, &[&l, &r], &mut planar);
        assert_eq!(s32_le(&planar), two, "planar and packed are the same samples");
    }

    #[test]
    fn only_the_decoders_integer_formats_are_accepted() {
        assert_eq!(sample_width(AV_SAMPLE_FMT_S16), Some(2));
        assert_eq!(sample_width(AV_SAMPLE_FMT_S32P), Some(4));
        assert_eq!(sample_width(3), None); // FLT
    }
}
