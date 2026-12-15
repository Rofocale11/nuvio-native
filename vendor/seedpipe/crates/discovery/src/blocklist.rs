//! An IP blocklist: address ranges no peer connection may use, in either
//! direction. Stored as sorted, merged ranges, so a lookup is a binary search
//! and a list of a few hundred thousand ranges takes a few MiB.
//!
//! Accepted lines, one range each (others are counted and skipped):
//! - P2P / PeerGuardian text: `description:1.2.3.0-1.2.3.255`
//! - eMule DAT: `001.002.003.000 - 001.002.003.255 , 000 , description`; ranges
//!   with an access level above 127 are allowed, so they are skipped
//! - a CIDR block `1.2.3.0/24` or a single address, IPv4 or IPv6
//!
//! Blank lines and lines starting with `#` or `//` are ignored. Compressed lists
//! must be unpacked first.

use std::{
    io::{self, BufRead},
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    path::Path,
};

#[derive(Debug, Default)]
pub struct Blocklist {
    v4: Vec<(u32, u32)>,
    v6: Vec<(u128, u128)>,
}

/// What [`Blocklist::parse`] read.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ParseReport {
    /// Lines that held a blocked range.
    pub ranges: usize,
    /// Lines that were neither a range, a comment nor blank.
    pub skipped: usize,
}

impl Blocklist {
    /// Read and merge a list file.
    pub fn load(path: &Path) -> io::Result<(Self, ParseReport)> {
        Self::parse(io::BufReader::new(std::fs::File::open(path)?))
    }

    pub fn parse(input: impl BufRead) -> io::Result<(Self, ParseReport)> {
        let mut list = Self::default();
        let mut report = ParseReport::default();
        for line in input.split(b'\n') {
            let line = line?;
            let line = String::from_utf8_lossy(&line);
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') || line.starts_with("//") {
                continue;
            }
            match parse_line(line) {
                Some(Line::Range(first, last)) => {
                    report.ranges += 1;
                    list.push(first, last);
                }
                Some(Line::Allowed) => {}
                None => report.skipped += 1,
            }
        }
        merge(&mut list.v4);
        merge(&mut list.v6);
        list.v4.shrink_to_fit();
        list.v6.shrink_to_fit();
        Ok((list, report))
    }

    fn push(&mut self, first: IpAddr, last: IpAddr) {
        match (canonical(first), canonical(last)) {
            (IpAddr::V4(a), IpAddr::V4(b)) => {
                let (a, b) = (u32::from(a), u32::from(b));
                self.v4.push((a.min(b), a.max(b)));
            }
            (IpAddr::V6(a), IpAddr::V6(b)) => {
                let (a, b) = (u128::from(a), u128::from(b));
                self.v6.push((a.min(b), a.max(b)));
            }
            _ => {}
        }
    }

    pub fn contains(&self, ip: IpAddr) -> bool {
        match canonical(ip) {
            IpAddr::V4(ip) => covers(&self.v4, u32::from(ip)),
            IpAddr::V6(ip) => covers(&self.v6, u128::from(ip)),
        }
    }

    /// Merged ranges held.
    pub fn len(&self) -> usize {
        self.v4.len() + self.v6.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// IPv4-mapped IPv6 addresses as IPv4, so one range covers both forms.
fn canonical(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(ip, IpAddr::V4),
        IpAddr::V4(_) => ip,
    }
}

fn covers<T: Ord + Copy>(ranges: &[(T, T)], ip: T) -> bool {
    // The last range starting at or before `ip`.
    let after = ranges.partition_point(|&(first, _)| first <= ip);
    after > 0 && ranges[after - 1].1 >= ip
}

/// Sort and join overlapping or adjacent ranges.
fn merge<T: Ord + Copy + Adjacent>(ranges: &mut Vec<(T, T)>) {
    ranges.sort_unstable();
    let mut out: Vec<(T, T)> = Vec::with_capacity(ranges.len());
    for &(first, last) in ranges.iter() {
        match out.last_mut() {
            Some(prev) if first <= prev.1 || prev.1.next() == Some(first) => {
                prev.1 = prev.1.max(last);
            }
            _ => out.push((first, last)),
        }
    }
    *ranges = out;
}

trait Adjacent: Sized {
    fn next(self) -> Option<Self>;
}

impl Adjacent for u32 {
    fn next(self) -> Option<Self> {
        self.checked_add(1)
    }
}

impl Adjacent for u128 {
    fn next(self) -> Option<Self> {
        self.checked_add(1)
    }
}

enum Line {
    Range(IpAddr, IpAddr),
    /// A DAT range whose access level allows it.
    Allowed,
}

fn parse_line(line: &str) -> Option<Line> {
    // DAT: "first - last , level , description".
    if let Some((range, rest)) = line.split_once(',')
        && let Some((first, last)) = range.split_once('-')
        && let (Some(first), Some(last)) = (address(first), address(last))
    {
        let level = rest.split(',').next().map(str::trim);
        return match level.map(str::parse::<u32>) {
            Some(Ok(level)) if level > 127 => Some(Line::Allowed),
            _ => Some(Line::Range(first, last)),
        };
    }
    // P2P: "description:first-last"; the description may hold colons, and the
    // range never does for IPv4. Only IPv4 ranges use this form.
    if let Some((_, range)) = line.rsplit_once(':')
        && let Some((first, last)) = range.split_once('-')
        && let (Some(first), Some(last)) = (address(first), address(last))
    {
        return Some(Line::Range(first, last));
    }
    if let Some((first, last)) = line.split_once('-') {
        return Some(Line::Range(address(first)?, address(last)?));
    }
    if let Some((base, bits)) = line.split_once('/') {
        let bits: u32 = bits.trim().parse().ok()?;
        return match address(base)? {
            IpAddr::V4(base) if bits <= 32 => {
                let mask = u32::MAX.checked_shr(bits).unwrap_or(0);
                let first = u32::from(base) & !mask;
                Some(Line::Range(
                    Ipv4Addr::from(first).into(),
                    Ipv4Addr::from(first | mask).into(),
                ))
            }
            IpAddr::V6(base) if bits <= 128 => {
                let mask = u128::MAX.checked_shr(bits).unwrap_or(0);
                let first = u128::from(base) & !mask;
                Some(Line::Range(
                    Ipv6Addr::from(first).into(),
                    Ipv6Addr::from(first | mask).into(),
                ))
            }
            _ => None,
        };
    }
    let ip = address(line)?;
    Some(Line::Range(ip, ip))
}

/// An address, allowing the zero-padded IPv4 octets DAT files use ("001.002.003.004").
fn address(text: &str) -> Option<IpAddr> {
    let text = text.trim();
    if let Ok(ip) = text.parse() {
        return Some(ip);
    }
    let mut octets = [0u8; 4];
    let mut parts = text.split('.');
    for octet in &mut octets {
        let part = parts.next()?;
        if part.is_empty() || part.len() > 3 || !part.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        *octet = part.parse().ok()?;
    }
    parts
        .next()
        .is_none()
        .then(|| IpAddr::V4(Ipv4Addr::from(octets)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(text: &str) -> IpAddr {
        text.parse().unwrap_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED))
    }

    fn parse(text: &str) -> (Blocklist, ParseReport) {
        Blocklist::parse(text.as_bytes()).unwrap_or_default()
    }

    #[test]
    fn reads_p2p_dat_cidr_and_single_addresses() {
        let (list, report) = parse(
            "# comment\n\
             \n\
             Some org, Inc: with colons:1.2.3.0-1.2.3.255\n\
             001.009.096.105 - 001.009.096.110 , 000 , DAT range\n\
             005.000.000.000 - 005.255.255.255 , 200 , allowed by level\n\
             10.0.0.0/8\n\
             192.0.2.7\n\
             2001:db8::/32\n\
             not a range\r\n",
        );
        assert_eq!(
            report,
            ParseReport {
                ranges: 5,
                skipped: 1
            }
        );
        for blocked in [
            "1.2.3.0",
            "1.2.3.255",
            "1.9.96.105",
            "1.9.96.110",
            "10.200.0.1",
            "192.0.2.7",
            "2001:db8:1::5",
            "::ffff:1.2.3.4",
        ] {
            assert!(list.contains(ip(blocked)), "{blocked}");
        }
        for allowed in [
            "1.2.4.0",
            "1.9.96.111",
            "5.1.1.1",
            "192.0.2.8",
            "2001:db9::1",
            "11.0.0.0",
        ] {
            assert!(!list.contains(ip(allowed)), "{allowed}");
        }
    }

    #[test]
    fn merges_overlapping_and_adjacent_ranges() {
        let (list, _) = parse(
            "a:1.0.0.10-1.0.0.20\nb:1.0.0.15-1.0.0.30\nc:1.0.0.31-1.0.0.40\nd:1.0.0.50-1.0.0.50\n\
             e:255.255.255.0-255.255.255.255\nf:0.0.0.0-0.0.0.0\n",
        );
        assert_eq!(
            list.v4,
            vec![
                (0, 0),
                (0x0100_000a, 0x0100_0028),
                (0x0100_0032, 0x0100_0032),
                (0xffff_ff00, u32::MAX)
            ]
        );
        assert!(list.contains(ip("255.255.255.255")));
        assert!(!list.contains(ip("1.0.0.41")));
        assert!(!list.contains(ip("0.0.0.1")));
    }

    #[test]
    fn an_empty_list_blocks_nothing() {
        let (list, report) = parse("");
        assert!(list.is_empty());
        assert_eq!(report, ParseReport::default());
        assert!(!list.contains(ip("1.2.3.4")));
    }
}
