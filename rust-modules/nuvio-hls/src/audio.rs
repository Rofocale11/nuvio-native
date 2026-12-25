//! AC-3 / E-AC-3 frame timing, used only when the demuxer gives a packet no duration.

/// An AC-3 / E-AC-3 frame's duration in nanoseconds. AC-3 frames are 1536 samples; an E-AC-3
/// syncframe is 256 × its `numblkscod` (1, 2, 3 or 6 blocks). `None` when the bytes are not a
/// syncframe or the rate is unknown.
pub fn frame_duration_ns(raw: &[u8], codec: &str, sample_rate: i32) -> Option<i64> {
    if sample_rate <= 0 || raw.len() < 6 || raw[0] != 0x0b || raw[1] != 0x77 {
        return None;
    }
    let blocks: i64 = if codec.eq_ignore_ascii_case("eac3") {
        // fscod(2) then either fscod2(2) or numblkscod(2), acmod(3), …
        let fscod = raw[4] >> 6;
        let numblkscod = if fscod == 3 { 3 } else { (raw[4] >> 4) & 0x03 };
        256 * match numblkscod {
            0 => 1,
            1 => 2,
            2 => 3,
            _ => 6,
        }
    } else {
        1536
    };
    Some(blocks.saturating_mul(1_000_000_000) / i64::from(sample_rate))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ac3_frames_are_1536_samples_and_eac3_frames_count_their_blocks() {
        let mut ac3 = vec![0x0b, 0x77, 0, 0, 0, 0];
        assert_eq!(frame_duration_ns(&ac3, "ac3", 48_000), Some(32_000_000));
        // fscod 0 (48 kHz) | numblkscod 3 (6 × 256 = 1536 samples).
        ac3[4] = 0x30;
        assert_eq!(frame_duration_ns(&ac3, "eac3", 48_000), Some(32_000_000));
        ac3[4] = 0x00;
        assert_eq!(frame_duration_ns(&ac3, "eac3", 48_000), Some(5_333_333));
        // fscod 3 means numblkscod 3 (6 blocks) regardless of bits 4..5.
        ac3[4] = 0xC0;
        assert_eq!(frame_duration_ns(&ac3, "eac3", 48_000), Some(32_000_000));
        assert_eq!(frame_duration_ns(&ac3, "EAC3", 48_000), Some(32_000_000), "codec name is case-insensitive");
        // 44.1 kHz rounding and an invalid rate.
        assert_eq!(frame_duration_ns(&ac3, "eac3", 44_100), Some(34_829_931));
        assert_eq!(frame_duration_ns(&ac3, "eac3", 0), None);
        assert_eq!(frame_duration_ns(&ac3, "eac3", -48_000), None);
        // Wrong syncword / short buffer.
        ac3[1] = 0x76;
        assert_eq!(frame_duration_ns(&ac3, "eac3", 48_000), None);
        assert_eq!(frame_duration_ns(&[0x0b, 0x77], "ac3", 48_000), None);
    }
}
