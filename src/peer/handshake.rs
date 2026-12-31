use std::io;

use crate::{
    peer,
    torrent::{self, InfoHash},
};

const PROTOCOL_HEADER: &[u8; 19] = b"BitTorrent protocol";

/// Fixed 68-byte BEP-3 `BitTorrent` peer handshake packet.
#[derive(Clone, Copy, Debug)]
pub struct Handshake([u8; 68]);

impl Handshake {
    /// Returns raw handshaking template leaving `info_hash` bytes (`28..48`) zeroed.
    fn raw(peer_id: peer::id::Id) -> [u8; 68] {
        let mut buffer = [0u8; 68];
        buffer[0] = 19;
        buffer[1..20].copy_from_slice(PROTOCOL_HEADER);
        buffer[48..].copy_from_slice(peer_id.as_bytes());

        buffer
    }

    /// Builds a 68-byte `BitTorrent` handshake for `info_hash` using the default process `peer_id`.
    #[must_use]
    pub fn new(info_hash: &InfoHash) -> Self {
        Self::with_peer_id(info_hash, *peer::ID)
    }

    /// Builds a 68-byte `BitTorrent` handshake for `info_hash` and an explicit `peer_id`.
    #[must_use]
    pub fn with_peer_id(info_hash: &InfoHash, peer_id: peer::id::Id) -> Self {
        let mut buffer = Self::raw(peer_id);
        buffer[28..48].copy_from_slice(info_hash.as_ref());

        Self(buffer)
    }

    /// Returns the 68-byte wire representation (BEP-3).
    #[must_use]
    pub const fn bytes(&self) -> &[u8; 68] {
        &self.0
    }

    /// Validates an incoming 68-byte handshake response against our expected `info_hash`,
    /// returning the remote peer's 20-byte `peer_id`.
    ///
    /// # Errors
    /// Returns [`io::ErrorKind::InvalidData`] if the protocol header or `info_hash` mismatches.
    pub fn validate_response(
        &self,
        response: &[u8; 68],
    ) -> io::Result<[u8; 20]> {
        let (remote_hash, remote_peer_id) = Self::parse(response)?;
        if remote_hash.as_ref() != &self.0[28..48] {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "peer handshake info_hash mismatch",
            ));
        }
        Ok(remote_peer_id)
    }

    /// Parses and validates the protocol prefix of a 68-byte handshake,
    /// returning `(info_hash, peer_id)`.
    ///
    /// # Errors
    /// Returns [`io::ErrorKind::InvalidData`] if `pstrlen != 19` or `pstr != b"BitTorrent protocol"`.
    pub fn parse(bytes: &[u8; 68]) -> io::Result<(InfoHash, [u8; 20])> {
        if bytes[0] != 19 || &bytes[1..20] != PROTOCOL_HEADER {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid BitTorrent protocol header in handshake",
            ));
        }
        let mut info_hash = [0u8; 20];
        info_hash.copy_from_slice(&bytes[28..48]);

        let mut peer_id = [0u8; 20];
        peer_id.copy_from_slice(&bytes[48..68]);

        Ok((InfoHash::from(info_hash), peer_id))
    }
}

impl From<torrent::Metadata> for Handshake {
    fn from(metadata: torrent::Metadata) -> Self {
        Self::new(&metadata.info_hash)
    }
}

impl From<&InfoHash> for Handshake {
    fn from(info_hash: &InfoHash) -> Self {
        Self::new(info_hash)
    }
}

impl From<&[u8; 20]> for Handshake {
    fn from(info_hash: &[u8; 20]) -> Self {
        let mut raw_buf = Self::raw(*peer::ID);
        raw_buf[28..48].copy_from_slice(info_hash);
        Self(raw_buf)
    }
}

impl AsRef<[u8; 68]> for Handshake {
    fn as_ref(&self) -> &[u8; 68] {
        &self.0
    }
}

impl AsMut<[u8; 68]> for Handshake {
    fn as_mut(&mut self) -> &mut [u8; 68] {
        &mut self.0
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    #[test]
    fn validates_matching_handshake_and_rejects_mismatch() {
        let hash = InfoHash::from([0x42; 20]);
        let hs = Handshake::new(&hash);

        let mut peer_hs = *Handshake::new(&hash).bytes();
        peer_hs[48..68].copy_from_slice(b"-TEST01-123456789012");
        let peer_id = hs.validate_response(&peer_hs).unwrap();
        assert_eq!(&peer_id, b"-TEST01-123456789012");

        let mut bad_hash = peer_hs;
        bad_hash[28] ^= 0xff;
        assert!(hs.validate_response(&bad_hash).is_err());

        let mut bad_proto = peer_hs;
        bad_proto[1] = b'X';
        assert!(hs.validate_response(&bad_proto).is_err());
    }
}
