//! How much to buffer before a player starts (DESIGN §6): a fixed number of
//! seconds of media, or Auto, which sizes the buffer from the download rate
//! and the media rate. The engine's prebuffer and the simulator's players use
//! the same rule.

/// What a caller asks a prebuffer to hold before the player starts.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum BufferAsk {
    /// Seconds sized from the download rate against the media rate
    /// ([`AutoBuffer`]).
    Auto,
    /// This many seconds of media.
    Secs(f64),
}

impl From<f64> for BufferAsk {
    fn from(secs: f64) -> Self {
        Self::Secs(secs)
    }
}

/// The Auto rule: hold enough that playback can run `horizon_secs` without
/// a pause at the download rate measured so far, counting only
/// `supply_share` of it (rates swing), and never less than `min_secs` or
/// more than `max_secs`. A swarm well faster than the media needs only the
/// minimum; one slower than it needs the share of the horizon it falls
/// short: playing `h` seconds takes `h × media` bytes and brings
/// `h × download`, so the buffer covers `h × (1 − download / media)`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AutoBuffer {
    pub horizon_secs: f64,
    pub min_secs: f64,
    pub max_secs: f64,
    pub supply_share: f64,
}

impl Default for AutoBuffer {
    fn default() -> Self {
        // Tuned in the sim against a fixed 10 s (`sim_auto_buffer_tv`,
        // DESIGN §6): a 60 s horizon waited 3 s longer on a cold 4K start for
        // nothing; counting all of the download stalled the slow swarm.
        Self {
            horizon_secs: 40.0,
            min_secs: 3.0,
            max_secs: 30.0,
            supply_share: 0.9,
        }
    }
}

impl AutoBuffer {
    /// Seconds of media to hold before the player starts, at media rate
    /// `media_bps` and download rate `download_bps` (bytes/s). None while
    /// the media rate is unknown.
    pub fn secs(&self, media_bps: Option<f64>, download_bps: f64) -> Option<f64> {
        let media = media_bps.filter(|m| m.is_finite() && *m > 0.0)?;
        let supply = if download_bps.is_finite() {
            download_bps.max(0.0) * self.supply_share
        } else {
            0.0
        };
        let short = (1.0 - supply / media).max(0.0);
        Some(
            (self.horizon_secs * short)
                .max(self.min_secs)
                .min(self.max_secs.max(self.min_secs)),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auto_buffer_follows_the_shortfall() {
        let a = AutoBuffer::default();
        // Unknown media rate: no answer.
        assert_eq!(a.secs(None, 5e6), None);
        assert_eq!(a.secs(Some(0.0), 5e6), None);
        // Nothing arriving yet: the most.
        assert_eq!(a.secs(Some(8e6), 0.0), Some(30.0));
        // A swarm well faster than the media: the least.
        assert_eq!(a.secs(Some(8e6), 20e6), Some(3.0));
        assert_eq!(a.secs(Some(8e6), 10e6), Some(3.0));
        // 0.9 x 8 MB/s against 8 MB/s: 10% short of 40 s.
        let s = a.secs(Some(8e6), 8e6).unwrap();
        assert!((s - 4.0).abs() < 1e-9, "{s}");
        // 0.9 x 5 against 8: 43.75% short.
        let s = a.secs(Some(8e6), 5e6).unwrap();
        assert!((s - 17.5).abs() < 1e-9, "{s}");
        // Under a quarter of the media rate: capped.
        assert_eq!(a.secs(Some(8e6), 2e6), Some(30.0));
        assert_eq!(a.secs(Some(8e6), f64::NAN), Some(30.0));
    }
}
