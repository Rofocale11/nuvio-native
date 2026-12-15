//! BitTorrent Message Stream Encryption (MSE/PE): a 768-bit Diffie-Hellman
//! exchange, then RC4 in both directions. It hides the protocol from traffic
//! shaping; it is obfuscation, not authentication.
//!
//! Outbound we offer RC4 only and send the BitTorrent handshake as the initial
//! payload, inside the exchange's second message. That saves a round trip, and
//! some networks stop nearly every exchange without one: on a network that
//! resets plaintext handshakes, 81 of 423 reachable peers answered with the
//! payload and 2 without (2026-12-14). Inbound we accept RC4, or plaintext when
//! the policy allows it, and an initial payload of any length up to [`MAX_IA`].

use std::{
    io,
    pin::Pin,
    sync::OnceLock,
    task::{Context, Poll, ready},
};

use librqbit_core::Id20;
use librqbit_sha1_wrapper::{ISha1, Sha1};
use rand::Rng;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};

/// Prime modulus, as 64-bit limbs, least significant first.
const P: [u64; LIMBS] = [
    0x0000_0000_0009_0563,
    0xf44c_42e9_a63a_3621,
    0xe485_b576_625e_7ec6,
    0x4fe1_356d_6d51_c245,
    0x302b_0a6d_f25f_1437,
    0xef95_19b3_cd3a_431b,
    0x514a_0879_8e34_04dd,
    0x020b_bea6_3b13_9b22,
    0x2902_4e08_8a67_cc74,
    0xc4c6_628b_80dc_1cd1,
    0xc90f_daa2_2168_c234,
    0xffff_ffff_ffff_ffff,
];
const LIMBS: usize = 12;
/// Public keys and the shared secret are this many big-endian bytes.
pub const KEY_LEN: usize = LIMBS * 8;
/// Private exponent length (160 bits, as the spec recommends).
const PRIVATE_LEN: usize = 20;
const VC: [u8; 8] = [0; 8];
const MAX_PAD: usize = 512;
/// The longest initial payload we accept from an initiator.
pub const MAX_IA: usize = 1024;
const PLAINTEXT: u32 = 0x01;
const RC4: u32 = 0x02;

type Limbs = [u64; LIMBS];

fn from_bytes(bytes: &[u8; KEY_LEN]) -> Limbs {
    let mut out = [0; LIMBS];
    for (i, limb) in out.iter_mut().enumerate() {
        let at = KEY_LEN - 8 * (i + 1);
        let mut word = [0; 8];
        word.copy_from_slice(&bytes[at..at + 8]);
        *limb = u64::from_be_bytes(word);
    }
    out
}

fn to_bytes(limbs: &Limbs) -> [u8; KEY_LEN] {
    let mut out = [0; KEY_LEN];
    for (i, limb) in limbs.iter().enumerate() {
        let at = KEY_LEN - 8 * (i + 1);
        out[at..at + 8].copy_from_slice(&limb.to_be_bytes());
    }
    out
}

/// `a >= b`.
fn at_least(a: &Limbs, b: &Limbs) -> bool {
    for i in (0..LIMBS).rev() {
        if a[i] != b[i] {
            return a[i] > b[i];
        }
    }
    true
}

/// `a -= b`, returning the borrow.
fn sub_assign(a: &mut Limbs, b: &Limbs) -> bool {
    let mut borrow = false;
    for i in 0..LIMBS {
        let (d, b1) = a[i].overflowing_sub(b[i]);
        let (d, b2) = d.overflowing_sub(u64::from(borrow));
        a[i] = d;
        borrow = b1 || b2;
    }
    borrow
}

/// `-P⁻¹ mod 2⁶⁴`, for Montgomery reduction.
fn n0() -> u64 {
    let mut inverse = 1u64;
    for _ in 0..6 {
        inverse = inverse.wrapping_mul(2u64.wrapping_sub(P[0].wrapping_mul(inverse)));
    }
    inverse.wrapping_neg()
}

/// `a·b·R⁻¹ mod P` with `R = 2⁷⁶⁸`, for `a, b < P` (CIOS).
fn mont_mul(a: &Limbs, b: &Limbs, n0: u64) -> Limbs {
    let mut t = [0u64; LIMBS + 2];
    for &bi in b {
        let mut carry = 0u128;
        for j in 0..LIMBS {
            let x = u128::from(t[j]) + u128::from(a[j]) * u128::from(bi) + carry;
            t[j] = x as u64;
            carry = x >> 64;
        }
        let x = u128::from(t[LIMBS]) + carry;
        t[LIMBS] = x as u64;
        t[LIMBS + 1] = (x >> 64) as u64;
        let m = t[0].wrapping_mul(n0);
        let mut carry = (u128::from(t[0]) + u128::from(m) * u128::from(P[0])) >> 64;
        for j in 1..LIMBS {
            let x = u128::from(t[j]) + u128::from(m) * u128::from(P[j]) + carry;
            t[j - 1] = x as u64;
            carry = x >> 64;
        }
        let x = u128::from(t[LIMBS]) + carry;
        t[LIMBS - 1] = x as u64;
        t[LIMBS] = t[LIMBS + 1] + (x >> 64) as u64;
        t[LIMBS + 1] = 0;
    }
    let mut out = [0; LIMBS];
    out.copy_from_slice(&t[..LIMBS]);
    if t[LIMBS] != 0 || at_least(&out, &P) {
        sub_assign(&mut out, &P);
    }
    out
}

/// `R² mod P`, to move numbers into Montgomery form.
fn r2() -> &'static Limbs {
    static R2: OnceLock<Limbs> = OnceLock::new();
    R2.get_or_init(|| {
        // 2^0, doubled 2·768 times mod P.
        let mut x = [0; LIMBS];
        x[0] = 1;
        for _ in 0..2 * 64 * LIMBS {
            let carry = x[LIMBS - 1] >> 63;
            for i in (1..LIMBS).rev() {
                x[i] = (x[i] << 1) | (x[i - 1] >> 63);
            }
            x[0] <<= 1;
            if carry != 0 || at_least(&x, &P) {
                sub_assign(&mut x, &P);
            }
        }
        x
    })
}

/// `base^exponent mod P`, for `base < P`; `exponent` is big-endian.
fn mod_pow(base: &Limbs, exponent: &[u8]) -> Limbs {
    let n0 = n0();
    let r2 = r2();
    let mut one = [0; LIMBS];
    one[0] = 1;
    let base = mont_mul(base, r2, n0);
    let mut acc = mont_mul(&one, r2, n0);
    for byte in exponent {
        for bit in (0..8).rev() {
            acc = mont_mul(&acc, &acc, n0);
            if byte >> bit & 1 == 1 {
                acc = mont_mul(&acc, &base, n0);
            }
        }
    }
    mont_mul(&acc, &one, n0)
}

/// A key pair for one exchange.
struct KeyPair {
    private: [u8; PRIVATE_LEN],
    public: [u8; KEY_LEN],
}

impl KeyPair {
    fn new() -> Self {
        let mut private = [0; PRIVATE_LEN];
        rand::rng().fill_bytes(&mut private);
        let mut two = [0; LIMBS];
        two[0] = 2;
        Self {
            private,
            public: to_bytes(&mod_pow(&two, &private)),
        }
    }

    /// The shared secret with the peer's public key, which must lie in
    /// `2..P-1`.
    fn secret(&self, remote: &[u8; KEY_LEN]) -> io::Result<[u8; KEY_LEN]> {
        let y = from_bytes(remote);
        let mut top = P;
        sub_assign(&mut top, &{
            let mut one = [0; LIMBS];
            one[0] = 1;
            one
        });
        let mut two = [0; LIMBS];
        two[0] = 2;
        if !at_least(&y, &two) || at_least(&y, &top) {
            return Err(invalid("MSE public key out of range"));
        }
        Ok(to_bytes(&mod_pow(&y, &self.private)))
    }
}

/// RC4, the stream cipher MSE uses.
#[derive(Clone)]
struct Rc4 {
    s: [u8; 256],
    i: u8,
    j: u8,
}

impl Rc4 {
    fn new(key: &[u8]) -> Self {
        let mut s = [0u8; 256];
        for (i, v) in s.iter_mut().enumerate() {
            *v = i as u8;
        }
        let mut j = 0u8;
        for i in 0..256 {
            j = j.wrapping_add(s[i]).wrapping_add(key[i % key.len()]);
            s.swap(i, usize::from(j));
        }
        Self { s, i: 0, j: 0 }
    }

    /// The cipher for one direction: keyed with `HASH(label, S, SKEY)`, with
    /// its first 1024 bytes discarded.
    fn keyed(label: &[u8], secret: &[u8], skey: &[u8]) -> Self {
        let mut rc4 = Self::new(&hash(&[label, secret, skey]));
        rc4.apply(&mut [0; 1024]);
        rc4
    }

    fn apply(&mut self, data: &mut [u8]) {
        for byte in data {
            self.i = self.i.wrapping_add(1);
            self.j = self.j.wrapping_add(self.s[usize::from(self.i)]);
            self.s.swap(usize::from(self.i), usize::from(self.j));
            let k = self.s[usize::from(
                self.s[usize::from(self.i)].wrapping_add(self.s[usize::from(self.j)]),
            )];
            *byte ^= k;
        }
    }
}

fn hash(parts: &[&[u8]]) -> [u8; 20] {
    let mut sha = Sha1::new();
    for part in parts {
        sha.update(part);
    }
    sha.finish()
}

/// `HASH('req2', SKEY)`: how an inbound exchange names its torrent.
pub fn req2(info_hash: &Id20) -> [u8; 20] {
    hash(&[b"req2", &info_hash.0])
}

fn invalid(what: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, what)
}

fn random_pad() -> Vec<u8> {
    let mut rng = rand::rng();
    let mut pad = vec![0; (rng.next_u32() as usize) % (MAX_PAD + 1)];
    rng.fill_bytes(&mut pad);
    pad
}

/// Reads ahead during the exchange; what it read past the end is payload.
struct Handshaker<S> {
    io: S,
    buf: Vec<u8>,
    pos: usize,
}

impl<S: AsyncRead + Unpin> Handshaker<S> {
    fn new(io: S, read: Vec<u8>) -> Self {
        Self {
            io,
            buf: read,
            pos: 0,
        }
    }

    /// Make at least `n` unread bytes available.
    /// Offsets into `buf` stay valid: it only grows, by at most the exchange
    /// (under 4 KiB) plus one read.
    async fn fill(&mut self, n: usize) -> io::Result<()> {
        while self.buf.len() - self.pos < n {
            let mut chunk = [0; 1024];
            let read = self.io.read(&mut chunk).await?;
            if read == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            self.buf.extend_from_slice(&chunk[..read]);
        }
        Ok(())
    }

    async fn take(&mut self, n: usize) -> io::Result<&mut [u8]> {
        self.fill(n).await?;
        let at = self.pos;
        self.pos += n;
        Ok(&mut self.buf[at..at + n])
    }

    /// Skip to just past `pattern`, which must end within `limit` bytes.
    async fn sync(&mut self, pattern: &[u8], limit: usize) -> io::Result<()> {
        let start = self.pos;
        loop {
            let unread = &self.buf[self.pos..];
            if let Some(at) = unread.windows(pattern.len()).position(|w| w == pattern) {
                self.pos += at + pattern.len();
                return Ok(());
            }
            let scanned = self.buf.len() - start;
            if scanned >= limit {
                return Err(invalid("MSE synchronisation pattern not found"));
            }
            let want = (scanned + 1).min(limit) - (self.pos - start);
            self.fill(want.max(pattern.len())).await?;
        }
    }

    /// The rest: unread bytes, already deciphered by `read`.
    fn finish(
        self,
        mut read: Option<Rc4>,
        mut payload: Vec<u8>,
        write: Option<Rc4>,
    ) -> MseStream<S> {
        let mut rest = self.buf[self.pos..].to_vec();
        if let Some(rc4) = read.as_mut() {
            rc4.apply(&mut rest);
        }
        payload.extend_from_slice(&rest);
        MseStream {
            io: self.io,
            read,
            write,
            pending: payload,
            pending_pos: 0,
            out: Vec::new(),
            out_pos: 0,
        }
    }
}

/// Run the initiator's side of the exchange for the torrent `info_hash`.
/// `payload` (up to [`MAX_IA`] bytes) travels enciphered inside the exchange and
/// is the first thing the peer reads from the stream.
pub async fn initiate<S: AsyncRead + AsyncWrite + Unpin>(
    mut io: S,
    info_hash: &Id20,
    payload: &[u8],
) -> io::Result<MseStream<S>> {
    let payload_len = u16::try_from(payload.len())
        .ok()
        .filter(|_| payload.len() <= MAX_IA)
        .ok_or_else(|| invalid("MSE initial payload too long"))?;
    let keys = KeyPair::new();
    let mut hello = keys.public.to_vec();
    hello.extend_from_slice(&random_pad());
    io.write_all(&hello).await?;
    io.flush().await?;
    let mut hs = Handshaker::new(io, Vec::new());
    let mut remote = [0; KEY_LEN];
    remote.copy_from_slice(hs.take(KEY_LEN).await?);
    let secret = keys.secret(&remote)?;
    let skey = &info_hash.0;
    let mut write = Rc4::keyed(b"keyA", &secret, skey);
    let mut read = Rc4::keyed(b"keyB", &secret, skey);

    let mut step3 = Vec::with_capacity(56 + payload.len());
    step3.extend_from_slice(&hash(&[b"req1", &secret]));
    let req3 = hash(&[b"req3", &secret]);
    step3.extend(req2(info_hash).iter().zip(req3).map(|(a, b)| a ^ b));
    let mut sealed = Vec::with_capacity(16 + payload.len());
    sealed.extend_from_slice(&VC);
    sealed.extend_from_slice(&RC4.to_be_bytes());
    sealed.extend_from_slice(&0u16.to_be_bytes());
    sealed.extend_from_slice(&payload_len.to_be_bytes());
    sealed.extend_from_slice(payload);
    write.apply(&mut sealed);
    step3.extend_from_slice(&sealed);
    hs.io.write_all(&step3).await?;
    hs.io.flush().await?;

    // B's answer starts with ENCRYPT(VC) somewhere after its padding.
    let mut vc = VC;
    read.clone().apply(&mut vc);
    hs.sync(&vc, MAX_PAD + VC.len()).await?;
    read.apply(&mut [0; 8]);
    let head = hs.take(6).await?;
    read.apply(head);
    let select = u32::from_be_bytes([head[0], head[1], head[2], head[3]]);
    let pad = usize::from(u16::from_be_bytes([head[4], head[5]]));
    if select != RC4 {
        return Err(invalid("MSE peer did not select RC4"));
    }
    if pad > MAX_PAD {
        return Err(invalid("MSE padding too long"));
    }
    read.apply(hs.take(pad).await?);
    Ok(hs.finish(Some(read), Vec::new(), Some(write)))
}

/// Run the responder's side for a connection whose first bytes, `first`, were
/// read already and are not a plaintext handshake. `skey` maps
/// [`req2`] of an info hash to that info hash, for the torrents we serve.
/// Returns the stream and the info hash the initiator named.
pub async fn respond<S: AsyncRead + AsyncWrite + Unpin>(
    io: S,
    first: Vec<u8>,
    skey: impl FnOnce(&[u8; 20]) -> Option<Id20>,
    allow_plaintext: bool,
) -> io::Result<(MseStream<S>, Id20)> {
    let mut hs = Handshaker::new(io, first);
    let mut remote = [0; KEY_LEN];
    remote.copy_from_slice(hs.take(KEY_LEN).await?);
    let keys = KeyPair::new();
    let secret = keys.secret(&remote)?;
    let mut hello = keys.public.to_vec();
    hello.extend_from_slice(&random_pad());
    hs.io.write_all(&hello).await?;
    hs.io.flush().await?;

    hs.sync(&hash(&[b"req1", &secret]), MAX_PAD + 20).await?;
    let req3 = hash(&[b"req3", &secret]);
    let mut named = [0; 20];
    for (out, (a, b)) in named.iter_mut().zip(hs.take(20).await?.iter().zip(req3)) {
        *out = a ^ b;
    }
    let info_hash = skey(&named).ok_or_else(|| invalid("MSE peer named an unknown torrent"))?;
    let mut read = Rc4::keyed(b"keyA", &secret, &info_hash.0);
    let mut write = Rc4::keyed(b"keyB", &secret, &info_hash.0);

    let head = hs.take(14).await?;
    read.apply(head);
    if head[..8] != VC {
        return Err(invalid("MSE verification constant mismatch"));
    }
    let provide = u32::from_be_bytes([head[8], head[9], head[10], head[11]]);
    let pad = usize::from(u16::from_be_bytes([head[12], head[13]]));
    if pad > MAX_PAD {
        return Err(invalid("MSE padding too long"));
    }
    read.apply(hs.take(pad).await?);
    let len = hs.take(2).await?;
    read.apply(len);
    let ia_len = usize::from(u16::from_be_bytes([len[0], len[1]]));
    if ia_len > MAX_IA {
        return Err(invalid("MSE initial payload too long"));
    }
    let mut ia = hs.take(ia_len).await?.to_vec();
    read.apply(&mut ia);
    let select = if provide & RC4 != 0 {
        RC4
    } else if provide & PLAINTEXT != 0 && allow_plaintext {
        PLAINTEXT
    } else {
        return Err(invalid("MSE peer offered no acceptable method"));
    };
    let mut answer = Vec::with_capacity(14);
    answer.extend_from_slice(&VC);
    answer.extend_from_slice(&select.to_be_bytes());
    answer.extend_from_slice(&0u16.to_be_bytes());
    write.apply(&mut answer);
    hs.io.write_all(&answer).await?;
    hs.io.flush().await?;
    let stream = if select == RC4 {
        hs.finish(Some(read), ia, Some(write))
    } else {
        hs.finish(None, ia, None)
    };
    Ok((stream, info_hash))
}

/// A connection after the exchange: RC4 both ways, or plaintext with bytes
/// already read replayed first.
pub struct MseStream<S> {
    io: S,
    read: Option<Rc4>,
    write: Option<Rc4>,
    /// Deciphered bytes to return before reading more.
    pending: Vec<u8>,
    pending_pos: usize,
    /// Enciphered bytes accepted by `poll_write` and not yet written.
    out: Vec<u8>,
    out_pos: usize,
}

impl<S> MseStream<S> {
    /// A plaintext connection whose first bytes, `read`, were taken already.
    pub fn replay(io: S, read: Vec<u8>) -> Self {
        Self {
            io,
            read: None,
            write: None,
            pending: read,
            pending_pos: 0,
            out: Vec::new(),
            out_pos: 0,
        }
    }

    /// Whether the payload is enciphered.
    pub fn encrypted(&self) -> bool {
        self.write.is_some()
    }
}

/// The most enciphered bytes held for writing.
const OUT_CAP: usize = 32 * 1024;
/// The write buffer an idle connection keeps: enough for control messages; a
/// larger one (after a payload) is freed once it is written.
const OUT_IDLE_CAP: usize = 4 * 1024;

impl<S: AsyncWrite + Unpin> MseStream<S> {
    fn poll_drain(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        while self.out_pos < self.out.len() {
            let written = ready!(Pin::new(&mut self.io).poll_write(cx, &self.out[self.out_pos..]))?;
            if written == 0 {
                return Poll::Ready(Err(io::ErrorKind::WriteZero.into()));
            }
            self.out_pos += written;
        }
        if self.out.capacity() > OUT_IDLE_CAP {
            self.out = Vec::new();
        } else {
            self.out.clear();
        }
        self.out_pos = 0;
        Poll::Ready(Ok(()))
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for MseStream<S> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if this.pending_pos < this.pending.len() {
            let n = buf.remaining().min(this.pending.len() - this.pending_pos);
            buf.put_slice(&this.pending[this.pending_pos..this.pending_pos + n]);
            this.pending_pos += n;
            if this.pending_pos == this.pending.len() {
                this.pending = Vec::new();
                this.pending_pos = 0;
            }
            return Poll::Ready(Ok(()));
        }
        let before = buf.filled().len();
        ready!(Pin::new(&mut this.io).poll_read(cx, buf))?;
        if let Some(rc4) = this.read.as_mut() {
            rc4.apply(&mut buf.filled_mut()[before..]);
        }
        Poll::Ready(Ok(()))
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for MseStream<S> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        data: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        if this.write.is_none() {
            return Pin::new(&mut this.io).poll_write(cx, data);
        }
        if this.out.len() >= OUT_CAP {
            ready!(this.poll_drain(cx))?;
        }
        let n = data.len().min(OUT_CAP - this.out.len());
        let at = this.out.len();
        this.out.extend_from_slice(&data[..n]);
        if let Some(rc4) = this.write.as_mut() {
            rc4.apply(&mut this.out[at..]);
        }
        // Start writing now; what is left goes out on the next write or flush.
        if let Poll::Ready(Err(error)) = this.poll_drain(cx) {
            return Poll::Ready(Err(error));
        }
        Poll::Ready(Ok(n))
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        ready!(this.poll_drain(cx))?;
        Pin::new(&mut this.io).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        ready!(this.poll_drain(cx))?;
        Pin::new(&mut this.io).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(text: &str) -> Vec<u8> {
        (0..text.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&text[i..i + 2], 16).unwrap_or(0))
            .collect()
    }

    fn key(text: &str) -> [u8; KEY_LEN] {
        let mut out = [0; KEY_LEN];
        out.copy_from_slice(&hex(text));
        out
    }

    // Computed with Python's pow(2, x, P).
    const X1: &str = "0123456789abcdef0123456789abcdef01234567";
    const Y1: &str = "6fd4bc7aa649593205ec30348a3ccc737b61fa01e9e1762c2c53eb69033afecbdf7c13b8ac3643af78d0760b0f42db009f2b96c970f009d060faf617f117d0f1c221cea0561b9a86e852fc70a6f09ad0f82378603aa5e56b811deb3f534bf276";
    const X2: &str = "fedcba9876543210fedcba9876543210fedcba98";
    const Y2: &str = "e2666b9cffca63998c8e806db50c47ac12512b327c5ec48d62e0a43c2961afcf136e7219fe2ec51e656b2f01ed089dd8cc53c78e7d650df59a752131bcf8ffff122144bf10c6269b47886d6af58389223c66153ebb5e3dc18ea849ceb60ac18e";
    const S12: &str = "0bf59f468e43b9f22a5fd0ccbc9bd7825a7495f6e670c31533db364b536ee297a737d565ff7829d4c397de16aec19f893e3d28eaa14eaf7e17e1026697089fdff81c7dc7e4c65e6211443d9dd3e5d8b0c0e8b2888af39637af18a75cc1b17685";

    #[test]
    fn diffie_hellman_matches_known_values() {
        let pair = |x: &str| {
            let mut private = [0; PRIVATE_LEN];
            private.copy_from_slice(&hex(x));
            let mut two = [0; LIMBS];
            two[0] = 2;
            KeyPair {
                private,
                public: to_bytes(&mod_pow(&two, &private)),
            }
        };
        let (a, b) = (pair(X1), pair(X2));
        assert_eq!(a.public, key(Y1));
        assert_eq!(b.public, key(Y2));
        assert_eq!(a.secret(&b.public).ok(), Some(key(S12)));
        assert_eq!(b.secret(&a.public).ok(), Some(key(S12)));
        assert!(a.secret(&[0; KEY_LEN]).is_err());
        assert!(a.secret(&to_bytes(&P)).is_err());
    }

    #[test]
    fn rc4_matches_its_test_vector() {
        let mut data = *b"Plaintext";
        Rc4::new(b"Key").apply(&mut data);
        assert_eq!(data.to_vec(), hex("bbf316e8d940af0ad3"));
    }

    fn ih(n: u8) -> Id20 {
        Id20::new([n; 20])
    }

    /// Reads at most 8 bytes at a time, so reads end exactly on the exchange's
    /// message boundaries (a 96-byte key is twelve reads).
    struct Trickle<S>(S);

    impl<S: AsyncRead + Unpin> AsyncRead for Trickle<S> {
        fn poll_read(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            let mut small = [0u8; 8];
            let n = buf.remaining().min(small.len());
            let mut part = ReadBuf::new(&mut small[..n]);
            ready!(Pin::new(&mut self.0).poll_read(cx, &mut part))?;
            buf.put_slice(part.filled());
            Poll::Ready(Ok(()))
        }
    }

    impl<S: AsyncWrite + Unpin> AsyncWrite for Trickle<S> {
        fn poll_write(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            data: &[u8],
        ) -> Poll<io::Result<usize>> {
            Pin::new(&mut self.0).poll_write(cx, data)
        }

        fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Pin::new(&mut self.0).poll_flush(cx)
        }

        fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Pin::new(&mut self.0).poll_shutdown(cx)
        }
    }

    #[tokio::test]
    async fn the_exchange_survives_reads_that_end_on_message_boundaries() {
        for _ in 0..20 {
            let (a, b) = tokio::io::duplex(4096);
            let initiator = tokio::spawn(async move { initiate(Trickle(a), &ih(5), b"").await });
            let mut b = Trickle(b);
            let mut first = vec![0; 20];
            b.read_exact(&mut first)
                .await
                .unwrap_or_else(|e| panic!("{e}"));
            let skey = |r: &[u8; 20]| (req2(&ih(5)) == *r).then(|| ih(5));
            let (mut b, _) = respond(b, first, skey, false)
                .await
                .unwrap_or_else(|e| panic!("{e}"));
            let mut a = initiator
                .await
                .unwrap_or_else(|e| panic!("{e}"))
                .unwrap_or_else(|e| panic!("{e}"));
            a.write_all(b"over the trickle")
                .await
                .unwrap_or_else(|e| panic!("{e}"));
            a.flush().await.unwrap_or_else(|e| panic!("{e}"));
            let mut got = [0; 16];
            b.read_exact(&mut got)
                .await
                .unwrap_or_else(|e| panic!("{e}"));
            assert_eq!(&got, b"over the trickle");
        }
    }

    #[tokio::test]
    async fn both_sides_agree_and_carry_data_both_ways() {
        // Larger than both hellos (up to 608 bytes each), which each side writes
        // before it reads the other's, as over TCP.
        let (a, b) = tokio::io::duplex(4096);
        let initiator = tokio::spawn(async move { initiate(a, &ih(7), b"first").await });
        let responder = async move {
            let mut b = b;
            let mut first = vec![0; 20];
            b.read_exact(&mut first).await?;
            let known = [ih(1), ih(7)];
            respond(
                b,
                first,
                |r| known.into_iter().find(|h| req2(h) == *r),
                false,
            )
            .await
        };
        let (mut b, named) = responder.await.unwrap_or_else(|e| panic!("{e}"));
        let mut a = initiator
            .await
            .unwrap_or_else(|e| panic!("{e}"))
            .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(named, ih(7));
        assert!(a.encrypted() && b.encrypted());
        // The initial payload comes out of the stream first.
        let mut payload = [0; 5];
        b.read_exact(&mut payload)
            .await
            .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(&payload, b"first");
        let big: Vec<u8> = (0..100_000u32).map(|i| i as u8).collect();
        let send = big.clone();
        let writer = tokio::spawn(async move {
            a.write_all(b"\x13BitTorrent protocol").await?;
            a.write_all(&send).await?;
            a.flush().await?;
            assert!(a.out.capacity() <= OUT_IDLE_CAP, "{}", a.out.capacity());
            let mut reply = [0; 5];
            a.read_exact(&mut reply).await?;
            io::Result::Ok(reply)
        });
        let mut got = vec![0; 20 + big.len()];
        b.read_exact(&mut got)
            .await
            .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(&got[..20], b"\x13BitTorrent protocol");
        assert!(got[20..] == big[..]);
        b.write_all(b"hello")
            .await
            .unwrap_or_else(|e| panic!("{e}"));
        b.flush().await.unwrap_or_else(|e| panic!("{e}"));
        let reply = writer
            .await
            .unwrap_or_else(|e| panic!("{e}"))
            .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(&reply, b"hello");
    }

    #[tokio::test]
    async fn the_responder_refuses_an_unknown_torrent() {
        let (a, b) = tokio::io::duplex(4096);
        let initiator = tokio::spawn(async move { initiate(a, &ih(9), b"").await.map(|_| ()) });
        let mut b = b;
        let mut first = vec![0; 20];
        b.read_exact(&mut first)
            .await
            .unwrap_or_else(|e| panic!("{e}"));
        let result = respond(b, first, |r| (req2(&ih(1)) == *r).then(|| ih(1)), true).await;
        assert!(result.is_err());
        assert!(initiator.await.unwrap_or_else(|e| panic!("{e}")).is_err());
    }

    /// The responder takes the initial payload and plaintext when the
    /// initiator offers only that, as other clients may.
    #[tokio::test]
    async fn the_responder_accepts_an_initial_payload_and_plaintext() {
        let (mut a, b) = tokio::io::duplex(4096);
        let client = tokio::spawn(async move {
            let keys = KeyPair::new();
            a.write_all(&keys.public).await?;
            let mut remote = [0; KEY_LEN];
            a.read_exact(&mut remote).await?;
            let secret = keys.secret(&remote)?;
            let mut write = Rc4::keyed(b"keyA", &secret, &ih(3).0);
            let mut out = hash(&[b"req1", &secret]).to_vec();
            out.extend(
                req2(&ih(3))
                    .iter()
                    .zip(hash(&[b"req3", &secret]))
                    .map(|(a, b)| a ^ b),
            );
            let mut sealed = VC.to_vec();
            sealed.extend_from_slice(&PLAINTEXT.to_be_bytes());
            sealed.extend_from_slice(&3u16.to_be_bytes());
            sealed.extend_from_slice(&[0; 3]);
            sealed.extend_from_slice(&4u16.to_be_bytes());
            sealed.extend_from_slice(b"ping");
            write.apply(&mut sealed);
            out.extend_from_slice(&sealed);
            out.extend_from_slice(b" more");
            a.write_all(&out).await?;
            std::future::pending::<io::Result<()>>().await
        });
        let mut b = b;
        let mut first = vec![0; 20];
        b.read_exact(&mut first)
            .await
            .unwrap_or_else(|e| panic!("{e}"));
        let (mut stream, named) = respond(b, first, |r| (req2(&ih(3)) == *r).then(|| ih(3)), true)
            .await
            .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(named, ih(3));
        assert!(!stream.encrypted());
        let mut got = [0; 9];
        stream
            .read_exact(&mut got)
            .await
            .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(&got, b"ping more");
        client.abort();
    }

    #[tokio::test]
    async fn a_responder_that_requires_encryption_refuses_plaintext_only() {
        let (mut a, b) = tokio::io::duplex(4096);
        tokio::spawn(async move {
            let keys = KeyPair::new();
            a.write_all(&keys.public).await?;
            let mut remote = [0; KEY_LEN];
            a.read_exact(&mut remote).await?;
            let secret = keys.secret(&remote)?;
            let mut write = Rc4::keyed(b"keyA", &secret, &ih(3).0);
            let mut out = hash(&[b"req1", &secret]).to_vec();
            out.extend(
                req2(&ih(3))
                    .iter()
                    .zip(hash(&[b"req3", &secret]))
                    .map(|(a, b)| a ^ b),
            );
            let mut sealed = VC.to_vec();
            sealed.extend_from_slice(&PLAINTEXT.to_be_bytes());
            sealed.extend_from_slice(&[0; 4]);
            write.apply(&mut sealed);
            out.extend_from_slice(&sealed);
            a.write_all(&out).await?;
            std::future::pending::<io::Result<()>>().await
        });
        let mut b = b;
        let mut first = vec![0; 20];
        b.read_exact(&mut first)
            .await
            .unwrap_or_else(|e| panic!("{e}"));
        let result = respond(b, first, |r| (req2(&ih(3)) == *r).then(|| ih(3)), false).await;
        assert!(result.is_err());
    }

    #[test]
    fn replay_returns_the_bytes_taken_first() {
        let rt = tokio::runtime::Builder::new_current_thread().build();
        let Ok(rt) = rt else { return };
        rt.block_on(async {
            let (mut a, b) = tokio::io::duplex(64);
            a.write_all(b" protocol")
                .await
                .unwrap_or_else(|e| panic!("{e}"));
            let mut s = MseStream::replay(b, b"\x13BitTorrent".to_vec());
            let mut got = [0; 20];
            s.read_exact(&mut got)
                .await
                .unwrap_or_else(|e| panic!("{e}"));
            assert_eq!(&got, b"\x13BitTorrent protocol");
        });
    }
}
