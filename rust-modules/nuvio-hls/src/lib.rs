//! **The elementary-stream half of HLS, kept out of upstream's segment loop.**
//!
//! The Feed's HLS reader (`play_feed::ff::hls`) is upstream-owned and predates addon playlists:
//! it frames H.264 only, and it assumes MPEG-TS segments. Everything this fork adds to that —
//! HEVC Annex-B framing with parameter sets carried across tuner cuts, AC-3/E-AC-3 frame timing,
//! and the fMP4 init/segment join — lives here instead, so an upstream rewrite of the segment
//! loop removes a call rather than a module, and the logic can be unit-tested without FFmpeg.
//!
//! This crate names no other layer: no FFmpeg ABI, no transport, no IO. The caller fetches the
//! bytes; these are pure functions over them.

pub mod audio;
pub mod hevc;
