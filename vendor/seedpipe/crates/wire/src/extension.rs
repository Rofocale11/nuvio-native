//! Our side of the BEP 10 extension handshake.
//!
//! Written by hand rather than through the codec's `ExtendedHandshake`: that one
//! offers both extensions to every peer, while a private torrent (BEP 27) must
//! not offer ut_pex, and it cannot leave a key out of `m` (bencode has no `None`).

use librqbit_peer_protocol::{MY_EXTENDED_UT_METADATA, MY_EXTENDED_UT_PEX};

/// The extensions and limits our extended handshake announces. Incoming
/// extension messages are decoded by the ids in [`MY_EXTENDED_UT_METADATA`] and
/// [`MY_EXTENDED_UT_PEX`], so those are the ids offered.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ExtendedHello<'a> {
    /// Offer ut_metadata (BEP 9) for an info dictionary of this many bytes.
    pub metadata_size: Option<u32>,
    /// Offer ut_pex (BEP 11).
    pub pex: bool,
    /// The port peers can dial us on; 0 (not listening) leaves it out.
    pub port: u16,
    /// Requests from one peer we queue before refusing more.
    pub reqq: u32,
    /// Client name and version.
    pub client: &'a str,
}

impl ExtendedHello<'_> {
    /// Append the whole extended message (length prefix, id 20, extended id 0,
    /// the bencoded dictionary with its keys sorted) to `out`.
    pub fn encode(&self, out: &mut Vec<u8>) {
        let mut dict = Vec::with_capacity(96);
        dict.push(b'd');
        dict.extend_from_slice(b"1:md");
        if self.metadata_size.is_some() {
            int(&mut dict, b"ut_metadata", MY_EXTENDED_UT_METADATA.into());
        }
        if self.pex {
            int(&mut dict, b"ut_pex", MY_EXTENDED_UT_PEX.into());
        }
        dict.push(b'e');
        if let Some(size) = self.metadata_size {
            int(&mut dict, b"metadata_size", size.into());
        }
        if self.port != 0 {
            int(&mut dict, b"p", self.port.into());
        }
        int(&mut dict, b"reqq", self.reqq.into());
        bytes(&mut dict, b"v", self.client.as_bytes());
        dict.push(b'e');
        let len = u32::try_from(dict.len() + 2).unwrap_or(u32::MAX);
        out.extend_from_slice(&len.to_be_bytes());
        out.extend_from_slice(&[20, 0]);
        out.extend_from_slice(&dict);
    }
}

fn bytes(out: &mut Vec<u8>, key: &[u8], value: &[u8]) {
    string(out, key);
    string(out, value);
}

fn int(out: &mut Vec<u8>, key: &[u8], value: u64) {
    string(out, key);
    out.push(b'i');
    out.extend_from_slice(value.to_string().as_bytes());
    out.push(b'e');
}

fn string(out: &mut Vec<u8>, s: &[u8]) {
    out.extend_from_slice(s.len().to_string().as_bytes());
    out.push(b':');
    out.extend_from_slice(s);
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use librqbit_peer_protocol::{
        DoubleBufHelper,
        extended::{ExtendedMessage, PeerExtendedMessageIds},
    };

    use super::*;

    #[test]
    fn it_offers_metadata_and_pex_with_the_codec_ids() {
        let mut out = Vec::new();
        ExtendedHello {
            metadata_size: Some(31_337),
            pex: true,
            port: 6881,
            reqq: 32,
            client: "client 1.0",
        }
        .encode(&mut out);
        let len = u32::from_be_bytes(out[..4].try_into().unwrap()) as usize;
        assert_eq!(len, out.len() - 4);
        assert_eq!(out[4], 20);
        let ExtendedMessage::Handshake(hello) =
            ExtendedMessage::deserialize(DoubleBufHelper::new(&out[5..], &[])).unwrap()
        else {
            panic!("not a handshake")
        };
        assert_eq!(hello.m, PeerExtendedMessageIds::my());
        assert_eq!(hello.metadata_size, Some(31_337));
        assert_eq!(hello.port(), Some(6881));
        assert_eq!(hello.reqq, Some(32));
        assert_eq!(
            hello.v.as_ref().map(|v| v.as_ref()),
            Some(&b"client 1.0"[..])
        );
    }

    /// A hello that offers nothing leaves `m` empty and names no size or port.
    #[test]
    fn a_private_hello_offers_nothing() {
        let mut out = Vec::new();
        ExtendedHello {
            reqq: 32,
            client: "x",
            ..ExtendedHello::default()
        }
        .encode(&mut out);
        let ExtendedMessage::Handshake(hello) =
            ExtendedMessage::deserialize(DoubleBufHelper::new(&out[5..], &[])).unwrap()
        else {
            panic!("not a handshake")
        };
        assert_eq!(hello.m, PeerExtendedMessageIds::default());
        assert_eq!(hello.metadata_size, None);
        assert_eq!(hello.port(), None);
    }
}
