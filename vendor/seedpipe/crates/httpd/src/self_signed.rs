//! A self-signed certificate for the HTTPS listener (DESIGN §11, "Pairing"),
//! so a LAN daemon can take its token over TLS without a CA. Clients cannot
//! verify it by name; they pin its SHA-256 fingerprint instead, which `serve`
//! prints and puts in the pairing QR code.
//!
//! The certificate is a minimal X.509 v3 one built here with `ring` (already
//! linked for TLS): an ECDSA P-256 key, `CN=seedpipe`, the given addresses,
//! loopback and `localhost` as subject alternative names, server
//! authentication only, and 820 days of validity (Apple platforms refuse TLS
//! certificates valid longer than 825 days). With a directory it is kept there
//! as two PEM files and made again when it would expire within 30 days, when
//! it does not name every given address (the LAN address moved), or when the
//! files do not load as a matching certificate and key.

use std::{
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    path::Path,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use ring::{
    rand::SystemRandom,
    signature::{ECDSA_P256_SHA256_ASN1_SIGNING, EcdsaKeyPair, KeyPair},
};
use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};

/// The certificate file in the state directory.
pub const SELF_SIGNED_CERT_FILE: &str = "self-signed-cert.pem";
/// Its private key, readable by the owner only.
pub const SELF_SIGNED_KEY_FILE: &str = "self-signed-key.pem";

const VALIDITY: Duration = Duration::from_secs(820 * 86_400);
/// A kept certificate is replaced when it would expire this soon.
const RENEW_BEFORE: Duration = Duration::from_secs(30 * 86_400);
/// `notBefore` lies this far back, for clients whose clock is behind.
const BACKDATE: Duration = Duration::from_secs(3_600);

/// The HTTPS listener's self-signed certificate.
pub struct SelfSigned {
    pub acceptor: tokio_rustls::TlsAcceptor,
    /// SHA-256 of the certificate's DER: what clients pin.
    pub fingerprint: [u8; 32],
    /// Whether this start made a new certificate (and so a new fingerprint).
    pub created: bool,
}

/// The certificate kept in `dir`, or a new one for `ips` (kept there when
/// `dir` is given). `ips` should hold the addresses clients use; loopback and
/// `localhost` are always included, unspecified addresses skipped.
pub fn self_signed(dir: Option<&Path>, ips: &[IpAddr]) -> io::Result<SelfSigned> {
    let now = SystemTime::now();
    let renew = (now + RENEW_BEFORE)
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs());
    // rustls refuses a key that does not match the certificate.
    if let Some(dir) = dir
        && let Some((cert, key)) = load(dir)
        && not_after(&cert).is_some_and(|end| end > renew)
        && names_all(&cert, ips)
        && let Ok(kept) = finish(cert, key, false)
    {
        return Ok(kept);
    }
    let (cert, key) = generate(ips, now)?;
    if let Some(dir) = dir {
        write(
            &dir.join(SELF_SIGNED_KEY_FILE),
            &pem("PRIVATE KEY", &key),
            true,
        )?;
        write(
            &dir.join(SELF_SIGNED_CERT_FILE),
            &pem("CERTIFICATE", &cert),
            false,
        )?;
    }
    finish(cert, key, true)
}

/// A fingerprint as lowercase hex, as the pairing QR code carries it.
pub fn fingerprint_hex(fingerprint: &[u8; 32]) -> String {
    hex::encode(fingerprint)
}

/// A fingerprint as browsers and `openssl x509 -fingerprint -sha256` show
/// it: uppercase byte pairs joined by colons.
pub fn fingerprint_colons(fingerprint: &[u8; 32]) -> String {
    let pairs: Vec<String> = fingerprint.iter().map(|b| format!("{b:02X}")).collect();
    pairs.join(":")
}

fn finish(cert: Vec<u8>, key: Vec<u8>, created: bool) -> io::Result<SelfSigned> {
    let digest = ring::digest::digest(&ring::digest::SHA256, &cert);
    let mut fingerprint = [0u8; 32];
    fingerprint.copy_from_slice(digest.as_ref());
    let acceptor = crate::tls_acceptor_der(
        vec![CertificateDer::from(cert)],
        PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key)),
    )?;
    Ok(SelfSigned {
        acceptor,
        fingerprint,
        created,
    })
}

/// Whether `cert` carries an `iPAddress` alternative name for each of `ips`
/// (unspecified ones aside). It looks for the name's encoding in the DER,
/// which a certificate built here holds only in its alternative names (a
/// chance match elsewhere needs the same 6 or 18 bytes).
fn names_all(cert: &[u8], ips: &[IpAddr]) -> bool {
    ips.iter().filter(|ip| !ip.is_unspecified()).all(|ip| {
        let mut name = vec![IP_ADDRESS];
        match ip {
            IpAddr::V4(ip) => {
                name.push(4);
                name.extend(ip.octets());
            }
            IpAddr::V6(ip) => {
                name.push(16);
                name.extend(ip.octets());
            }
        }
        cert.windows(name.len()).any(|window| window == name)
    })
}

fn load(dir: &Path) -> Option<(Vec<u8>, Vec<u8>)> {
    use tokio_rustls::rustls::pki_types::pem::PemObject;
    let cert = CertificateDer::from_pem_file(dir.join(SELF_SIGNED_CERT_FILE)).ok()?;
    let key = PrivatePkcs8KeyDer::from_pem_file(dir.join(SELF_SIGNED_KEY_FILE)).ok()?;
    Some((cert.to_vec(), key.secret_pkcs8_der().to_vec()))
}

/// A certificate's `notAfter` in Unix seconds (see [`validity`]).
fn not_after(cert: &[u8]) -> Option<u64> {
    validity(cert).map(|(_, end)| end)
}

/// A certificate's `notBefore` and `notAfter` in Unix seconds; `None` unless
/// `cert` is laid out as RFC 5280 says, as far as reading those fields goes.
pub(crate) fn validity(cert: &[u8]) -> Option<(u64, u64)> {
    let (cert, _) = read(cert, SEQUENCE)?;
    let (tbs, _) = read(cert, SEQUENCE)?;
    let rest = match read(tbs, VERSION_TAG) {
        Some((_, rest)) => rest,
        None => tbs,
    };
    let (_, rest) = read(rest, INTEGER)?;
    let (_, rest) = read(rest, SEQUENCE)?;
    let (_, rest) = read(rest, SEQUENCE)?;
    let (validity, _) = read(rest, SEQUENCE)?;
    let (start, rest) = read_time(validity)?;
    let (end, _) = read_time(rest)?;
    Some((start, end))
}

/// The time (RFC 5280 §4.1.2.5) that starts `input` in Unix seconds, and what
/// follows it.
fn read_time(input: &[u8]) -> Option<(u64, &[u8])> {
    let (year, text, rest) = match read(input, UTC_TIME) {
        Some((text, rest)) => {
            let yy = digits(text.get(..2)?)?;
            (
                if yy < 50 { 2000 + yy } else { 1900 + yy },
                text.get(2..)?,
                rest,
            )
        }
        None => {
            let (text, rest) = read(input, GENERALIZED_TIME)?;
            (digits(text.get(..4)?)?, text.get(4..)?, rest)
        }
    };
    if text.len() != 11 || text[10] != b'Z' {
        return None;
    }
    let field = |at: usize| digits(&text[at..at + 2]);
    let days = days_from_civil(year, field(0)?, field(2)?)?;
    let secs = days * 86_400 + field(4)? * 3_600 + field(6)? * 60 + field(8)?;
    Some((secs, rest))
}

/// The content of the DER TLV of `tag` that starts `input`, and what follows.
fn read(input: &[u8], tag: u8) -> Option<(&[u8], &[u8])> {
    if *input.first()? != tag {
        return None;
    }
    let (len, start) = match *input.get(1)? {
        short @ 0..=0x7f => (usize::from(short), 2),
        0x81 => (usize::from(*input.get(2)?), 3),
        0x82 => (
            usize::from(u16::from_be_bytes([*input.get(2)?, *input.get(3)?])),
            4,
        ),
        _ => return None,
    };
    let end = len.checked_add(start)?;
    Some((input.get(start..end)?, input.get(end..)?))
}

fn digits(text: &[u8]) -> Option<u64> {
    text.iter().try_fold(0, |n, &c| {
        c.is_ascii_digit().then(|| n * 10 + u64::from(c - b'0'))
    })
}

/// Days from 1970-01-01 to a Gregorian date on or after it (the inverse of
/// [`civil_from_days`]).
fn days_from_civil(year: u64, month: u64, day: u64) -> Option<u64> {
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) || year < 1970 {
        return None;
    }
    let year = if month <= 2 { year - 1 } else { year };
    let era = year / 400;
    let yoe = year % 400;
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    (era * 146_097 + doe).checked_sub(719_468)
}

/// A new certificate and key made at `made`, as PEM.
#[cfg(test)]
pub(crate) fn pem_pair(made: SystemTime) -> (String, String) {
    pem_pair_for_name(made, "localhost")
}

#[cfg(test)]
pub(crate) fn pem_pair_for_name(made: SystemTime, name: &str) -> (String, String) {
    let (cert, key) = generate_for_name(&[], made, name).unwrap_or_default();
    (pem("CERTIFICATE", &cert), pem("PRIVATE KEY", &key))
}

/// A new key and a certificate for it, both DER (the key as PKCS#8).
fn generate(ips: &[IpAddr], now: SystemTime) -> io::Result<(Vec<u8>, Vec<u8>)> {
    generate_for_name(ips, now, "localhost")
}

fn generate_for_name(
    ips: &[IpAddr],
    now: SystemTime,
    name: &str,
) -> io::Result<(Vec<u8>, Vec<u8>)> {
    let rng = SystemRandom::new();
    let failed = |what: &str| io::Error::other(format!("self-signed certificate: {what}"));
    let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &rng)
        .map_err(|_| failed("cannot generate a key"))?;
    let key = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, pkcs8.as_ref(), &rng)
        .map_err(|_| failed("cannot load the new key"))?;
    let mut serial = crate::random_secret().ok_or_else(|| failed("no random source"))?;
    // Positive and minimally encoded: 16 bytes (RFC 5280 allows up to 20).
    serial[0] = (serial[0] & 0x7f) | 0x40;
    let since = now
        .checked_sub(BACKDATE)
        .unwrap_or(now)
        .duration_since(UNIX_EPOCH)
        .map_err(|_| failed("the clock is before 1970"))?
        .as_secs();
    let tbs = tbs_certificate(
        &serial[..16],
        since,
        since + VALIDITY.as_secs(),
        key.public_key().as_ref(),
        ips,
        name,
    );
    let signature = key
        .sign(&rng, &tbs)
        .map_err(|_| failed("cannot sign the certificate"))?;
    let cert = der(
        SEQUENCE,
        &[
            tbs,
            ecdsa_with_sha256(),
            der(BIT_STRING, &[vec![0], signature.as_ref().to_vec()]),
        ],
    );
    Ok((cert, pkcs8.as_ref().to_vec()))
}

const INTEGER: u8 = 0x02;
const BIT_STRING: u8 = 0x03;
const OCTET_STRING: u8 = 0x04;
const OID: u8 = 0x06;
const UTF8_STRING: u8 = 0x0c;
const UTC_TIME: u8 = 0x17;
const GENERALIZED_TIME: u8 = 0x18;
const SEQUENCE: u8 = 0x30;
const SET: u8 = 0x31;
/// `[0]` and `[3]` EXPLICIT: the version and the extensions.
const VERSION_TAG: u8 = 0xa0;
const EXTENSIONS_TAG: u8 = 0xa3;
/// GeneralName `dNSName` and `iPAddress`, IMPLICIT.
const DNS_NAME: u8 = 0x82;
const IP_ADDRESS: u8 = 0x87;

// Object identifiers, as DER content octets.
const OID_EC_PUBLIC_KEY: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01];
const OID_P256: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07];
const OID_ECDSA_SHA256: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x03, 0x02];
const OID_COMMON_NAME: &[u8] = &[0x55, 0x04, 0x03];
const OID_SUBJECT_ALT_NAME: &[u8] = &[0x55, 0x1d, 0x11];
const OID_EXT_KEY_USAGE: &[u8] = &[0x55, 0x1d, 0x25];
const OID_SERVER_AUTH: &[u8] = &[0x2b, 0x06, 0x01, 0x05, 0x05, 0x07, 0x03, 0x01];

fn tbs_certificate(
    serial: &[u8],
    not_before: u64,
    not_after: u64,
    public_key: &[u8],
    ips: &[IpAddr],
    dns_name: &str,
) -> Vec<u8> {
    let common_name = der(
        SEQUENCE,
        &[
            der(OID, &[OID_COMMON_NAME.to_vec()]),
            der(UTF8_STRING, &[b"seedpipe".to_vec()]),
        ],
    );
    let name = der(SEQUENCE, &[der(SET, &[common_name])]);
    let algorithm = der(
        SEQUENCE,
        &[
            der(OID, &[OID_EC_PUBLIC_KEY.to_vec()]),
            der(OID, &[OID_P256.to_vec()]),
        ],
    );
    let spki = der(
        SEQUENCE,
        &[algorithm, der(BIT_STRING, &[vec![0], public_key.to_vec()])],
    );
    let mut alt_names = vec![der(DNS_NAME, &[dns_name.as_bytes().to_vec()])];
    let loopback = [
        IpAddr::from(Ipv4Addr::LOCALHOST),
        Ipv6Addr::LOCALHOST.into(),
    ];
    let mut seen = Vec::new();
    for ip in loopback.iter().chain(ips) {
        if ip.is_unspecified() || seen.contains(ip) {
            continue;
        }
        seen.push(*ip);
        let octets = match ip {
            IpAddr::V4(ip) => ip.octets().to_vec(),
            IpAddr::V6(ip) => ip.octets().to_vec(),
        };
        alt_names.push(der(IP_ADDRESS, &[octets]));
    }
    let server_auth = der(SEQUENCE, &[der(OID, &[OID_SERVER_AUTH.to_vec()])]);
    let extensions = der(
        SEQUENCE,
        &[
            extension(OID_SUBJECT_ALT_NAME, der(SEQUENCE, &alt_names)),
            extension(OID_EXT_KEY_USAGE, server_auth),
        ],
    );
    der(
        SEQUENCE,
        &[
            der(VERSION_TAG, &[der(INTEGER, &[vec![2]])]),
            der(INTEGER, &[serial.to_vec()]),
            ecdsa_with_sha256(),
            name.clone(),
            der(SEQUENCE, &[time(not_before), time(not_after)]),
            name,
            spki,
            der(EXTENSIONS_TAG, &[extensions]),
        ],
    )
}

fn ecdsa_with_sha256() -> Vec<u8> {
    der(SEQUENCE, &[der(OID, &[OID_ECDSA_SHA256.to_vec()])])
}

/// A non-critical extension.
fn extension(oid: &[u8], value: Vec<u8>) -> Vec<u8> {
    der(
        SEQUENCE,
        &[der(OID, &[oid.to_vec()]), der(OCTET_STRING, &[value])],
    )
}

/// RFC 5280 §4.1.2.5: UTCTime through 2049, GeneralizedTime from 2050.
fn time(unix_secs: u64) -> Vec<u8> {
    let (year, month, day) = civil_from_days(unix_secs / 86_400);
    let secs = unix_secs % 86_400;
    let rest = format!(
        "{month:02}{day:02}{:02}{:02}{:02}Z",
        secs / 3_600,
        secs / 60 % 60,
        secs % 60
    );
    if year < 2050 {
        der(UTC_TIME, &[format!("{:02}{rest}", year % 100).into_bytes()])
    } else {
        der(GENERALIZED_TIME, &[format!("{year:04}{rest}").into_bytes()])
    }
}

/// The Gregorian date `days` after 1970-01-01 (Howard Hinnant's
/// `civil_from_days`, for days on or after the epoch).
pub(crate) fn civil_from_days(days: u64) -> (u64, u64, u64) {
    let z = days + 719_468;
    let era = z / 146_097;
    let doe = z % 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + u64::from(month <= 2), month, day)
}

/// One DER TLV of `tag` around the concatenated `parts` (under 64 KiB).
fn der(tag: u8, parts: &[Vec<u8>]) -> Vec<u8> {
    let len: usize = parts.iter().map(Vec::len).sum();
    let mut out = Vec::with_capacity(len + 4);
    out.push(tag);
    match u8::try_from(len) {
        Ok(short) if short < 0x80 => out.push(short),
        Ok(byte) => out.extend([0x81, byte]),
        Err(_) => out.extend([0x82, (len >> 8) as u8, len as u8]),
    }
    for part in parts {
        out.extend_from_slice(part);
    }
    out
}

/// PEM: base64 in 64-column lines.
fn pem(label: &str, der: &[u8]) -> String {
    const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut text = Vec::with_capacity(der.len().div_ceil(3) * 4);
    for chunk in der.chunks(3) {
        let n = chunk
            .iter()
            .enumerate()
            .fold(0u32, |n, (i, &b)| n | u32::from(b) << (16 - 8 * i));
        for i in 0..4 {
            text.push(if i <= chunk.len() {
                B64[(n >> (18 - 6 * i) & 63) as usize]
            } else {
                b'='
            });
        }
    }
    let mut out = format!("-----BEGIN {label}-----\n");
    for line in text.chunks(64) {
        out.push_str(std::str::from_utf8(line).unwrap_or_default());
        out.push('\n');
    }
    out.push_str(&format!("-----END {label}-----\n"));
    out
}

/// Write `text` to `path` through a temporary file and a rename, so a crash
/// leaves the old file or the new one; `private` files are owner-only.
fn write(path: &Path, text: &str, private: bool) -> io::Result<()> {
    use std::io::Write;
    let temp = path.with_extension("pem.tmp");
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    if private {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    #[cfg(not(unix))]
    let _ = private;
    let mut file = options.open(&temp)?;
    file.write_all(text.as_bytes())?;
    file.sync_all()?;
    std::fs::rename(&temp, path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lan() -> IpAddr {
        IpAddr::from(Ipv4Addr::new(192, 168, 1, 5))
    }

    #[test]
    fn dates_are_utc_time_until_2049_then_generalized() {
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(11_016), (2000, 2, 29));
        // 2026-12-01 12:34:56 UTC.
        let t = time(1_796_128_496);
        assert_eq!((t[0], &t[2..]), (UTC_TIME, &b"261201123456Z"[..]));
        // 2050-01-01 00:00:00 UTC.
        let t = time(2_524_608_000);
        assert_eq!((t[0], &t[2..]), (GENERALIZED_TIME, &b"20500101000000Z"[..]));
    }

    #[test]
    fn der_lengths_use_the_short_and_long_forms() {
        assert_eq!(der(OCTET_STRING, &[vec![7; 3]])[..2], [OCTET_STRING, 3]);
        assert_eq!(
            der(OCTET_STRING, &[vec![7; 200]])[..3],
            [OCTET_STRING, 0x81, 200]
        );
        assert_eq!(
            der(OCTET_STRING, &[vec![7; 300]])[..4],
            [OCTET_STRING, 0x82, 1, 44]
        );
    }

    #[test]
    fn pem_is_base64_in_64_columns() {
        let text = pem(
            "X",
            b"hello world, this is longer than forty-eight bytes of DER...",
        );
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(
            lines,
            [
                "-----BEGIN X-----",
                "aGVsbG8gd29ybGQsIHRoaXMgaXMgbG9uZ2VyIHRoYW4gZm9ydHktZWlnaHQgYnl0",
                "ZXMgb2YgREVSLi4u",
                "-----END X-----",
            ]
        );
        assert!(pem("X", b"ab").contains("\nYWI=\n"));
        assert!(pem("X", b"a").contains("\nYQ==\n"));
    }

    /// Whether `cert` verifies as its own trust anchor for `name` at `at`,
    /// with the WebPKI verifier rustls clients use.
    #[allow(deprecated)] // ring's provider: see `tls_acceptor_der`
    fn verifies(cert: &[u8], name: &str, at: SystemTime) -> bool {
        use std::sync::Arc;

        use tokio_rustls::rustls::{
            RootCertStore,
            client::{WebPkiServerVerifier, danger::ServerCertVerifier},
            crypto::ring::default_provider,
            pki_types::{ServerName, UnixTime},
        };
        let cert = CertificateDer::from(cert);
        let mut roots = RootCertStore::empty();
        let Ok(name) = ServerName::try_from(name) else {
            return false;
        };
        let at = UnixTime::since_unix_epoch(at.duration_since(UNIX_EPOCH).unwrap_or_default());
        roots.add(cert.clone()).is_ok()
            && WebPkiServerVerifier::builder_with_provider(
                Arc::new(roots),
                Arc::new(default_provider()),
            )
            .build()
            .is_ok_and(|verifier| {
                verifier
                    .verify_server_cert(&cert, &[], &name, &[], at)
                    .is_ok()
            })
    }

    /// The certificate verifies as its own anchor for each of its names while
    /// valid, and not before, after, or for an address it does not name; its
    /// `notAfter` reads back as written.
    #[test]
    fn a_new_certificate_verifies_for_its_names_and_lifetime() {
        let now = SystemTime::now();
        let Ok((cert, _)) = generate(&[lan(), Ipv4Addr::UNSPECIFIED.into()], now) else {
            panic!("cannot generate a certificate");
        };
        for name in ["127.0.0.1", "::1", "localhost", "192.168.1.5"] {
            assert!(verifies(&cert, name, now), "{name}");
        }
        assert!(!verifies(&cert, "10.0.0.1", now));
        let last = now + VALIDITY - BACKDATE - Duration::from_secs(60);
        assert!(verifies(&cert, "127.0.0.1", last));
        assert!(!verifies(&cert, "127.0.0.1", now + VALIDITY));
        assert!(!verifies(&cert, "127.0.0.1", now - 2 * BACKDATE));
        let since = now.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
        let end = since - BACKDATE.as_secs() + VALIDITY.as_secs();
        assert_eq!(not_after(&cert), Some(end));
    }

    #[test]
    fn not_after_reads_both_time_forms_and_rejects_the_rest() {
        let cert = |not_after: u64| {
            let tbs = tbs_certificate(&[1], 0, not_after, &[4; 65], &[], "localhost");
            der(
                SEQUENCE,
                &[tbs, ecdsa_with_sha256(), der(BIT_STRING, &[vec![0]])],
            )
        };
        // 2049-12-31 23:59:59 (UTCTime) and 2050-01-01 00:00:00 (GeneralizedTime).
        assert_eq!(not_after(&cert(2_524_607_999)), Some(2_524_607_999));
        assert_eq!(not_after(&cert(2_524_608_000)), Some(2_524_608_000));
        assert_eq!(validity(&cert(2_524_608_000)), Some((0, 2_524_608_000)));
        assert_eq!(days_from_civil(2000, 2, 29), Some(11_016));
        assert_eq!(not_after(b"junk"), None);
        let mut cut = cert(2_524_608_000);
        cut.truncate(40);
        assert_eq!(not_after(&cut), None);
    }

    #[test]
    fn a_kept_certificate_is_reused_and_renewed_near_expiry() {
        let dir = std::env::temp_dir().join(format!("seedpipe-self-signed-{}", std::process::id()));
        assert!(std::fs::create_dir_all(&dir).is_ok());
        let Ok(first) = self_signed(Some(&dir), &[lan()]) else {
            panic!("cannot make a certificate");
        };
        assert!(first.created);
        let again = self_signed(Some(&dir), &[lan()]);
        assert!(again.as_ref().is_ok_and(|again| !again.created));
        assert!(again.is_ok_and(|again| again.fingerprint == first.fingerprint));
        assert!(self_signed(Some(&dir), &[]).is_ok_and(|kept| !kept.created));
        // A moved LAN address gets a certificate that names it.
        let moved = IpAddr::from(Ipv4Addr::new(192, 168, 1, 9));
        let renamed = self_signed(Some(&dir), &[moved, Ipv4Addr::UNSPECIFIED.into()]);
        assert!(renamed.is_ok_and(|renamed| renamed.created));
        assert!(self_signed(Some(&dir), &[moved]).is_ok_and(|kept| !kept.created));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dir.join(SELF_SIGNED_KEY_FILE))
                .map(|m| m.permissions().mode() & 0o777)
                .unwrap_or_default();
            assert_eq!(mode, 0o600);
        }
        // One that expires within RENEW_BEFORE is replaced.
        let old = SystemTime::now() - VALIDITY + RENEW_BEFORE / 2;
        let Ok((cert, key)) = generate(&[], old) else {
            panic!("cannot make an old certificate");
        };
        let key_file = dir.join(SELF_SIGNED_KEY_FILE);
        let cert_file = dir.join(SELF_SIGNED_CERT_FILE);
        assert!(write(&key_file, &pem("PRIVATE KEY", &key), true).is_ok());
        assert!(write(&cert_file, &pem("CERTIFICATE", &cert), false).is_ok());
        assert!(self_signed(Some(&dir), &[]).is_ok_and(|renewed| renewed.created));
        // So is a damaged one.
        assert!(std::fs::write(&cert_file, "junk").is_ok());
        assert!(self_signed(Some(&dir), &[]).is_ok_and(|replaced| replaced.created));
        // And a key that is not the certificate's.
        let Ok((_, other_key)) = generate(&[], SystemTime::now()) else {
            panic!("cannot make another key");
        };
        assert!(write(&key_file, &pem("PRIVATE KEY", &other_key), true).is_ok());
        assert!(self_signed(Some(&dir), &[]).is_ok_and(|replaced| replaced.created));
        assert!(self_signed(Some(&dir), &[]).is_ok_and(|kept| !kept.created));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn fingerprints_print_like_openssl() {
        let mut fingerprint = [0u8; 32];
        fingerprint[0] = 0xab;
        fingerprint[31] = 0x01;
        let colons = fingerprint_colons(&fingerprint);
        assert!(colons.starts_with("AB:00:") && colons.ends_with(":00:01"));
        assert_eq!(colons.len(), 32 * 3 - 1);
        assert_eq!(
            fingerprint_hex(&fingerprint),
            format!("ab{}01", "0".repeat(60))
        );
    }
}
