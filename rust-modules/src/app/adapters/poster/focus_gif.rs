//! The bounded animated focus-art decoder (GIF and WebP) and per-focus cache behind folder cards.
//!
//! The poster workers own all decoding (never the frame thread). A focused folder card asks the
//! poster source for its focus-art metadata once; a worker fetches and decodes the GIF or WebP
//! under explicit caps into [`GifData`], and the card then requests only the frame visible now
//! (plus the next one to warm it). Losing focus releases the entry and the source frees its frame
//! textures.
//!
//! Caps are deliberately conservative for the 32-bit TV: dimensions, frame count, total RGBA
//! bytes and total duration are all bounded, and any over-limit animation is refused whole (the
//! card keeps its static cover). The caps are classified in `ci/list-caps.ini`.

use std::collections::HashMap;
use std::io::Cursor;
use std::os::raw::c_int;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use plx_ui::tex::{FocusGifInfo, FocusGifState};

/// Largest focus-art canvas edge the decoder accepts, in pixels. A larger image is refused
/// before any frame buffer is allocated.
pub const MAX_GIF_DIM: u32 = 1024;
/// Most frames one focus animation may contain. The community packs ship animated WebP loops up
/// to ~156 frames; longer loops are refused whole.
pub const MAX_GIF_FRAMES: usize = 180;
/// Most decoded RGBA bytes one focus animation may hold across all its frames. A long animated
/// WebP is stored downscaled to fit this budget rather than refused when its canvas fits the cap.
pub const MAX_GIF_RGBA_BYTES: usize = 16 * 1024 * 1024;
/// Longest total loop duration one focus animation may have, in milliseconds.
pub const MAX_GIF_DURATION_MS: u32 = 30_000;

/// The marker appended to a GIF source path's query inside a built request. The shim photo route
/// strips the query when resolving the art target, so it is invisible on the wire.
const MARKER: &str = "&plxgif=";

#[derive(Debug)]
pub struct GifData {
    pub width: u32,
    pub height: u32,
    pub frames: Vec<Box<[u8]>>,
    pub delays_ms: Vec<u16>,
    pub total_ms: u32,
}

impl GifData {
    pub fn info(&self) -> FocusGifInfo {
        FocusGifInfo {
            frames: self.frames.len() as u32,
            decoded: self.frames.len() as u32,
            total_ms: self.total_ms,
            delays_ms: self.delays_ms.clone(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GifKey {
    Meta,
    Frame(u32),
}

#[derive(Clone)]
enum Entry {
    Pending,
    Ready(Arc<GifData>),
    /// An animated WebP whose frames are still being decoded on the poster worker. The UI can
    /// start playing as soon as the first frame lands instead of waiting for the whole loop.
    Streaming(Arc<StreamingGif>),
    Failed,
}

/// One animated focus WebP being decoded frame by frame. Delays and total duration come from the
/// RIFF `ANMF` headers up front, so the UI knows the real cadence before the frames exist; the
/// frames vector grows sequentially as the decoder yields them.
#[derive(Debug)]
pub struct StreamingGif {
    width: u32,
    height: u32,
    delays_ms: Vec<u16>,
    total_ms: u32,
    frames: Mutex<Vec<Box<[u8]>>>,
    done: AtomicBool,
}

impl StreamingGif {
    fn info(&self) -> FocusGifInfo {
        FocusGifInfo {
            frames: self.delays_ms.len() as u32,
            decoded: self.frames.lock().unwrap_or_else(|e| e.into_inner()).len() as u32,
            total_ms: self.total_ms,
            delays_ms: self.delays_ms.clone(),
        }
    }
}

/// Result of asking for one frame of a focus animation.
pub enum FrameOutcome {
    Ready((c_int, c_int, Box<[u8]>)),
    /// The animation is streaming and has not decoded this frame yet.
    Pending,
    /// No frame exists for this key/frame (failed, released, or out of range).
    Missing,
}

/// What the worker's metadata decode produced.
pub enum DecodeOutcome {
    /// A complete animation ready to cache (GIF or static WebP).
    Complete(GifData),
    /// An animated WebP streamed into the cache frame by frame; its entry already owns the state.
    Streaming,
    /// The card lost focus before decoding started or while streaming; nothing was published.
    Cancelled,
}

static CACHE: Mutex<Option<HashMap<(u16, String), Entry>>> = Mutex::new(None);
/// The frame indices whose slots are kept alive for each active focus GIF. Two is the whole
/// window: the frame on screen and the one being prepared. Older frames are released as the
/// animation advances so a long GIF never holds one poster slot (and texture) per frame.
static WINDOWS: Mutex<Option<HashMap<(u16, String), Vec<u32>>>> = Mutex::new(None);
const GIF_FRAME_WINDOW: usize = 2;

fn with_cache<T>(f: impl FnOnce(&mut HashMap<(u16, String), Entry>) -> T) -> T {
    let mut guard = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    f(guard.get_or_insert_with(HashMap::new))
}

fn with_windows<T>(f: impl FnOnce(&mut HashMap<(u16, String), Vec<u32>>) -> T) -> T {
    let mut guard = WINDOWS.lock().unwrap_or_else(|e| e.into_inner());
    f(guard.get_or_insert_with(HashMap::new))
}

/// Percent-decode the `url` query value of a built poster request.
fn pct_decode(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = |c: u8| match c {
                b'0'..=b'9' => Some(c - b'0'),
                b'a'..=b'f' => Some(c - b'a' + 10),
                b'A'..=b'F' => Some(c - b'A' + 10),
                _ => None,
            };
            if let (Some(h), Some(l)) = (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                out.push(h * 16 + l);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Split a built request key into its GIF source path and the worker marker, when it is one of
/// our focus-GIF requests. The marker lives inside the encoded `url=` value.
pub fn parse_key(key: &str) -> Option<(String, GifKey)> {
    let (_path, query) = key.split_once('?')?;
    let encoded_url = query.split('&').find_map(|kv| kv.strip_prefix("url="))?;
    let decoded = pct_decode(encoded_url);
    let (base, marker) = decoded.split_once(MARKER)?;
    let key = match marker {
        "meta" => GifKey::Meta,
        digits => GifKey::Frame(digits.parse::<u32>().ok()?),
    };
    Some((base.to_string(), key))
}

/// Append the worker marker to a GIF source path.
pub fn marked_path(path: &str, key: GifKey) -> String {
    match key {
        GifKey::Meta => format!("{path}{MARKER}meta"),
        GifKey::Frame(n) => format!("{path}{MARKER}{n}"),
    }
}

/// Decode an animated focus image (GIF or WebP) under the caps, off the frame thread.
pub fn decode(bytes: &[u8]) -> Result<GifData, &'static str> {
    if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        decode_gif(bytes)
    } else if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        decode_webp(bytes)
    } else {
        Err("not a GIF or WebP")
    }
}

/// Decode a GIF under the caps.
fn decode_gif(bytes: &[u8]) -> Result<GifData, &'static str> {
    if bytes.len() < 13 {
        return Err("not a GIF");
    }
    let width = u32::from(u16::from_le_bytes([bytes[6], bytes[7]]));
    let height = u32::from(u16::from_le_bytes([bytes[8], bytes[9]]));
    if width == 0 || height == 0 {
        return Err("empty GIF dimensions");
    }
    if width > MAX_GIF_DIM || height > MAX_GIF_DIM {
        return Err("GIF dimensions over cap");
    }
    use image::AnimationDecoder;
    use image::codecs::gif::GifDecoder;
    let decoder = GifDecoder::new(Cursor::new(bytes)).map_err(|_| "GIF header rejected")?;
    // Attach the same dimension/alloc guard the static decoder uses.
    let mut decoder = decoder;
    {
        use image::ImageDecoder;
        let mut limits = image::Limits::default();
        limits.max_image_width = Some(MAX_GIF_DIM);
        limits.max_image_height = Some(MAX_GIF_DIM);
        limits.max_alloc = Some(MAX_GIF_RGBA_BYTES as u64);
        decoder.set_limits(limits).map_err(|_| "GIF limits rejected")?;
    }
    let mut frames: Vec<Box<[u8]>> = Vec::new();
    let mut delays_ms: Vec<u16> = Vec::new();
    let mut total_ms: u32 = 0;
    let mut total_bytes: usize = 0;
    for frame in decoder.into_frames() {
        let frame = frame.map_err(|_| "GIF frame decode failed")?;
        if frames.len() >= MAX_GIF_FRAMES {
            return Err("GIF frame count over cap");
        }
        let (num, den) = frame.delay().numer_denom_ms();
        let ms = if den == 0 { 100 } else { (u64::from(num) / u64::from(den)) as u32 };
        let delay = if ms == 0 { 100 } else { ms.min(60_000) } as u16;
        total_ms = total_ms.saturating_add(u32::from(delay));
        if total_ms > MAX_GIF_DURATION_MS {
            return Err("GIF duration over cap");
        }
        let image = frame.into_buffer();
        if image.width() != width || image.height() != height {
            return Err("GIF frame dimensions changed");
        }
        let rgba = image.into_raw().into_boxed_slice();
        total_bytes = total_bytes.saturating_add(rgba.len());
        if total_bytes > MAX_GIF_RGBA_BYTES {
            return Err("GIF decoded bytes over cap");
        }
        frames.push(rgba);
        delays_ms.push(delay);
    }
    if frames.is_empty() {
        return Err("GIF has no frames");
    }
    Ok(GifData { width, height, frames, delays_ms, total_ms })
}

/// Read a WebP file's per-frame millisecond delays directly from the RIFF `ANMF` headers, before
/// decoding any frame. This lets a long loop choose its stored resolution up front and tells the
/// UI the real cadence before the first frame has finished decoding. Returns `None` for a malformed
/// container; the decoder validates the actual frame data.
fn webp_animation_delays(bytes: &[u8]) -> Option<Vec<u16>> {
    if bytes.len() < 12 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WEBP" {
        return None;
    }
    let riff_size = u32::from_le_bytes(bytes[4..8].try_into().ok()?) as usize;
    let end = 8usize.checked_add(riff_size)?.min(bytes.len());
    let mut pos = 12usize;
    let mut delays = Vec::new();
    while pos.checked_add(8)? <= end {
        let chunk = &bytes[pos..pos + 4];
        let size = u32::from_le_bytes(bytes[pos + 4..pos + 8].try_into().ok()?) as usize;
        let data = pos + 8;
        let data_end = data.checked_add(size)?;
        if data_end > end {
            return None;
        }
        if chunk == b"ANMF" {
            if size < 16 {
                return None;
            }
            let duration = u32::from_le_bytes([
                bytes[data + 12],
                bytes[data + 13],
                bytes[data + 14],
                0,
            ]);
            let delay = if duration == 0 { 100 } else { duration.min(60_000) as u16 };
            delays.push(delay);
        }
        pos = data_end + (size & 1);
    }
    Some(delays)
}

/// Stored frame size for one focus animation: never larger than the biggest folder-card art box
/// (420x236 landscape, 250x375 poster, 300x300 square), and for long loops small enough that every
/// frame together fits [`MAX_GIF_RGBA_BYTES`]. The card then upscales/crops from this bounded
/// canvas on the GPU, so a 90- or 156-frame community WebP stays inside the same memory budget.
fn focus_frame_dims(width: u32, height: u32, frame_count: usize) -> (u32, u32) {
    if width == 0 || height == 0 {
        return (0, 0);
    }
    let max_w = plx_ui::widgets::STILL_RES.0 as u32;
    let max_h = plx_ui::widgets::POSTER_RES.1 as u32;
    let mut scale = (max_w as f64 / width as f64)
        .min(max_h as f64 / height as f64)
        .min(1.0);
    if frame_count > 0 {
        let budget_px = (MAX_GIF_RGBA_BYTES / 4 / frame_count.max(1)) as f64;
        let area = f64::from(width) * f64::from(height);
        if area * scale * scale > budget_px {
            scale = (budget_px / area).sqrt();
        }
    }
    let store_w = ((width as f64 * scale).floor() as u32).clamp(1, width);
    let store_h = ((height as f64 * scale).floor() as u32).clamp(1, height);
    (store_w, store_h)
}

/// Decode a WebP focus image under the same caps as GIF. Animated WebP yields every frame (stored
/// downscaled when needed to fit the RGBA budget); static WebP is accepted as a one-frame
/// animation so a static focus asset still shows its focused artwork.
fn decode_webp(bytes: &[u8]) -> Result<GifData, &'static str> {
    use image::AnimationDecoder;
    use image::codecs::webp::WebPDecoder;
    use image::ImageDecoder;

    let decoder = WebPDecoder::new(Cursor::new(bytes)).map_err(|_| "WebP header rejected")?;
    let (width, height) = decoder.dimensions();
    if width == 0 || height == 0 {
        return Err("empty WebP dimensions");
    }
    if width > MAX_GIF_DIM || height > MAX_GIF_DIM {
        return Err("WebP dimensions over cap");
    }
    if !decoder.has_animation() {
        let color = decoder.color_type();
        let total = decoder.total_bytes();
        if total > MAX_GIF_RGBA_BYTES as u64 {
            return Err("WebP decoded bytes over cap");
        }
        let mut buf = vec![0u8; usize::try_from(total).map_err(|_| "WebP decoded bytes over cap")?];
        decoder.read_image(&mut buf).map_err(|_| "WebP frame decode failed")?;
        let image = match color {
            image::ColorType::Rgba8 => image::RgbaImage::from_raw(width, height, buf)
                .ok_or("WebP frame decode failed")?,
            image::ColorType::Rgb8 => {
                let mut rgba = Vec::with_capacity(buf.len() / 3 * 4);
                for pixel in buf.chunks_exact(3) {
                    rgba.extend_from_slice(pixel);
                    rgba.push(255);
                }
                image::RgbaImage::from_raw(width, height, rgba)
                    .ok_or("WebP frame decode failed")?
            }
            _ => return Err("WebP color type unsupported"),
        };
        let (store_w, store_h) = focus_frame_dims(width, height, 1);
        let image = if store_w != width || store_h != height {
            image::imageops::resize(
                &image,
                store_w,
                store_h,
                image::imageops::FilterType::Triangle,
            )
        } else {
            image
        };
        let rgba = image.into_raw().into_boxed_slice();
        if rgba.len() > MAX_GIF_RGBA_BYTES {
            return Err("WebP decoded bytes over cap");
        }
        return Ok(GifData {
            width: store_w,
            height: store_h,
            frames: vec![rgba],
            delays_ms: vec![100],
            total_ms: 100,
        });
    }
    let delays_ms = webp_animation_delays(bytes).ok_or("WebP header rejected")?;
    let frame_count = delays_ms.len();
    if frame_count == 0 {
        return Err("WebP has no frames");
    }
    if frame_count > MAX_GIF_FRAMES {
        return Err("WebP frame count over cap");
    }
    let total_ms = delays_ms.iter().fold(0u32, |sum, d| sum.saturating_add(u32::from(*d)));
    if total_ms > MAX_GIF_DURATION_MS {
        return Err("WebP duration over cap");
    }
    let (store_w, store_h) = focus_frame_dims(width, height, frame_count);

    let mut frames: Vec<Box<[u8]>> = Vec::new();
    let mut total_bytes: usize = 0;
    for frame in decoder.into_frames() {
        let frame = frame.map_err(|_| "WebP frame decode failed")?;
        if frames.len() >= MAX_GIF_FRAMES {
            return Err("WebP frame count over cap");
        }
        let image = frame.into_buffer();
        if image.width() != width || image.height() != height {
            return Err("WebP frame dimensions changed");
        }
        let image = if store_w != width || store_h != height {
            image::imageops::resize(
                &image,
                store_w,
                store_h,
                image::imageops::FilterType::Triangle,
            )
        } else {
            image
        };
        let rgba = image.into_raw().into_boxed_slice();
        total_bytes = total_bytes.saturating_add(rgba.len());
        if total_bytes > MAX_GIF_RGBA_BYTES {
            return Err("WebP decoded bytes over cap");
        }
        frames.push(rgba);
    }
    if frames.len() != frame_count {
        return Err("WebP frame count changed");
    }
    Ok(GifData { width: store_w, height: store_h, frames, delays_ms, total_ms })
}

/// Decode a focus asset for the poster worker. GIF and static WebP decode whole and return
/// [`DecodeOutcome::Complete`]; an animated WebP registers a [`StreamingGif`] immediately and then
/// fills its frames one by one, waking the UI after each, so the animation starts on the first
/// decoded frame instead of after the whole loop. While streaming it also checks after each frame
/// whether the card still owns this key, so moving focus cancels a long decode promptly.
pub fn decode_for_worker(srv: u16, path: &str, bytes: &[u8]) -> Result<DecodeOutcome, &'static str> {
    let is_webp_anim = bytes.len() >= 12
        && &bytes[0..4] == b"RIFF"
        && &bytes[8..12] == b"WEBP"
        && image::codecs::webp::WebPDecoder::new(Cursor::new(bytes))
            .map(|d| d.has_animation())
            .unwrap_or(false);
    if !is_webp_anim {
        return decode(bytes).map(DecodeOutcome::Complete);
    }
    use image::AnimationDecoder;
    use image::codecs::webp::WebPDecoder;
    use image::ImageDecoder;

    let decoder = WebPDecoder::new(Cursor::new(bytes)).map_err(|_| "WebP header rejected")?;
    let (width, height) = decoder.dimensions();
    if width == 0 || height == 0 {
        return Err("empty WebP dimensions");
    }
    if width > MAX_GIF_DIM || height > MAX_GIF_DIM {
        return Err("WebP dimensions over cap");
    }
    let delays_ms = webp_animation_delays(bytes).ok_or("WebP header rejected")?;
    let frame_count = delays_ms.len();
    if frame_count == 0 {
        return Err("WebP has no frames");
    }
    if frame_count > MAX_GIF_FRAMES {
        return Err("WebP frame count over cap");
    }
    let total_ms = delays_ms.iter().fold(0u32, |sum, d| sum.saturating_add(u32::from(*d)));
    if total_ms > MAX_GIF_DURATION_MS {
        return Err("WebP duration over cap");
    }
    let (store_w, store_h) = focus_frame_dims(width, height, frame_count);
    let Some(stream) = begin_streaming(srv, path, store_w, store_h, delays_ms, total_ms) else {
        return Ok(DecodeOutcome::Cancelled);
    };
    let mut iter = decoder.into_frames();
    let mut count = 0usize;
    loop {
        if !stream_is_current(srv, path, &stream) {
            return Ok(DecodeOutcome::Cancelled);
        }
        let Some(frame) = iter.next() else { break };
        let frame = match frame {
            Ok(frame) => frame,
            Err(_) => {
                fail_streaming(srv, path, &stream);
                return Ok(DecodeOutcome::Streaming);
            }
        };
        if count >= MAX_GIF_FRAMES {
            fail_streaming(srv, path, &stream);
            return Ok(DecodeOutcome::Streaming);
        }
        let image = frame.into_buffer();
        if image.width() != width || image.height() != height {
            fail_streaming(srv, path, &stream);
            return Ok(DecodeOutcome::Streaming);
        }
        let image = if store_w != width || store_h != height {
            image::imageops::resize(
                &image,
                store_w,
                store_h,
                image::imageops::FilterType::Triangle,
            )
        } else {
            image
        };
        let rgba = image.into_raw().into_boxed_slice();
        if !push_streamed_frame(srv, path, &stream, rgba) {
            return Ok(DecodeOutcome::Cancelled);
        }
        count += 1;
        plx_machine::present::wake_from_worker();
    }
    if count != frame_count {
        fail_streaming(srv, path, &stream);
        return Ok(DecodeOutcome::Streaming);
    }
    finish_streaming(srv, path, &stream);
    Ok(DecodeOutcome::Streaming)
}

/// The UI-facing state of one GIF source.
pub fn state(srv: u16, path: &str) -> FocusGifState {
    let entry = with_cache(|c| c.get(&(srv, path.to_string())).cloned());
    match entry {
        None => FocusGifState::Failed,
        Some(Entry::Pending) => FocusGifState::Pending,
        Some(Entry::Ready(data)) => FocusGifState::Playing(data.info()),
        Some(Entry::Streaming(stream)) => FocusGifState::Playing(stream.info()),
        Some(Entry::Failed) => FocusGifState::Failed,
    }
}

/// Ensure a pending entry exists. Returns `true` when this call created it (so the caller should
/// queue the metadata fetch); returns any other GIF entries evicted to keep one focus active.
pub fn begin(srv: u16, path: &str) -> (bool, Vec<(u16, String)>) {
    let key = (srv, path.to_string());
    let result = with_cache(|c| {
        if c.contains_key(&key) {
            return (false, Vec::new());
        }
        let evicted: Vec<(u16, String)> = std::mem::take(c).into_keys().collect();
        c.insert(key.clone(), Entry::Pending);
        (true, evicted)
    });
    if result.0 {
        with_windows(|w| w.clear());
    }
    result
}

/// Complete the metadata fetch only if this key is still the active pending entry. A worker that
/// finishes after focus moved (or after blur released the entry) must never resurrect a stale
/// decoded animation: a stale `Ready` would hold up to [`MAX_GIF_RGBA_BYTES`] until the next
/// eviction, and a stale `Failed` would block that card's next focus from ever beginning a decode.
pub fn finish_ready(srv: u16, path: &str, data: GifData) {
    let key = (srv, path.to_string());
    with_cache(|c| {
        if matches!(c.get(&key), Some(Entry::Pending)) {
            c.insert(key, Entry::Ready(Arc::new(data)));
        }
    });
}

pub fn finish_failed(srv: u16, path: &str) {
    let key = (srv, path.to_string());
    with_cache(|c| {
        if matches!(c.get(&key), Some(Entry::Pending)) {
            c.insert(key, Entry::Failed);
        }
    });
}

/// Turn an active Pending entry into a streaming animation with its frame timings already known.
fn begin_streaming(
    srv: u16,
    path: &str,
    width: u32,
    height: u32,
    delays_ms: Vec<u16>,
    total_ms: u32,
) -> Option<Arc<StreamingGif>> {
    let key = (srv, path.to_string());
    with_cache(|c| {
        if !matches!(c.get(&key), Some(Entry::Pending)) {
            return None;
        }
        let stream = Arc::new(StreamingGif {
            width,
            height,
            delays_ms,
            total_ms,
            frames: Mutex::new(Vec::new()),
            done: AtomicBool::new(false),
        });
        c.insert(key, Entry::Streaming(Arc::clone(&stream)));
        Some(stream)
    })
}

fn stream_is_current(srv: u16, path: &str, stream: &Arc<StreamingGif>) -> bool {
    with_cache(|c| {
        matches!(c.get(&(srv, path.to_string())), Some(Entry::Streaming(current)) if Arc::ptr_eq(current, stream))
    })
}

fn push_streamed_frame(srv: u16, path: &str, stream: &Arc<StreamingGif>, frame: Box<[u8]>) -> bool {
    if !stream_is_current(srv, path, stream) {
        return false;
    }
    stream.frames.lock().unwrap_or_else(|e| e.into_inner()).push(frame);
    true
}

fn finish_streaming(srv: u16, path: &str, stream: &Arc<StreamingGif>) {
    stream.done.store(true, Ordering::Release);
    let _ = stream_is_current(srv, path, stream);
}

fn fail_streaming(srv: u16, path: &str, stream: &Arc<StreamingGif>) {
    stream.done.store(true, Ordering::Release);
    let key = (srv, path.to_string());
    with_cache(|c| {
        if matches!(c.get(&key), Some(Entry::Streaming(current)) if Arc::ptr_eq(current, stream)) {
            c.insert(key, Entry::Failed);
        }
    });
}

pub fn is_pending(srv: u16, path: &str) -> bool {
    with_cache(|c| matches!(c.get(&(srv, path.to_string())), Some(Entry::Pending)))
}

pub fn remove(srv: u16, path: &str) -> bool {
    let key = (srv, path.to_string());
    with_windows(|w| w.remove(&key));
    with_cache(|c| c.remove(&key).is_some())
}

/// Advance one GIF's frame window to include `frame`, returning the frame indices that just fell
/// out of the two-frame window and whose slots/textures the caller must release.
pub fn frame_window_step(srv: u16, path: &str, frame: u32) -> Vec<u32> {
    with_windows(|w| {
        let window = w.entry((srv, path.to_string())).or_default();
        if window.contains(&frame) {
            return Vec::new();
        }
        let mut dropped = Vec::new();
        while window.len() >= GIF_FRAME_WINDOW {
            dropped.push(window.remove(0));
        }
        window.push(frame);
        dropped
    })
}

/// One frame of a ready GIF, downscaled to cover the requested card box without allocating a
/// second copy of the full-resolution frame beyond the resize.
pub fn frame_for_box(
    srv: u16,
    path: &str,
    index: u32,
    box_w: c_int,
    box_h: c_int,
) -> FrameOutcome {
    enum Source {
        Ready(Arc<GifData>),
        Streaming(Arc<StreamingGif>),
        Missing,
    }
    let source = with_cache(|c| match c.get(&(srv, path.to_string())) {
        Some(Entry::Ready(data)) => Source::Ready(Arc::clone(data)),
        Some(Entry::Streaming(stream)) => Source::Streaming(Arc::clone(stream)),
        _ => Source::Missing,
    });
    let (width, height, frame) = match source {
        Source::Ready(data) => {
            let Some(src) = data.frames.get(index as usize) else { return FrameOutcome::Missing };
            (data.width, data.height, src.clone())
        }
        Source::Streaming(stream) => {
            let frames = stream.frames.lock().unwrap_or_else(|e| e.into_inner());
            let Some(src) = frames.get(index as usize) else {
                drop(frames);
                return if stream.done.load(Ordering::Acquire) {
                    FrameOutcome::Missing
                } else {
                    FrameOutcome::Pending
                };
            };
            (stream.width, stream.height, src.clone())
        }
        Source::Missing => return FrameOutcome::Missing,
    };
    let (w, h) = (width as c_int, height as c_int);
    if w <= 0 || h <= 0 || box_w <= 0 || box_h <= 0 {
        return FrameOutcome::Missing;
    }
    let scale = (box_w as f32 / w as f32)
        .max(box_h as f32 / h as f32)
        .min(1.0);
    if scale >= 0.999 {
        return FrameOutcome::Ready((w, h, frame));
    }
    let dw = ((w as f32 * scale).round() as c_int).max(1);
    let dh = ((h as f32 * scale).round() as c_int).max(1);
    if let Some(img) = image::RgbaImage::from_raw(width, height, frame.to_vec()) {
        let resized = image::imageops::resize(&img, dw as u32, dh as u32, image::imageops::FilterType::Triangle);
        return FrameOutcome::Ready((dw, dh, resized.into_raw().into_boxed_slice()));
    }
    FrameOutcome::Ready((w, h, frame))
}

/// Forget every entry (unit tests).
#[cfg(test)]
pub fn reset_for_test() {
    with_cache(|c| c.clear());
    with_windows(|w| w.clear());
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tiny_gif(frames: usize, delay_cs: u8) -> Vec<u8> {
        // A 1x1 GIF89a built by hand: global color table, NETSCAPE loop, N frames.
        let mut out = Vec::new();
        out.extend_from_slice(b"GIF89a");
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.push(0x80); // global color table follows
        out.push(0);
        out.push(0);
        out.extend_from_slice(&[0, 0, 0, 255, 255, 255]);
        out.extend_from_slice(&[0x21, 0xFF, 0x0B]);
        out.extend_from_slice(b"NETSCAPE2.0");
        out.extend_from_slice(&[0x03, 0x01, 0x00, 0x00, 0x00]);
        for i in 0..frames {
            out.extend_from_slice(&[0x21, 0xF9, 0x04, 0x00]);
            out.extend_from_slice(&u16::from(delay_cs).to_le_bytes());
            out.push(0x00);
            out.push(0x00);
            out.push(0x2C);
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&1u16.to_le_bytes());
            out.extend_from_slice(&1u16.to_le_bytes());
            out.push(0x00);
            out.push(0x02);
            out.push(0x02);
            out.push(0x44);
            out.push(0x01);
            out.push(0x00);
            let _ = i;
        }
        out.push(0x3B);
        out
    }

    // A 4x4, two-frame lossless animated WebP (red then blue, 120 ms each), generated with
    // libwebp through ffmpeg's libwebp_anim encoder for this decoder test.
    const TINY_ANIMATED_WEBP: &[u8] = &[
        0x52, 0x49, 0x46, 0x46, 0x84, 0x00, 0x00, 0x00, 0x57, 0x45, 0x42, 0x50, 0x56, 0x50,
        0x38, 0x58, 0x0a, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00, 0x03, 0x00, 0x00, 0x03,
        0x00, 0x00, 0x41, 0x4e, 0x49, 0x4d, 0x06, 0x00, 0x00, 0x00, 0xff, 0xff, 0xff, 0xff,
        0x00, 0x00, 0x41, 0x4e, 0x4d, 0x46, 0x28, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x03, 0x00, 0x00, 0x03, 0x00, 0x00, 0x78, 0x00, 0x00, 0x02, 0x56, 0x50,
        0x38, 0x4c, 0x0f, 0x00, 0x00, 0x00, 0x2f, 0x03, 0xc0, 0x00, 0x00, 0x07, 0x10, 0xfd,
        0x8f, 0xfe, 0x07, 0x22, 0xa2, 0xff, 0x01, 0x00, 0x41, 0x4e, 0x4d, 0x46, 0x28, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x03, 0x00, 0x00, 0x03, 0x00, 0x00,
        0x78, 0x00, 0x00, 0x00, 0x56, 0x50, 0x38, 0x4c, 0x0f, 0x00, 0x00, 0x00, 0x2f, 0x03,
        0xc0, 0x00, 0x00, 0x07, 0x10, 0xd1, 0xff, 0xfe, 0x07, 0x22, 0xa2, 0xff, 0x01, 0x00,
    ];

    // A 500x300, two-frame lossless animated WebP (red then blue, 120 ms each), for the adaptive
    // stored-resolution path. Solid colour frames keep this fixture tiny while its canvas is wider
    // than any folder-card box.
    const LARGE_ANIMATED_WEBP: &[u8] = &[
        0x52, 0x49, 0x46, 0x46, 0x9c, 0x00, 0x00, 0x00, 0x57, 0x45, 0x42, 0x50, 0x56, 0x50,
        0x38, 0x58, 0x0a, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00, 0xf3, 0x01, 0x00, 0x2b,
        0x01, 0x00, 0x41, 0x4e, 0x49, 0x4d, 0x06, 0x00, 0x00, 0x00, 0xff, 0xff, 0xff, 0xff,
        0x00, 0x00, 0x41, 0x4e, 0x4d, 0x46, 0x34, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0xf3, 0x01, 0x00, 0x2b, 0x01, 0x00, 0x78, 0x00, 0x00, 0x02, 0x56, 0x50,
        0x38, 0x4c, 0x1c, 0x00, 0x00, 0x00, 0x2f, 0xf3, 0xc1, 0x4a, 0x00, 0x07, 0x10, 0xfd,
        0x8f, 0xfe, 0x07, 0x04, 0x24, 0x49, 0xff, 0xff, 0x93, 0x11, 0xfd, 0xcf, 0xf8, 0xcf,
        0x7f, 0xfe, 0xf3, 0x7f, 0xeb, 0x00, 0x41, 0x4e, 0x4d, 0x46, 0x34, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xf3, 0x01, 0x00, 0x2b, 0x01, 0x00, 0x78, 0x00,
        0x00, 0x00, 0x56, 0x50, 0x38, 0x4c, 0x1c, 0x00, 0x00, 0x00, 0x2f, 0xf3, 0xc1, 0x4a,
        0x00, 0x07, 0x10, 0xd1, 0xff, 0xfe, 0x07, 0x04, 0x24, 0x49, 0xff, 0xff, 0x93, 0x11,
        0xfd, 0xcf, 0xf8, 0xcf, 0x7f, 0xfe, 0xf3, 0x7f, 0xeb, 0x00,
    ];

    fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
        haystack.windows(needle.len()).position(|window| window == needle)
    }

    fn webp_with_frames(count: usize) -> Vec<u8> {
        let anmf = find_bytes(TINY_ANIMATED_WEBP, b"ANMF").expect("fixture ANMF");
        let size = u32::from_le_bytes(
            TINY_ANIMATED_WEBP[anmf + 4..anmf + 8].try_into().expect("ANMF size"),
        ) as usize;
        let frame = &TINY_ANIMATED_WEBP[anmf..anmf + 8 + size];
        let mut out = TINY_ANIMATED_WEBP[..anmf].to_vec();
        for _ in 0..count {
            out.extend_from_slice(frame);
        }
        let riff = (out.len() - 8) as u32;
        out[4..8].copy_from_slice(&riff.to_le_bytes());
        out
    }

    #[test]
    fn parses_markers_out_of_built_request_keys() {
        let path = "/nuvio/collections/art/c1/f1/gif?v=0123456789abcdef";
        let encoded = pct_decode(&path.replace('/', "%2F").replace('?', "%3F").replace('=', "%3D"));
        assert_eq!(encoded, path);
        // The marker is part of the encoded source path in real keys.
        let marked = marked_path(path, GifKey::Frame(7));
        let encoded_marked = marked.replace('/', "%2F").replace('?', "%3F").replace('=', "%3D").replace('&', "%26");
        let key = format!("/photo/:/transcode?width=250&height=375&url={encoded_marked}&X-Plex-Token=t");
        let (base, marker) = parse_key(&key).unwrap();
        assert_eq!(base, path);
        assert_eq!(marker, GifKey::Frame(7));
        assert_eq!(parse_key(&key.replace("plxgif%3D7", "plxgif%3Dx")), None);
    }

    #[test]
    fn decodes_frames_and_delays_under_caps() {
        let gif = tiny_gif(3, 5);
        let data = decode(&gif).unwrap();
        assert_eq!((data.width, data.height, data.frames.len()), (1, 1, 3));
        assert_eq!(data.delays_ms, vec![50, 50, 50]);
        assert_eq!(data.total_ms, 150);
        let info = data.info();
        assert_eq!(info.frame_at(75), 1);
        assert_eq!(info.frame_at(160), 0);
    }

    #[test]
    fn decodes_animated_and_static_webp_under_the_same_caps() {
        let data = decode(TINY_ANIMATED_WEBP).unwrap();
        assert_eq!((data.width, data.height, data.frames.len()), (4, 4, 2));
        assert_eq!(data.delays_ms, vec![120, 120]);
        assert_eq!(data.total_ms, 240);
        // The libwebp fixture is lossless but YUV-converted, so channel values may be off by one.
        assert!(data.frames[0][0] >= 250 && data.frames[0][2] <= 5 && data.frames[0][3] == 255);
        assert!(data.frames[1][2] >= 250 && data.frames[1][0] <= 5 && data.frames[1][3] == 255);
        let info = data.info();
        assert_eq!(info.frame_at(0), 0);
        assert_eq!(info.frame_at(125), 1);
        assert_eq!(info.frame_at(240), 0);

        // A canvas wider than the largest folder-card art box is stored downscaled, keeping both
        // frames and the animation timing. 500x300 fits the 420x375 bounding box at 420x252.
        let large = decode(LARGE_ANIMATED_WEBP).unwrap();
        assert_eq!((large.width, large.height, large.frames.len()), (420, 252, 2));
        assert_eq!(large.delays_ms, vec![120, 120]);
        assert_eq!(large.total_ms, 240);

        let mut static_webp = Vec::new();
        image::codecs::webp::WebPEncoder::new_lossless(&mut static_webp)
            .encode(&[255, 0, 0], 1, 1, image::ExtendedColorType::Rgb8)
            .unwrap();
        let static_data = decode(&static_webp).unwrap();
        assert_eq!((static_data.width, static_data.height, static_data.frames.len()), (1, 1, 1));
        assert_eq!(static_data.total_ms, 100);
        assert_eq!(&static_data.frames[0][..], &[255, 0, 0, 255]);

        // Static focus art is accepted up to the RGBA budget and stored inside the card box.
        let mut wide = vec![255u8; 500 * 300 * 3];
        wide[0] = 255;
        let mut static_wide = Vec::new();
        image::codecs::webp::WebPEncoder::new_lossless(&mut static_wide)
            .encode(&wide, 500, 300, image::ExtendedColorType::Rgb8)
            .unwrap();
        let static_wide = decode(&static_wide).unwrap();
        assert_eq!((static_wide.width, static_wide.height, static_wide.frames.len()), (420, 252, 1));
    }

    #[test]
    fn animated_webp_streams_frames_and_cancels_when_focus_moves() {
        let _guard = plx_base::testlock::serial();
        reset_for_test();
        assert!(begin(1, "/stream.webp").0);
        let outcome = decode_for_worker(1, "/stream.webp", TINY_ANIMATED_WEBP).unwrap();
        assert!(matches!(outcome, DecodeOutcome::Streaming));
        match state(1, "/stream.webp") {
            FocusGifState::Playing(info) => {
                assert_eq!((info.frames, info.total_ms), (2, 240));
                assert_eq!(info.delays_ms, vec![120, 120]);
                assert_eq!(info.frame_at(125), 1);
            }
            other => panic!("{other:?}"),
        }
        match frame_for_box(1, "/stream.webp", 1, 4, 4) {
            FrameOutcome::Ready((w, h, px)) => {
                assert_eq!((w, h), (4, 4));
                assert!(px[2] >= 250 && px[0] <= 5 && px[3] == 255);
            }
            other => panic!("unexpected frame outcome {}", matches!(other, FrameOutcome::Pending)),
        }
        assert!(remove(1, "/stream.webp"));
        assert_eq!(state(1, "/stream.webp"), FocusGifState::Failed);

        // A decode that starts after focus already moved on publishes nothing.
        assert!(begin(1, "/gone.webp").0);
        assert!(remove(1, "/gone.webp"));
        let cancelled = decode_for_worker(1, "/gone.webp", TINY_ANIMATED_WEBP).unwrap();
        assert!(matches!(cancelled, DecodeOutcome::Cancelled));
        assert_eq!(state(1, "/gone.webp"), FocusGifState::Failed);
    }

    #[test]
    fn streaming_info_reports_only_decoded_frames() {
        let _guard = plx_base::testlock::serial();
        reset_for_test();
        assert!(begin(1, "/partial.webp").0);
        let stream = begin_streaming(1, "/partial.webp", 4, 4, vec![120, 120], 240).unwrap();
        match state(1, "/partial.webp") {
            FocusGifState::Playing(info) => {
                assert_eq!((info.frames, info.decoded), (2, 0), "cadence known before frames");
            }
            other => panic!("{other:?}"),
        }
        assert!(push_streamed_frame(
            1,
            "/partial.webp",
            &stream,
            vec![255u8; 4 * 4 * 4].into_boxed_slice()
        ));
        match state(1, "/partial.webp") {
            FocusGifState::Playing(info) => {
                assert_eq!((info.frames, info.decoded), (2, 1));
                assert_eq!(info.playable_frame_at(125), Some(0));
            }
            other => panic!("{other:?}"),
        }
        finish_streaming(1, "/partial.webp", &stream);
        assert!(remove(1, "/partial.webp"));
    }

    #[test]
    fn long_animations_downscale_to_fit_the_frame_budget() {
        for (width, height, frames) in [(1000, 568, 90), (405, 228, 156), (619, 348, 38)] {
            let (w, h) = focus_frame_dims(width, height, frames);
            assert!(w <= 420 && h <= 375, "{width}x{height}*{frames} -> {w}x{h}");
            assert!(
                w as usize * h as usize * 4 * frames <= MAX_GIF_RGBA_BYTES,
                "{w}x{h}*{frames} over budget"
            );
        }
        assert_eq!(focus_frame_dims(4, 4, 2), (4, 4));
        assert_eq!(focus_frame_dims(2730, 1536, 1), (420, 236));
    }

    #[test]
    fn refuses_over_cap_webp_whole() {
        let mut huge = TINY_ANIMATED_WEBP.to_vec();
        let vp8x = find_bytes(&huge, b"VP8X").expect("fixture VP8X");
        huge[vp8x + 12..vp8x + 15].copy_from_slice(&MAX_GIF_DIM.to_le_bytes()[..3]);
        assert_eq!(decode(&huge).unwrap_err(), "WebP dimensions over cap");

        let mut long = TINY_ANIMATED_WEBP.to_vec();
        let anmf = find_bytes(&long, b"ANMF").expect("fixture ANMF");
        let duration = (MAX_GIF_DURATION_MS + 1).to_le_bytes();
        long[anmf + 20..anmf + 23].copy_from_slice(&duration[..3]);
        assert_eq!(decode(&long).unwrap_err(), "WebP duration over cap");

        let many = webp_with_frames(MAX_GIF_FRAMES + 1);
        assert_eq!(decode(&many).unwrap_err(), "WebP frame count over cap");
        assert!(decode(b"RIFF\0\0\0\0WEBP").is_err());
        assert_eq!(decode(b"not a gif").unwrap_err(), "not a GIF or WebP");
    }

    #[test]
    fn refuses_over_cap_gifs_whole() {
        assert!(decode(b"not a gif").is_err());
        let too_many = tiny_gif(MAX_GIF_FRAMES + 1, 1);
        assert_eq!(decode(&too_many).unwrap_err(), "GIF frame count over cap");
        let too_long = tiny_gif(1, 255);
        // A single frame clamps to 60s? no: 255cs = 2.55s; build enough frames to pass duration.
        let long = tiny_gif(13, 255);
        assert_eq!(decode(&long).unwrap_err(), "GIF duration over cap");
        let _ = too_long;
        let mut huge = tiny_gif(1, 5);
        huge[6..8].copy_from_slice(&(MAX_GIF_DIM as u16 + 1).to_le_bytes());
        assert_eq!(decode(&huge).unwrap_err(), "GIF dimensions over cap");
    }

    #[test]
    fn cache_tracks_pending_ready_and_release() {
        let _guard = plx_base::testlock::serial();
        reset_for_test();
        assert_eq!(state(1, "/p"), FocusGifState::Failed);
        let (created, evicted) = begin(1, "/p");
        assert!(created && evicted.is_empty());
        assert_eq!(state(1, "/p"), FocusGifState::Pending);
        let (again, evicted) = begin(1, "/p");
        assert!(!again && evicted.is_empty());
        // A failed metadata worker resolves the pending entry rather than leaving the card waiting
        // forever; a kept Failed entry is not restarted until blur removes it.
        finish_failed(1, "/p");
        assert_eq!(state(1, "/p"), FocusGifState::Failed);
        let (again, _) = begin(1, "/p");
        assert!(!again);
        assert!(remove(1, "/p"));
        assert!(begin(1, "/p").0);
        finish_ready(1, "/p", decode(&tiny_gif(2, 4)).unwrap());
        match state(1, "/p") {
            FocusGifState::Playing(info) => assert_eq!((info.frames, info.total_ms), (2, 80)),
            other => panic!("{other:?}"),
        }
        assert!(remove(1, "/p"));
        assert_eq!(state(1, "/p"), FocusGifState::Failed);
        let (_, evicted) = begin(2, "/q");
        assert!(evicted.is_empty());
        let (_, evicted) = begin(3, "/r");
        assert_eq!(evicted, vec![(2, "/q".to_string())]);
        assert!(frame_window_step(3, "/r", 0).is_empty());
        assert!(frame_window_step(3, "/r", 1).is_empty());
        assert!(frame_window_step(3, "/r", 0).is_empty(), "both on-screen frames stay");
        assert_eq!(frame_window_step(3, "/r", 2), vec![0], "a third frame evicts the oldest");
        assert_eq!(frame_window_step(3, "/r", 3), vec![1]);
        assert_eq!(frame_window_step(3, "/r", 3), Vec::<u32>::new(), "repeat requests are free");
    }

    #[test]
    fn stale_worker_completions_cannot_resurrect_or_block_a_released_entry() {
        let _guard = plx_base::testlock::serial();
        reset_for_test();
        let data = || decode(&tiny_gif(2, 4)).unwrap();
        // A decode that finished after another focus evicted it must not be inserted beside the
        // active entry (that would retain another whole RGBA animation until the next eviction).
        assert!(begin(1, "/a").0);
        assert!(begin(2, "/b").0);
        assert_eq!(state(1, "/a"), FocusGifState::Failed);
        finish_ready(1, "/a", data());
        assert_eq!(state(1, "/a"), FocusGifState::Failed, "stale Ready ignored");
        finish_failed(1, "/a");
        assert_eq!(state(1, "/a"), FocusGifState::Failed, "stale Failed ignored");
        assert!(matches!(state(2, "/b"), FocusGifState::Pending));
        finish_ready(2, "/b", data());
        assert!(matches!(state(2, "/b"), FocusGifState::Playing(_)));

        // A completion that lands after blur removed the key is ignored too; re-focusing the same
        // card must be able to begin a fresh pending entry and decode again.
        assert!(remove(2, "/b"));
        finish_ready(2, "/b", data());
        assert_eq!(state(2, "/b"), FocusGifState::Failed);
        let (created, _) = begin(2, "/b");
        assert!(created, "a removed key begins cleanly after a late worker result");
        assert_eq!(state(2, "/b"), FocusGifState::Pending);
        // And a stale failure cannot leave a Failed entry that blocks the next begin.
        assert!(remove(2, "/b"));
        finish_failed(2, "/b");
        assert!(begin(2, "/b").0);
    }
}
