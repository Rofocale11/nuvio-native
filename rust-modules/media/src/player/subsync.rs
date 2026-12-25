//! Automatic timing alignment for addon (sidecar) subtitles against the file's own embedded text
//! subtitle cues.
//!
//! The lowest-cost design: the main demuxer already reads every embedded text subtitle track while
//! the film plays (`ff_subs` observes every text track, selected or not), so those cue timespans
//! are collected here with no extra container read, network request or decoding. A sidecar's
//! timespans are parsed once from the ASS script the sidecar converter already builds. When the
//! file has no embedded text track (or none has produced enough cues yet), nothing happens and the
//! sidecar is drawn exactly as before.
//!
//! `alass-core` is language-agnostic and matches timespans only. We first try its cheapest mode,
//! the single constant shift (`align_nosplit`), on a bounded recent window of reference cues
//! against the sidecar cues around that window. If that fails, a sidecar that drifts (the usual
//! wrong-frame-rate file) is fitted with a bounded linear playback-rate correction: rate candidates
//! vote by matching reference starts, the winning pair is refined by least squares, and the same
//! confidence gate applies. A candidate is applied once and only when it is confident: at least
//! eight cues match, the matched cues span at least 20 s of film time, and at least 80% of the
//! reference track's cues in the sample match. With only a handful of cues a coincidental offset
//! is possible, so a weak sample is refused rather than applied.
//! The applied alignment is written to the player's subtitle timing (`SUBTITLE_OFFSET_MS` plus the
//! drift pair), so the Timing menu displays the automatic value and a viewer adjustment composes on
//! top of it. An automatic alignment is queued for persistence with the item; a nonzero offset or
//! rate (manual or remembered) suppresses auto-sync for this playback.
//!
//! The worker runs off the demux thread; a new item (`sidecar::reset`) drops the collected cues
//! and shift, and changing the selected sidecar resets the shift while keeping this playback's
//! embedded reference cues.

use alass_core::{TimePoint, TimeSpan};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

/// How much of the embedded reference track is retained around the latest cue, in milliseconds.
/// A few minutes of dialogue is far more than the constant-shift search needs.
const REF_AGE_MS: i64 = 120_000;
/// Largest timing correction accepted, either direction (the manual offset's own range).
const SHIFT_RANGE_MS: i64 = 60_000;
/// Observed embedded cues needed on one track before alignment is attempted. A handful of cues
/// is too little: alass searches hundreds of candidate offsets and can match several random cues.
const MIN_REF_SPANS: usize = 8;
/// Matched cue pairs needed before a shift is trusted.
const MIN_MATCHED: usize = 8;
/// Matched cues must cover at least this much film time, so one repeated line cannot decide.
const MIN_COVERAGE_MS: i64 = 20_000;
/// A matched sidecar cue may start within this distance of its reference cue.
const START_SLACK_MS: i64 = 500;
/// Minimum overlap of a matched pair, relative to the shorter of the two cues.
const MATCH_OVERLAP: f64 = 0.6;
/// Minimum fraction of the reference sample that must match: `matched / refs >= 4 / 5`.
const MATCH_RATIO_NUM: usize = 4;
const MATCH_RATIO_DEN: usize = 5;
/// Largest linear rate correction searched or accepted (10%, above the 4.27% PAL/23.976 mismatch).
const DRIFT_MAX_PPM: i64 = 100_000;
/// Coarse and fine slope grids for the drift search, in parts per million.
const DRIFT_COARSE_STEP_PPM: i64 = 5_000;
const DRIFT_FINE_STEP_PPM: i64 = 500;
/// Reference cues used for the slope vote (evenly sampled from the observed window).
const DRIFT_POINTS: usize = 32;
/// Offset bucket width used to vote on each slope.
const DRIFT_BUCKET_MS: i64 = 2_000;

struct State {
    generation: u64,
    sidecar_id: Option<i64>,
    sidecar: Option<Arc<[(i64, i64)]>>,
    refs: BTreeMap<i32, BTreeSet<(i64, i64)>>,
    applied: bool,
}

static STATE: Mutex<State> = Mutex::new(State {
    generation: 0,
    sidecar_id: None,
    sidecar: None,
    refs: BTreeMap::new(),
    applied: false,
});
static PENDING: AtomicBool = AtomicBool::new(false);
static WORKER: AtomicBool = AtomicBool::new(false);

fn state() -> std::sync::MutexGuard<'static, State> {
    STATE.lock().unwrap_or_else(|e| e.into_inner())
}

/// A new item: drop the collected embedded cues, the sidecar identity and any automatic timing.
pub(crate) fn reset() {
    let mut st = state();
    if st.applied {
        super::set_subtitle_offset(0);
        super::clear_subtitle_drift();
    }
    super::clear_pending_subtitle_timing();
    st.generation = st.generation.wrapping_add(1);
    st.sidecar_id = None;
    st.sidecar = None;
    st.refs.clear();
    st.applied = false;
}

/// A sidecar selection changed (or the same one was picked again after another). Keep the
/// playback's embedded reference cues; a new sidecar starts unaligned.
pub(crate) fn select_sidecar(stream_id: i64) {
    let mut st = state();
    if st.sidecar_id == Some(stream_id) {
        return;
    }
    // Only clear a value this module wrote; a remembered manual offset/drift belongs to the landing.
    if st.applied {
        super::set_subtitle_offset(0);
        super::clear_subtitle_drift();
    }
    super::clear_pending_subtitle_timing();
    st.generation = st.generation.wrapping_add(1);
    st.sidecar_id = Some(stream_id);
    st.sidecar = None;
    st.applied = false;
}

/// No sidecar is selected: clear an automatic timing value immediately. Reference cues stay for
/// the next pick.
pub(crate) fn deselect_sidecar() {
    let mut st = state();
    if st.applied {
        super::set_subtitle_offset(0);
        super::clear_subtitle_drift();
    }
    super::clear_pending_subtitle_timing();
    st.generation = st.generation.wrapping_add(1);
    st.sidecar_id = None;
    st.sidecar = None;
    st.applied = false;
}

/// The selected sidecar's ASS script was decoded into cue spans (`(start_ms, end_ms)`).
pub(crate) fn sidecar_loaded(stream_id: i64, spans: Arc<[(i64, i64)]>) {
    let need_kick = {
        let mut st = state();
        if st.sidecar_id != Some(stream_id) {
            return;
        }
        st.sidecar = Some(spans);
        !st.applied
            && super::subtitle_timing().is_original()
            && st.refs.values().any(|set| set.len() >= MIN_REF_SPANS)
    };
    if need_kick {
        kick();
    }
}

/// One embedded text cue the main demuxer observed, in the file's own clock (nanoseconds).
/// Only text/ASS cues reach this; image tracks carry no timing hook here and are ignored.
pub(crate) fn note_embedded_cue(track: i32, start_ns: i64, end_ns: i64) {
    if track < 0 || end_ns <= start_ns || end_ns <= 0 {
        return;
    }
    let start = start_ns.max(0) / 1_000_000;
    let end = end_ns.max(0) / 1_000_000;
    if end <= start {
        return;
    }
    let kick_needed = {
        let mut st = state();
        let ready = {
            let set = st.refs.entry(track).or_default();
            if set.insert((start, end)) {
                // Keep a bounded recent window around the latest cue read. A backward seek moves the
                // window with the new position instead of keeping the old future spans.
                let lo = start.saturating_sub(REF_AGE_MS);
                let hi = start.saturating_add(REF_AGE_MS);
                let kept = set.split_off(&(lo, i64::MIN));
                *set = kept;
                let _ = set.split_off(&(hi, i64::MAX));
                set.len() >= MIN_REF_SPANS
            } else {
                false
            }
        };
        ready && !st.applied && st.sidecar.is_some() && super::subtitle_timing().is_original()
    };
    if kick_needed {
        kick();
    }
}

/// Parse a sidecar's ASS script (authored or converted from SRT/WebVTT) into positive-duration
/// cue spans in milliseconds, sorted and deduplicated.
pub(crate) fn ass_timespans(script: &[u8]) -> Arc<[(i64, i64)]> {
    let text = String::from_utf8_lossy(script);
    let mut start_field = 1usize;
    let mut end_field = 2usize;
    let mut spans: Vec<(i64, i64)> = Vec::new();
    for raw in text.lines() {
        let line = raw.trim_start();
        if let Some(rest) = strip_prefix_ci(line, "Format:") {
            let fields: Vec<&str> = rest.split(',').map(str::trim).collect();
            if let (Some(si), Some(ei)) = (
                fields.iter().position(|f| f.eq_ignore_ascii_case("Start")),
                fields.iter().position(|f| f.eq_ignore_ascii_case("End")),
            ) {
                start_field = si;
                end_field = ei;
            }
            continue;
        }
        let Some(rest) = strip_prefix_ci(line, "Dialogue:") else { continue };
        let fields: Vec<&str> = rest.split(',').collect();
        let Some(start) = fields.get(start_field).and_then(|f| ass_time_ms(f)) else { continue };
        let Some(end) = fields.get(end_field).and_then(|f| ass_time_ms(f)) else { continue };
        if end > start {
            spans.push((start, end));
        }
    }
    spans.sort_unstable();
    spans.dedup();
    spans.into()
}

fn strip_prefix_ci<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    if s.len() >= prefix.len() && s.as_bytes()[..prefix.len()].eq_ignore_ascii_case(prefix.as_bytes()) {
        Some(&s[prefix.len()..])
    } else {
        None
    }
}

/// `H:MM:SS.cc` (ASS) to milliseconds. A missing or shorter fraction is zero-padded on the right.
fn ass_time_ms(field: &str) -> Option<i64> {
    let field = field.trim();
    let (hms, frac) = field.split_once('.').unwrap_or((field, ""));
    let mut it = hms.split(':');
    let h: i64 = it.next()?.trim().parse().ok()?;
    let m: i64 = it.next()?.trim().parse().ok()?;
    let s: i64 = it.next()?.trim().parse().ok()?;
    if it.next().is_some() || h < 0 || m < 0 || s < 0 {
        return None;
    }
    let frac_ms = if frac.is_empty() {
        0
    } else {
        let digits: String = frac.chars().take(3).collect();
        if !digits.chars().all(|c| c.is_ascii_digit()) {
            return None;
        }
        let value: i64 = digits.parse().ok()?;
        match digits.len() {
            1 => value * 100,
            2 => value * 10,
            _ => value,
        }
    };
    Some(h * 3_600_000 + m * 60_000 + s * 1000 + frac_ms)
}

struct Job {
    generation: u64,
    refs: Vec<(i32, Vec<(i64, i64)>)>,
    sidecar: Arc<[(i64, i64)]>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Decision {
    track: i32,
    /// The constant `reference - sidecar` delay, or the local delay at `anchor_ms` when one is set.
    delta_ms: i64,
    /// Linear rate correction (`playback/sidecar - 1` in ppm); zero for a constant shift.
    rate_ppm: i32,
    /// Sidecar-time anchor of `delta_ms` when `rate_ppm` is nonzero.
    anchor_ms: i64,
    matched: usize,
    refs: usize,
    candidates: usize,
    coverage_ms: i64,
}

fn snapshot() -> Option<Job> {
    // A manual timing offset is the viewer's own answer for this track; do not stack auto-sync
    // underneath a remembered or current one.
    if !super::subtitle_timing().is_original() {
        return None;
    }
    let st = state();
    if st.applied {
        return None;
    }
    let sidecar = Arc::clone(st.sidecar.as_ref()?);
    let refs: Vec<(i32, Vec<(i64, i64)>)> = st
        .refs
        .iter()
        .filter(|(_, set)| set.len() >= MIN_REF_SPANS)
        .map(|(track, set)| (*track, set.iter().copied().collect()))
        .collect();
    if refs.is_empty() {
        return None;
    }
    Some(Job { generation: st.generation, refs, sidecar })
}

fn kick() {
    PENDING.store(true, Ordering::Release);
    if WORKER.swap(true, Ordering::AcqRel) {
        return;
    }
    let spawned = plx_base::task::spawn_small("subsync", || loop {
        let want = PENDING.swap(false, Ordering::AcqRel);
        if !want {
            WORKER.store(false, Ordering::Release);
            if PENDING.load(Ordering::Acquire) {
                kick();
            }
            return;
        }
        let Some(job) = snapshot() else { continue };
        let decision = choose_alignment(&job.refs, &job.sidecar);
        publish(job.generation, decision);
    });
    if !spawned {
        WORKER.store(false, Ordering::Release);
        plx_base::eventlog::log("subsync: could not start the worker");
    }
}

fn publish(generation: u64, decision: Option<Decision>) {
    let Some(decision) = decision else { return };
    let mut st = state();
    if st.generation != generation || st.applied || st.sidecar.is_none()
        || !super::subtitle_timing().is_original()
    {
        return;
    }
    st.applied = true;
    // The Timing menu's value is the same offset the renderer subtracts, so writing delta here
    // makes the auto alignment visible to the viewer and manually adjustable from that value. The
    // applied snapshot is queued for the route's per-item persistence on the next main-thread tick.
    let applied = super::apply_auto_subtitle_timing(decision.delta_ms, decision.rate_ppm, decision.anchor_ms);
    plx_base::eventlog::log(&format!(
        "subsync: aligned track={} refs={} candidates={} matched={} coverage_ms={} delta_ms={} offset_ms={} rate_ppm={} anchor_ms={}",
        decision.track, decision.refs, decision.candidates, decision.matched, decision.coverage_ms,
        decision.delta_ms, applied.offset_ms, applied.rate_ppm, applied.anchor_ms,
    ));
}

fn choose_alignment(refs: &[(i32, Vec<(i64, i64)>)], sidecar: &[(i64, i64)]) -> Option<Decision> {
    let mut best: Option<Decision> = None;
    for (track, spans) in refs {
        let Some(candidate) = align_track(*track, spans, sidecar) else { continue };
        if best.as_ref().is_none_or(|current| better(&candidate, current)) {
            best = Some(candidate);
        }
    }
    best
}

fn better(a: &Decision, b: &Decision) -> bool {
    (a.matched, a.coverage_ms, std::cmp::Reverse(a.delta_ms.abs()), std::cmp::Reverse(a.track))
        > (b.matched, b.coverage_ms, std::cmp::Reverse(b.delta_ms.abs()), std::cmp::Reverse(b.track))
}

fn align_track(track: i32, refs: &[(i64, i64)], sidecar: &[(i64, i64)]) -> Option<Decision> {
    if refs.len() < MIN_REF_SPANS || sidecar.is_empty() {
        return None;
    }
    let min_start = refs.iter().map(|s| s.0).min()?;
    let max_end = refs.iter().map(|s| s.1).max()?;
    let lo = min_start.saturating_sub(SHIFT_RANGE_MS);
    let hi = max_end.saturating_add(SHIFT_RANGE_MS);
    let candidates: Vec<(i64, i64)> = sidecar
        .iter()
        .copied()
        .filter(|&(s, e)| e > lo && s < hi && e > s)
        .collect();
    if candidates.len() >= MIN_REF_SPANS {
        let ref_spans: Vec<TimeSpan> =
            refs.iter().map(|&(s, e)| TimeSpan::new(TimePoint::from(s), TimePoint::from(e))).collect();
        let side_spans: Vec<TimeSpan> =
            candidates.iter().map(|&(s, e)| TimeSpan::new(TimePoint::from(s), TimePoint::from(e))).collect();
        let (delta, _score) = alass_core::align_nosplit(
            &ref_spans,
            &side_spans,
            alass_core::standard_scoring,
            alass_core::NoProgressHandler,
        );
        let delta_ms = delta.as_i64();
        if delta_ms.abs() <= SHIFT_RANGE_MS {
            if let Some((matched, coverage_ms)) = validate(refs, &candidates, delta_ms) {
                if matched >= MIN_MATCHED
                    && matched * MATCH_RATIO_DEN >= refs.len() * MATCH_RATIO_NUM
                    && coverage_ms >= MIN_COVERAGE_MS
                {
                    return Some(Decision {
                        track,
                        delta_ms,
                        rate_ppm: 0,
                        anchor_ms: 0,
                        matched,
                        refs: refs.len(),
                        candidates: candidates.len(),
                        coverage_ms,
                    });
                }
            }
        }
    }
    align_drift(track, refs, sidecar)
}

/// Scale a sidecar time by `1 + rate_ppm/1_000_000`, rounded to the nearest millisecond.
fn scale_ms(t: i64, rate_ppm: i64) -> i64 {
    let num = 1_000_000i128 + i128::from(rate_ppm);
    let scaled = (i128::from(t) * num) as f64 / 1_000_000.0;
    scaled.round() as i64
}

fn sample_refs(refs: &[(i64, i64)]) -> Vec<(i64, i64)> {
    if refs.len() <= DRIFT_POINTS {
        return refs.to_vec();
    }
    (0..DRIFT_POINTS)
        .map(|i| refs[i * (refs.len() - 1) / (DRIFT_POINTS - 1)])
        .collect()
}

/// Best intercept (`ref - scaled_side`) for one slope: bucket the pair deltas and count distinct
/// reference cues in each bucket.
fn slope_vote(refs: &[(i64, i64)], candidates: &[(i64, i64)], rate_ppm: i64) -> (usize, i64) {
    let scaled: Vec<i64> = candidates.iter().map(|&(s, _)| scale_ms(s, rate_ppm)).collect();
    let mut hist: HashMap<i64, u64> = HashMap::new();
    let mut best = (0usize, 0i64);
    for (i, &(rs, _)) in refs.iter().enumerate() {
        let bit = 1u64 << i;
        for &ss in &scaled {
            let key = (rs - ss).div_euclid(DRIFT_BUCKET_MS);
            let entry = hist.entry(key).or_insert(0);
            if *entry & bit == 0 {
                *entry |= bit;
                let count = entry.count_ones() as usize;
                if count > best.0 {
                    best = (count, key * DRIFT_BUCKET_MS + DRIFT_BUCKET_MS / 2);
                }
            }
        }
    }
    best
}

/// Nearest one-to-one-by-reference cue pairs for a candidate linear model (`playback = intercept +
/// scaled_side`), within `slack_ms` of the reference start.
fn linear_pairs(
    refs: &[(i64, i64)],
    candidates: &[(i64, i64)],
    rate_ppm: i64,
    intercept: i64,
    slack_ms: i64,
) -> Vec<(i64, i64)> {
    let mut pairs = Vec::with_capacity(refs.len());
    for &(rs, _) in refs {
        let mut best: Option<(i64, i64)> = None;
        for &(ss, _) in candidates {
            let expected = scale_ms(ss, rate_ppm).saturating_add(intercept);
            let distance = expected.saturating_sub(rs).abs();
            if distance <= slack_ms && best.is_none_or(|(d, _)| distance < d) {
                best = Some((distance, ss));
            }
        }
        if let Some((_, ss)) = best {
            pairs.push((rs, ss));
        }
    }
    pairs
}

/// Least-squares `reference = a + b * sidecar` over matched starts.
fn fit_line(pairs: &[(i64, i64)]) -> Option<(f64, f64)> {
    if pairs.len() < MIN_MATCHED {
        return None;
    }
    let n = pairs.len() as f64;
    let (mut sx, mut sy, mut sxx, mut sxy) = (0.0f64, 0.0f64, 0.0f64, 0.0f64);
    for &(rs, ss) in pairs {
        let x = ss as f64;
        let y = rs as f64;
        sx += x;
        sy += y;
        sxx += x * x;
        sxy += x * y;
    }
    let denom = n * sxx - sx * sx;
    if denom.abs() < 1e-6 {
        return None;
    }
    let b = (n * sxy - sx * sy) / denom;
    let a = (sy - b * sx) / n;
    (a.is_finite() && b.is_finite()).then_some((a, b))
}

fn align_drift(track: i32, refs: &[(i64, i64)], sidecar: &[(i64, i64)]) -> Option<Decision> {
    if refs.len() < MIN_REF_SPANS || sidecar.len() < MIN_REF_SPANS {
        return None;
    }
    let min_start = refs.iter().map(|s| s.0).min()?;
    let max_end = refs.iter().map(|s| s.1).max()?;
    let side_max = sidecar.iter().map(|s| s.1).max()?;
    let spread = (DRIFT_MAX_PPM.saturating_mul(side_max)) / 1_000_000;
    let lo = min_start.saturating_sub(SHIFT_RANGE_MS + spread);
    let hi = max_end.saturating_add(SHIFT_RANGE_MS + spread);
    let candidates: Vec<(i64, i64)> = sidecar
        .iter()
        .copied()
        .filter(|&(s, e)| e > lo && s < hi && e > s)
        .collect();
    if candidates.len() < MIN_REF_SPANS {
        return None;
    }
    let sample = sample_refs(refs);
    // Coarse slope search over the whole plausible frame-rate range.
    let mut best: Option<(usize, i64, i64)> = None; // (votes, rate_ppm, intercept)
    let mut rate = -DRIFT_MAX_PPM;
    while rate <= DRIFT_MAX_PPM {
        let (votes, intercept) = slope_vote(&sample, &candidates, rate);
        if votes >= MIN_MATCHED
            && best.as_ref().is_none_or(|&(bv, _, _)| votes > bv)
        {
            best = Some((votes, rate, intercept));
        }
        rate += DRIFT_COARSE_STEP_PPM;
    }
    let (_, coarse_rate, coarse_intercept) = best?;
    // Refine the slope around the winning coarse cell.
    let mut fine_best: Option<(usize, i64, i64)> = None;
    let start = (coarse_rate - DRIFT_COARSE_STEP_PPM).max(-DRIFT_MAX_PPM);
    let end = (coarse_rate + DRIFT_COARSE_STEP_PPM).min(DRIFT_MAX_PPM);
    let mut rate = start;
    while rate <= end {
        let (votes, intercept) = slope_vote(&sample, &candidates, rate);
        if votes >= MIN_MATCHED && fine_best.as_ref().is_none_or(|&(bv, _, _)| votes > bv) {
            fine_best = Some((votes, rate, intercept));
        }
        rate += DRIFT_FINE_STEP_PPM;
    }
    let (_, fine_rate, fine_intercept) = fine_best.unwrap_or((0, coarse_rate, coarse_intercept));
    // Two least-squares refinements from the voting winner.
    let pairs = linear_pairs(&sample, &candidates, fine_rate, fine_intercept, 2_500);
    let (a0, b0) = fit_line(&pairs)?;
    let rate0 = ((b0 - 1.0) * 1_000_000.0).round() as i64;
    if rate0.abs() > DRIFT_MAX_PPM {
        return None;
    }
    let intercept0 = a0.round() as i64;
    let pairs = linear_pairs(&sample, &candidates, rate0, intercept0, 1_000);
    let (a, b) = fit_line(&pairs)?;
    let rate_ppm = ((b - 1.0) * 1_000_000.0).round() as i64;
    if rate_ppm.abs() > DRIFT_MAX_PPM {
        return None;
    }
    // Anchor at the mean matched sidecar time so the stored delay is a local correction the menu
    // can clamp like any constant offset.
    let anchor_ms = if pairs.is_empty() {
        0
    } else {
        pairs.iter().map(|&(_, ss)| ss).sum::<i64>() / pairs.len() as i64
    };
    let offset_ms = (a + b * anchor_ms as f64 - anchor_ms as f64).round() as i64;
    if offset_ms.abs() > SHIFT_RANGE_MS {
        return None;
    }
    let (matched, coverage_ms) =
        validate_linear(refs, &candidates, offset_ms, rate_ppm as i32, anchor_ms)?;
    if matched < MIN_MATCHED
        || matched * MATCH_RATIO_DEN < refs.len() * MATCH_RATIO_NUM
        || coverage_ms < MIN_COVERAGE_MS
    {
        return None;
    }
    Some(Decision {
        track,
        delta_ms: offset_ms,
        rate_ppm: rate_ppm as i32,
        anchor_ms,
        matched,
        refs: refs.len(),
        candidates: candidates.len(),
        coverage_ms,
    })
}

/// Count reference cues a linear model matches, and the film time their starts span.
fn validate_linear(
    refs: &[(i64, i64)],
    candidates: &[(i64, i64)],
    offset_ms: i64,
    rate_ppm: i32,
    anchor_ms: i64,
) -> Option<(usize, i64)> {
    let rate = i64::from(rate_ppm);
    let mut matched = 0usize;
    let mut first = None;
    let mut last = None;
    for &(rs, re) in refs {
        let mut hit = false;
        for &(ss, se) in candidates {
            let scaled_start = scale_ms(ss, rate);
            let scaled_end = scale_ms(se, rate);
            // playback = anchor + offset + b * (side - anchor)
            let shifted_start = anchor_ms
                .saturating_add(offset_ms)
                .saturating_add(scale_ms(ss - anchor_ms, rate));
            let shifted_end = shifted_start.saturating_add(scaled_end - scaled_start);
            if shifted_start.saturating_sub(rs).abs() > START_SLACK_MS {
                continue;
            }
            let overlap = shifted_end.min(re) - shifted_start.max(rs);
            if overlap <= 0 {
                continue;
            }
            let min_len = (re - rs).min(shifted_end - shifted_start);
            if min_len <= 0 {
                continue;
            }
            if overlap as f64 / min_len as f64 >= MATCH_OVERLAP {
                hit = true;
                break;
            }
        }
        if hit {
            matched += 1;
            first.get_or_insert(rs);
            last = Some(rs);
        }
    }
    let (first, last) = (first?, last?);
    Some((matched, last.saturating_sub(first)))
}

/// Count reference cues a candidate shift matches, and the film time their starts span.
fn validate(refs: &[(i64, i64)], candidates: &[(i64, i64)], delta_ms: i64) -> Option<(usize, i64)> {
    let mut matched = 0usize;
    let mut first = None;
    let mut last = None;
    for &(rs, re) in refs {
        let mut hit = false;
        for &(ss, se) in candidates {
            let shifted_start = ss.saturating_add(delta_ms);
            let shifted_end = se.saturating_add(delta_ms);
            if shifted_start.saturating_sub(rs).abs() > START_SLACK_MS {
                continue;
            }
            let overlap = shifted_end.min(re) - shifted_start.max(rs);
            if overlap <= 0 {
                continue;
            }
            let min_len = (re - rs).min(shifted_end - shifted_start);
            if min_len <= 0 {
                continue;
            }
            if overlap as f64 / min_len as f64 >= MATCH_OVERLAP {
                hit = true;
                break;
            }
        }
        if hit {
            matched += 1;
            first.get_or_insert(rs);
            last = Some(rs);
        }
    }
    let (first, last) = (first?, last?);
    Some((matched, last.saturating_sub(first)))
}

#[cfg(test)]
mod tests {
    use super::*;

    const S: i64 = 1000;

    fn cues(starts: &[i64], durs: &[i64], shift_ms: i64) -> Vec<(i64, i64)> {
        starts.iter().zip(durs).map(|(&s, &d)| (s + shift_ms, s + d + shift_ms)).collect()
    }

    fn sample() -> (Vec<(i64, i64)>, Vec<(i64, i64)>) {
        let starts = [11, 18, 26, 33, 41, 49, 58, 66].map(|s| s * S);
        let durs = [2100, 1800, 3200, 2400, 1900, 2700, 2200, 2600];
        (cues(&starts, &durs, 0), cues(&starts, &durs, 2300))
    }

    #[test]
    fn ass_script_spans_parse_standard_and_custom_field_order() {
        let script = b"[Events]\nFormat: Layer, Start, End, Style, Text\n\
            Dialogue: 0,0:00:01.50,0:00:03.25,Default,hello\n\
            Dialogue: 0,1:02:03.45,1:02:04.00,Default,comma,inside\n\
            Comment: 0,0:00:05.00,0:00:06.00,Default,ignored\n";
        assert_eq!(&*ass_timespans(script), &[(1500, 3250), (3_723_450, 3_724_000)]);
        let script = b"Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,ok\n";
        assert_eq!(&*ass_timespans(script), &[(1000, 2000)]);
        assert!(ass_timespans(b"not ass").is_empty());
    }

    #[test]
    fn a_shifted_sidecar_aligns_to_the_embedded_reference() {
        let (reference, sidecar) = sample();
        let tracks = vec![(0, reference)];
        let decision = choose_alignment(&tracks, &sidecar).expect("eight confident cues align");
        assert_eq!(decision.delta_ms, -2300);
        assert_eq!(decision.matched, 8);
        assert_eq!(-decision.delta_ms, 2300, "the sidecar is drawn 2.3 s later");
    }

    #[test]
    fn a_drifting_sidecar_aligns_with_a_linear_rate_correction() {
        let rate_ppm = 40_000i64;
        let b = 1.0 + rate_ppm as f64 / 1_000_000.0;
        let anchor_ms = 300_000i64;
        let offset_at_anchor = -2_300i64;
        let starts: Vec<i64> = (0..14).map(|i| 60_000 + i * 37_000).collect();
        let durs = [2_100, 1_800, 3_200, 2_400, 1_900, 2_700, 2_200, 2_600];
        let reference: Vec<(i64, i64)> = starts
            .iter()
            .enumerate()
            .map(|(i, &s)| (s, s + durs[i % durs.len()]))
            .collect();
        let sidecar: Vec<(i64, i64)> = reference
            .iter()
            .map(|&(rs, re)| {
                let ss = (anchor_ms as f64
                    + (rs - anchor_ms - offset_at_anchor) as f64 / b)
                    .round() as i64;
                let duration = ((re - rs) as f64 / b).round() as i64;
                (ss, ss + duration)
            })
            .collect();
        let decision = choose_alignment(&[(0, reference)], &sidecar)
            .expect("a linear drift is detected when no constant shift fits");
        assert!(
            (decision.rate_ppm - rate_ppm as i32).abs() <= 1_000,
            "rate {} vs {rate_ppm}",
            decision.rate_ppm
        );
        let expected_local = offset_at_anchor as f64
            + (b - 1.0) * (decision.anchor_ms - anchor_ms) as f64;
        assert!(
            (decision.delta_ms as f64 - expected_local).abs() <= 25.0,
            "offset {} vs {expected_local} at anchor {}",
            decision.delta_ms,
            decision.anchor_ms
        );
        assert!(decision.matched >= MIN_MATCHED);
    }

    #[test]
    fn a_reference_prefix_of_the_sidecar_is_enough() {
        let (reference, mut sidecar) = sample();
        sidecar.extend(cues(&[90 * S, 98 * S, 106 * S], &[2000, 2500, 1800], 2300));
        let tracks = vec![(3, reference)];
        let decision = choose_alignment(&tracks, &sidecar).expect("the observed prefix aligns");
        assert_eq!(decision.delta_ms, -2300);
    }

    #[test]
    fn no_embedded_cues_or_too_few_does_nothing() {
        let (_, sidecar) = sample();
        assert_eq!(choose_alignment(&[], &sidecar), None);
        let (reference, _) = sample();
        let tracks = vec![(0, reference[..7].to_vec())];
        assert_eq!(choose_alignment(&tracks, &sidecar), None, "seven cues are not enough");
    }

    #[test]
    fn a_short_or_sparse_match_is_refused() {
        let (reference, sidecar) = sample();
        // Seven of eight cues match: below the minimum matched count.
        assert_eq!(choose_alignment(&[(0, reference.clone())], &sidecar[..7]), None);
        // Eight of eleven cues match: below the 80% reference-match ratio.
        let mut longer = reference;
        longer.extend(cues(&[90 * S, 98 * S, 106 * S], &[2000, 2500, 1800], 0));
        assert_eq!(choose_alignment(&[(0, longer)], &sidecar), None);
    }

    #[test]
    fn an_unrelated_sidecar_is_refused() {
        let (reference, _) = sample();
        let other = cues(&[1300, 77_000, 190_000, 310_000, 420_000], &[1500, 1200, 2600, 900, 1800], 0);
        let tracks = vec![(0, reference)];
        assert_eq!(choose_alignment(&tracks, &other), None);
    }

    #[test]
    fn a_shift_beyond_the_offset_range_is_refused() {
        let (reference, _) = sample();
        let starts = [11, 18, 26, 33, 41, 49, 58, 66].map(|s| s * S);
        let shifted = cues(&starts, &[2100, 1800, 3200, 2400, 1900, 2700, 2200, 2600], 120_000);
        let tracks = vec![(0, reference)];
        assert_eq!(choose_alignment(&tracks, &shifted), None);
    }

    #[test]
    fn the_best_matching_embedded_track_wins_over_a_different_language_or_forced_track() {
        let (reference, sidecar) = sample();
        let unrelated: Vec<(i64, i64)> = reference.iter().map(|&(s, e)| (s + 40 * S, e + 40 * S)).collect();
        let tracks = vec![(0, unrelated), (2, reference)];
        let decision = choose_alignment(&tracks, &sidecar).unwrap();
        assert_eq!(decision.track, 2);
    }

    fn sample_decision() -> Decision {
        Decision {
            track: 0,
            delta_ms: 2300,
            rate_ppm: 0,
            anchor_ms: 0,
            matched: 8,
            refs: 8,
            candidates: 8,
            coverage_ms: 55_000,
        }
    }

    #[test]
    fn state_transitions_clear_and_keep_the_shift_as_documented() {
        let _g = plx_base::testlock::serial();
        reset();
        crate::player::set_subtitle_offset(0);
        crate::player::clear_subtitle_drift();
        select_sidecar(42);
        sidecar_loaded(42, ass_timespans(
            b"[Events]\nDialogue: 0,0:00:13.30,0:00:15.40,Default,,0,0,0,,a\n",
        ));
        assert_eq!(crate::player::subtitle_offset_ms(), 0);
        let generation = state().generation;
        publish(generation, Some(sample_decision()));
        assert_eq!(crate::player::subtitle_offset_ms(), 2300);
        assert!(!crate::player::subtitle_timing().is_original());
        assert!(crate::player::take_pending_subtitle_timing().is_some());

        // Picking the same sidecar again is a no-op: the applied shift survives.
        select_sidecar(42);
        assert_eq!(crate::player::subtitle_offset_ms(), 2300);

        // Picking a different sidecar clears the auto shift.
        select_sidecar(43);
        assert_eq!(crate::player::subtitle_offset_ms(), 0);
        assert!(crate::player::subtitle_timing().is_original());
        assert!(crate::player::take_pending_subtitle_timing().is_none());

        // Deselecting clears a shift that this module applied.
        sidecar_loaded(43, ass_timespans(
            b"[Events]\nDialogue: 0,0:00:13.30,0:00:15.40,Default,,0,0,0,,a\n",
        ));
        let generation = state().generation;
        publish(generation, Some(sample_decision()));
        assert_eq!(crate::player::subtitle_offset_ms(), 2300);
        deselect_sidecar();
        assert_eq!(crate::player::subtitle_offset_ms(), 0);
        assert!(!state().applied);

        // A new item's reset clears it too.
        select_sidecar(44);
        sidecar_loaded(44, ass_timespans(
            b"[Events]\nDialogue: 0,0:00:13.30,0:00:15.40,Default,,0,0,0,,a\n",
        ));
        let generation = state().generation;
        publish(generation, Some(sample_decision()));
        assert_eq!(crate::player::subtitle_offset_ms(), 2300);
        reset();
        assert_eq!(crate::player::subtitle_offset_ms(), 0);
        assert!(crate::player::subtitle_timing().is_original());
    }

    #[test]
    fn a_manual_timing_offset_suppresses_auto_sync() {
        let _g = plx_base::testlock::serial();
        reset();
        crate::player::set_subtitle_offset(0);
        select_sidecar(50);
        {
            let mut st = state();
            st.sidecar = Some(Arc::from(vec![(13_300, 15_400)]));
            let set = st.refs.entry(0).or_default();
            for i in 0..MIN_REF_SPANS {
                set.insert((i as i64 * 5_000, i as i64 * 5_000 + 1_800));
            }
        }
        assert!(snapshot().is_some(), "with no manual timing the job is queued");
        crate::player::set_subtitle_offset(500);
        assert!(snapshot().is_none(), "a remembered manual offset suppresses auto-sync");
        crate::player::set_subtitle_offset(0);
        assert!(snapshot().is_some());
        deselect_sidecar();
        crate::player::set_subtitle_offset(0);
        reset();
    }

    #[test]
    fn the_reference_window_drops_cues_far_outside_it() {
        let _g = plx_base::testlock::serial();
        reset();
        crate::player::set_subtitle_offset(0);
        note_embedded_cue(0, 10_000_000_000, 11_000_000_000);
        note_embedded_cue(0, 10_000_000_000 + (REF_AGE_MS + 10_000) * 1_000_000, 11_000_000_000 + (REF_AGE_MS + 10_000) * 1_000_000);
        let set = state().refs.get(&0).cloned().unwrap();
        assert!(!set.contains(&(10_000, 11_000)), "a cue older than the window is dropped");
        reset();
    }

    fn ass_clock(ms: i64) -> String {
        format!(
            "{}:{:02}:{:02}.{:02}",
            ms / 3_600_000,
            ms / 60_000 % 60,
            ms / 1000 % 60,
            ms / 10 % 100
        )
    }

    fn ass_script(spans: &[(i64, i64)]) -> String {
        let mut script = String::from("[Script Info]\nScriptType: v4.00+\n[Events]\n");
        for &(start, end) in spans {
            script.push_str(&format!(
                "Dialogue: 0,{},{},Default,,0,0,0,,line\n",
                ass_clock(start),
                ass_clock(end)
            ));
        }
        script
    }

    fn wait_for_offset(expected: i64) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while crate::player::subtitle_offset_ms() != expected
            && std::time::Instant::now() < deadline
        {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(crate::player::subtitle_offset_ms(), expected);
    }

    /// The worker end to end through the sidecar registry: a loaded sidecar shifted +2.3 s against
    /// the embedded cues observed by the demuxer gets the correcting timing value (visible to the
    /// viewer), a different sidecar pick re-aligns and updates it, and deselecting clears it. No
    /// embedded cue means no alignment.
    #[test]
    fn a_loaded_sidecar_aligns_once_the_demuxer_observes_enough_embedded_cues() {
        let _g = plx_base::testlock::serial();
        reset();
        super::super::sidecar::reset();
        crate::player::set_subtitle_offset(0);
        let (reference, sidecar) = sample();
        super::super::sidecar::select_loaded_for_test(77, ass_script(&sidecar).as_bytes());
        assert_eq!(crate::player::subtitle_offset_ms(), 0);
        for &(start, end) in &reference {
            note_embedded_cue(0, start * 1_000_000, end * 1_000_000);
        }
        wait_for_offset(-2300);

        // Picking another sidecar re-arms alignment from the retained reference cues and shows
        // the new value in the same timing setting.
        let starts = [11, 18, 26, 33, 41, 49, 58, 66].map(|s| s * S);
        let durs = [2100, 1800, 3200, 2400, 1900, 2700, 2200, 2600];
        let second = cues(&starts, &durs, 1000);
        super::super::sidecar::select_loaded_for_test(78, ass_script(&second).as_bytes());
        wait_for_offset(-1000);

        super::super::sidecar::deselect();
        assert_eq!(crate::player::subtitle_offset_ms(), 0, "deselecting clears the automatic value");
        super::super::sidecar::reset();
        crate::player::set_subtitle_offset(0);
    }
}
