//! `Range` and `If-Range` handling for one representation (RFC 9110 §14).

/// What to send for a GET.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RangeReq {
    /// 200 with the whole body (no Range, an ignored Range, or ranges that do not
    /// coalesce into one).
    Full,
    /// 206 with bytes `start..=end`.
    Partial { start: u64, end: u64 },
    /// 416: no requested range overlaps the representation.
    Unsatisfiable,
}

/// Parse a `Range` header value for a representation of `len` bytes.
///
/// Syntax errors make the header ignored (RFC 9110 §14.2: a server MAY ignore it),
/// so the client gets the full body rather than an error. Several ranges are merged
/// when they overlap or touch; otherwise the full body is sent with 200.
pub fn parse(header: &str, len: u64) -> RangeReq {
    // Range units are case-insensitive (RFC 9110 §14.1).
    let header = header.trim();
    let Some(spec) = header
        .get(..6)
        .filter(|unit| unit.eq_ignore_ascii_case("bytes="))
        .map(|_| &header[6..])
    else {
        return RangeReq::Full;
    };
    let mut ranges: Vec<(u64, u64)> = Vec::new();
    let mut any = false;
    for part in spec.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        any = true;
        let Some((a, b)) = part.split_once('-') else {
            return RangeReq::Full;
        };
        let (a, b) = (a.trim(), b.trim());
        let r = if a.is_empty() {
            // Suffix: the last `n` bytes.
            let Ok(n) = b.parse::<u64>() else {
                return RangeReq::Full;
            };
            if n == 0 || len == 0 {
                continue;
            }
            (len.saturating_sub(n), len - 1)
        } else {
            let Ok(start) = a.parse::<u64>() else {
                return RangeReq::Full;
            };
            let end = if b.is_empty() {
                u64::MAX
            } else {
                match b.parse::<u64>() {
                    Ok(e) if e >= start => e,
                    _ => return RangeReq::Full,
                }
            };
            if start >= len {
                continue;
            }
            (start, end.min(len - 1))
        };
        ranges.push(r);
    }
    if !any {
        return RangeReq::Full;
    }
    if ranges.is_empty() {
        return RangeReq::Unsatisfiable;
    }
    ranges.sort_unstable();
    let (mut start, mut end) = ranges[0];
    for &(s, e) in &ranges[1..] {
        if s > end.saturating_add(1) {
            return RangeReq::Full;
        }
        end = end.max(e);
    }
    start = start.min(end);
    RangeReq::Partial { start, end }
}

/// Whether a `Range` should be honoured given `If-Range` (RFC 9110 §13.1.5): only if
/// the validator is our strong ETag. A date validator never matches (we send no
/// Last-Modified), so the full body is sent.
pub fn if_range_allows(if_range: Option<&str>, etag: &str) -> bool {
    match if_range {
        None => true,
        Some(v) => v.trim() == etag,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn p(s: u64, e: u64) -> RangeReq {
        RangeReq::Partial { start: s, end: e }
    }

    #[test]
    fn range_rfc9110_examples() {
        // RFC 9110 §14.1.2, for a 10000-byte representation.
        assert_eq!(parse("bytes=0-499", 10000), p(0, 499));
        assert_eq!(parse("bytes=500-999", 10000), p(500, 999));
        assert_eq!(parse("bytes=-500", 10000), p(9500, 9999));
        assert_eq!(parse("bytes=9500-", 10000), p(9500, 9999));
        assert_eq!(parse("bytes=0-0,-1", 10000), RangeReq::Full);
        assert_eq!(
            parse("bytes= 0-999, 4500-5499, -1000", 10000),
            RangeReq::Full
        );
        assert_eq!(parse("bytes=500-600,601-999", 10000), p(500, 999));
        assert_eq!(parse("bytes=500-700,601-999", 10000), p(500, 999));
    }

    #[test]
    fn the_unit_is_case_insensitive() {
        assert_eq!(parse("Bytes=0-499", 10000), p(0, 499));
        assert_eq!(parse("BYTES=-500", 10000), p(9500, 9999));
        assert_eq!(parse("items=0-499", 10000), RangeReq::Full);
        assert_eq!(parse("byte", 10000), RangeReq::Full);
        assert_eq!(parse("bytés=0-1", 10000), RangeReq::Full);
    }

    #[test]
    fn edges() {
        assert_eq!(parse("bytes=0-", 0), RangeReq::Unsatisfiable);
        assert_eq!(parse("bytes=10000-", 10000), RangeReq::Unsatisfiable);
        assert_eq!(parse("bytes=-0", 10), RangeReq::Unsatisfiable);
        assert_eq!(parse("bytes=-20", 10), p(0, 9));
        assert_eq!(parse("bytes=5-1000000", 10), p(5, 9));
        assert_eq!(parse("bytes=5-4", 10), RangeReq::Full, "invalid: ignored");
        assert_eq!(parse("items=0-1", 10), RangeReq::Full);
        assert_eq!(parse("bytes=x-1", 10), RangeReq::Full);
        assert_eq!(parse("bytes=", 10), RangeReq::Full);
        assert_eq!(
            parse("bytes=20-30,2-3", 10),
            p(2, 3),
            "unsatisfiable parts dropped"
        );
    }

    #[test]
    fn multirange_coalesce_or_200() {
        assert_eq!(parse("bytes=0-9,10-19", 100), p(0, 19), "adjacent");
        assert_eq!(
            parse("bytes=10-19,0-12", 100),
            p(0, 19),
            "overlapping, out of order"
        );
        assert_eq!(parse("bytes=0-9,11-19", 100), RangeReq::Full, "gap");
    }

    /// The committed seeds of the `range` fuzz target (an 8-byte little-endian
    /// length, then the header) parse as their names say.
    #[test]
    fn fuzz_seeds_parse_as_named() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fuzz/seeds/range");
        let expected = [
            ("simple", p(0, 99)),
            ("open_ended", p(500, 999)),
            ("suffix", p(800, 999)),
            ("merged", p(0, 30)),
            ("disjoint", RangeReq::Full),
            ("unsatisfiable", RangeReq::Unsatisfiable),
            ("inverted", RangeReq::Full),
            ("empty_body", RangeReq::Unsatisfiable),
            ("huge", p(u64::MAX - 1, u64::MAX - 1)),
            ("other_unit", RangeReq::Full),
            ("mixed_case_unsatisfiable", RangeReq::Unsatisfiable),
        ];
        for (name, want) in expected {
            let seed = std::fs::read(dir.join(name)).unwrap_or_default();
            let Some((len, header)) = seed.split_first_chunk::<8>() else {
                panic!("{name}: missing seed");
            };
            let header = std::str::from_utf8(header).unwrap_or_default();
            assert_eq!(parse(header, u64::from_le_bytes(*len)), want, "{name}");
        }
    }

    #[test]
    fn if_range_etag() {
        let etag = "\"abc-0-10\"";
        assert!(if_range_allows(None, etag));
        assert!(if_range_allows(Some("\"abc-0-10\""), etag));
        assert!(!if_range_allows(Some("\"other\""), etag));
        assert!(!if_range_allows(
            Some("Wed, 21 Oct 2015 07:28:00 GMT"),
            etag
        ));
    }

    proptest! {
        #[test]
        fn range_malformed_never_panics(s in ".{0,64}", len in 0u64..u64::MAX) {
            match parse(&s, len) {
                RangeReq::Partial { start, end } => {
                    prop_assert!(start <= end && end < len);
                }
                RangeReq::Full | RangeReq::Unsatisfiable => {}
            }
        }

        #[test]
        fn range_bytes_prefix_never_panics(s in "bytes=[0-9,\\- ]{0,40}", len in 0u64..1_000_000) {
            if let RangeReq::Partial { start, end } = parse(&s, len) {
                prop_assert!(start <= end && end < len);
            }
        }
    }
}
