//! HEVC (H.265) Annex-B access units: the twin of `play_feed::ff`'s H.264 framer.
//!
//! A segment carries NAL units behind start codes. The first unit of a random-access segment
//! starts at an IRAP (BLA/IDR/CRA, NAL types 16–23), and a tuner cut may repeat none of the
//! parameter sets. The sets are cached per playlist and prepended in front of an IRAP that lacks
//! them, exactly as the H.264 framer does for SPS/PPS.

/// VPS/SPS/PPS kept across the segments of one playlist.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct HevcParamSets {
    pub vps: Vec<u8>,
    pub sps: Vec<u8>,
    pub pps: Vec<u8>,
}

pub const IRAP_WITHOUT_VPS: &str = "HEVC IRAP has no in-band or cached VPS";
pub const IRAP_WITHOUT_SPS: &str = "HEVC IRAP has no in-band or cached SPS";
pub const IRAP_WITHOUT_PPS: &str = "HEVC IRAP has no in-band or cached PPS";

/// Find the next Annex-B start code at or after `from`: `(offset, prefix_len)`.
fn annexb_start(data: &[u8], from: usize) -> Option<(usize, usize)> {
    let mut i = from;
    while i + 3 <= data.len() {
        if data[i..].starts_with(&[0, 0, 1]) {
            return Some((i, 3));
        }
        if i + 4 <= data.len() && data[i..].starts_with(&[0, 0, 0, 1]) {
            return Some((i, 4));
        }
        i += 1;
    }
    None
}

/// One HEVC access unit that already carries start codes (MPEG-TS). Caches VPS/SPS/PPS and
/// prepends whichever set is missing in front of an IRAP. `Ok(true)` means the unit is a
/// random-access point.
pub fn access_unit(
    data: &[u8],
    params: &mut HevcParamSets,
    out: &mut Vec<u8>,
) -> Result<bool, &'static str> {
    out.clear();
    let Some((first, _)) = annexb_start(data, 0) else {
        return Err("HEVC packet is not Annex-B");
    };
    if first != 0 {
        return Err("bytes precede the first Annex-B start code");
    }

    let mut cursor = 0;
    let mut is_key = false;
    let mut has_vps = false;
    let mut has_sps = false;
    let mut has_pps = false;
    while let Some((start, prefix)) = annexb_start(data, cursor) {
        let payload = start + prefix;
        if payload >= data.len() {
            return Err("empty Annex-B NAL");
        }
        let end = annexb_start(data, payload).map_or(data.len(), |(next, _)| next);
        if payload + 2 > end {
            cursor = end;
            if cursor >= data.len() {
                break;
            }
            continue;
        }
        // H.265 NAL header: forbidden(1) nal_unit_type(6) nuh_layer_id(6) tid(3).
        let nal_type = (data[payload] >> 1) & 0x3f;
        match nal_type {
            16..=23 => is_key = true,
            32 => {
                store(&mut params.vps, &data[payload..end]);
                has_vps = true;
            }
            33 => {
                store(&mut params.sps, &data[payload..end]);
                has_sps = true;
            }
            34 => {
                store(&mut params.pps, &data[payload..end]);
                has_pps = true;
            }
            _ => {}
        }
        cursor = end;
        if cursor >= data.len() {
            break;
        }
    }

    if is_key {
        for (present, set, missing) in [
            (has_vps, &params.vps, IRAP_WITHOUT_VPS),
            (has_sps, &params.sps, IRAP_WITHOUT_SPS),
            (has_pps, &params.pps, IRAP_WITHOUT_PPS),
        ] {
            if !present {
                if set.is_empty() {
                    return Err(missing);
                }
                out.extend_from_slice(set);
            }
        }
    }
    out.extend_from_slice(data);
    Ok(is_key)
}

/// Store one parameter set as a start-code-prefixed Annex-B block, replacing the previous one.
fn store(slot: &mut Vec<u8>, nal: &[u8]) {
    slot.clear();
    slot.extend_from_slice(&[0, 0, 0, 1]);
    slot.extend_from_slice(nal);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn au(nals: &[&[u8]]) -> Vec<u8> {
        let mut out = Vec::new();
        for nal in nals {
            out.extend_from_slice(&[0, 0, 0, 1]);
            out.extend_from_slice(nal);
        }
        out
    }

    #[test]
    fn sets_are_cached_and_prepended_in_front_of_a_bare_irap() {
        let vps = &[0x40u8, 0x01, 0x0c, 0x01];
        let sps = &[0x42u8, 0x01, 0x01, 0x60];
        let pps = &[0x44u8, 0x01, 0xc0];
        let idr = &[0x26u8, 0x01, 0xaf];
        let trail = &[0x02u8, 0x01, 0xaa];
        let mut sets = HevcParamSets::default();
        let mut out = Vec::new();

        let full = au(&[vps, sps, pps, idr]);
        assert!(access_unit(&full, &mut sets, &mut out).unwrap());
        assert_eq!(out, full, "sets already present are not duplicated");

        let bare = au(&[idr]);
        assert!(access_unit(&bare, &mut sets, &mut out).unwrap());
        assert!(out.starts_with(&au(&[vps, sps, pps])), "cached sets go first");
        assert!(out.ends_with(&bare));

        assert!(!access_unit(&au(&[trail]), &mut sets, &mut out).unwrap());
    }

    #[test]
    fn an_irap_without_any_cached_sets_fails_closed() {
        let mut sets = HevcParamSets::default();
        let mut out = Vec::new();
        assert_eq!(access_unit(&au(&[&[0x26, 0x01, 0xaf]]), &mut sets, &mut out), Err(IRAP_WITHOUT_VPS));
        assert_eq!(access_unit(b"not annex b", &mut sets, &mut out), Err("HEVC packet is not Annex-B"));
    }
}
