use std::{
    fmt::Debug,
    io::{self, Error, ErrorKind},
};

use bytes::{BufMut, Bytes, BytesMut};

/// BEP-3 peer wire protocol message.
#[derive(Clone, PartialEq, Eq)]
pub enum Message {
    /// Zero-length keep-alive heartbeat.
    KeepAlive,
    /// Sender is choking the receiver.
    Choke,
    /// Sender is unchoking the receiver.
    Unchoke,
    /// Sender is interested in pieces held by the receiver.
    Interested,
    /// Sender is no longer interested in pieces held by the receiver.
    NotInterested,
    /// Announces completion/availability of a single piece index.
    Have(u32),
    /// Initial compact bitfield of available pieces.
    Bitfield(Bytes),
    /// Requests a contiguous block `[offset, offset + length)` of `index`.
    Request {
        /// Zero-based piece index.
        index: u32,
        /// Byte offset within the piece.
        offset: u32,
        /// Requested block byte length.
        length: u32,
    },
    /// Delivers a block payload `[offset, offset + data.len())` of `index`.
    Piece {
        /// Zero-based piece index.
        index: u32,
        /// Byte offset within the piece.
        offset: u32,
        /// Raw block bytes.
        data: Bytes,
    },
    /// Cancels an earlier [`Message::Request`].
    Cancel {
        /// Zero-based piece index.
        index: u32,
        /// Byte offset within the piece.
        offset: u32,
        /// Cancelled block byte length.
        length: u32,
    },
}

impl Debug for Message {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::KeepAlive => f.write_str("KeepAlive"),
            Self::Choke => f.write_str("Choke"),
            Self::Unchoke => f.write_str("Unchoke"),
            Self::Bitfield(b) => {
                f.debug_tuple("Bitfield").field(&b.len()).finish()
            }
            Self::Interested => f.write_str("Interested"),
            Self::Have(x) => f.debug_tuple("Have").field(x).finish(),
            Self::NotInterested => f.write_str("NotInterested"),
            Self::Request {
                index,
                offset,
                length,
            } => f
                .debug_struct("Request")
                .field("index", index)
                .field("offset", offset)
                .field("length", length)
                .finish(),
            Self::Piece {
                index,
                offset,
                data,
            } => f
                .debug_struct("Piece")
                .field("index", index)
                .field("offset", offset)
                .field("len", &data.len())
                .finish(),
            Self::Cancel {
                index,
                offset,
                length,
            } => f
                .debug_struct("Cancel")
                .field("index", index)
                .field("offset", offset)
                .field("length", length)
                .finish(),
        }
    }
}

impl Message {
    /// Decodes a non-keepalive peer wire message from `id` and `payload`.
    ///
    /// # Errors
    /// Returns [`ErrorKind::InvalidData`] if `id` is unknown or `payload` length is invalid.
    pub fn decode(id: u8, payload: Bytes) -> io::Result<Self> {
        match id {
            0 => {
                if !payload.is_empty() {
                    return Err(Error::new(
                        ErrorKind::InvalidData,
                        "Choke message must have empty payload",
                    ));
                }
                Ok(Self::Choke)
            }
            1 => {
                if !payload.is_empty() {
                    return Err(Error::new(
                        ErrorKind::InvalidData,
                        "Unchoke message must have empty payload",
                    ));
                }
                Ok(Self::Unchoke)
            }
            2 => {
                if !payload.is_empty() {
                    return Err(Error::new(
                        ErrorKind::InvalidData,
                        "Interested message must have empty payload",
                    ));
                }
                Ok(Self::Interested)
            }
            3 => {
                if !payload.is_empty() {
                    return Err(Error::new(
                        ErrorKind::InvalidData,
                        "NotInterested message must have empty payload",
                    ));
                }
                Ok(Self::NotInterested)
            }
            4 => Self::decode_have(&payload),
            5 => Self::decode_bitfield(payload),
            6 => {
                Self::decode_triple(&payload).map(|(index, offset, length)| {
                    Self::Request {
                        index,
                        offset,
                        length,
                    }
                })
            }
            7 => Self::decode_piece(&payload),
            8 => {
                Self::decode_triple(&payload).map(|(index, offset, length)| {
                    Self::Cancel {
                        index,
                        offset,
                        length,
                    }
                })
            }
            x => Err(Error::new(
                ErrorKind::InvalidData,
                format!("Invalid Id: {x}"),
            )),
        }
    }

    fn decode_have(payload: &[u8]) -> io::Result<Self> {
        let arr: [u8; 4] = payload.try_into().map_err(|_| {
            Error::new(ErrorKind::InvalidData, "Expected 4-byte Have payload")
        })?;
        Ok(Self::Have(u32::from_be_bytes(arr)))
    }

    fn decode_bitfield(payload: Bytes) -> io::Result<Self> {
        if payload.is_empty() {
            Err(Error::new(ErrorKind::InvalidData, "Empty Bitfield"))
        } else {
            Ok(Self::Bitfield(payload))
        }
    }

    fn decode_triple(payload: &[u8]) -> io::Result<(u32, u32, u32)> {
        if payload.len() != 12 {
            return Err(Error::new(
                ErrorKind::InvalidData,
                "Expected 12-byte Request/Cancel payload",
            ));
        }
        let a: [u8; 4] = payload
            .get(0..4)
            .and_then(|s| s.try_into().ok())
            .ok_or_else(|| {
                Error::new(ErrorKind::InvalidData, "Invalid triple index")
            })?;
        let b: [u8; 4] = payload
            .get(4..8)
            .and_then(|s| s.try_into().ok())
            .ok_or_else(|| {
                Error::new(ErrorKind::InvalidData, "Invalid triple offset")
            })?;
        let c: [u8; 4] = payload
            .get(8..12)
            .and_then(|s| s.try_into().ok())
            .ok_or_else(|| {
                Error::new(ErrorKind::InvalidData, "Invalid triple length")
            })?;
        Ok((
            u32::from_be_bytes(a),
            u32::from_be_bytes(b),
            u32::from_be_bytes(c),
        ))
    }

    fn decode_piece(payload: &Bytes) -> io::Result<Self> {
        if payload.len() <= 8 {
            return Err(Error::new(ErrorKind::InvalidData, "Invalid Piece"));
        }
        let index_bytes: [u8; 4] = payload
            .get(0..4)
            .and_then(|s| s.try_into().ok())
            .ok_or_else(|| {
                Error::new(ErrorKind::InvalidData, "Invalid Piece index")
            })?;
        let offset_bytes: [u8; 4] = payload
            .get(4..8)
            .and_then(|s| s.try_into().ok())
            .ok_or_else(|| {
                Error::new(ErrorKind::InvalidData, "Invalid Piece offset")
            })?;
        let index = u32::from_be_bytes(index_bytes);
        let offset = u32::from_be_bytes(offset_bytes);
        let data = payload.slice(8..);

        Ok(Self::Piece {
            index,
            offset,
            data,
        })
    }

    /// Encodes the message into its BEP-3 length-prefixed wire bytes.
    #[must_use]
    pub fn encode(&self) -> Bytes {
        let mut bytes = BytesMut::with_capacity(self.encode_length());
        match self {
            Self::KeepAlive => {
                bytes.put_u32(0);
            }
            Self::Choke => {
                bytes.put_u32(1);
                bytes.put_u8(0);
            }
            Self::Unchoke => {
                bytes.put_u32(1);
                bytes.put_u8(1);
            }
            Self::Interested => {
                bytes.put_u32(1);
                bytes.put_u8(2);
            }
            Self::NotInterested => {
                bytes.put_u32(1);
                bytes.put_u8(3);
            }
            Self::Have(x) => {
                bytes.put_u32(5);
                bytes.put_u8(4);
                bytes.put_u32(*x);
            }
            Self::Bitfield(bitfield) => {
                let msg_len = u32::try_from(bitfield.len().saturating_add(1))
                    .unwrap_or(u32::MAX);
                bytes.put_u32(msg_len);
                bytes.put_u8(5);
                bytes.put_slice(bitfield);
            }
            Self::Request {
                index,
                offset,
                length,
            } => {
                bytes.put_u32(13);
                bytes.put_u8(6);
                bytes.put_u32(*index);
                bytes.put_u32(*offset);
                bytes.put_u32(*length);
            }
            Self::Piece {
                index,
                offset,
                data,
            } => {
                let msg_len = u32::try_from(data.len().saturating_add(9))
                    .unwrap_or(u32::MAX);
                bytes.put_u32(msg_len);
                bytes.put_u8(7);
                bytes.put_u32(*index);
                bytes.put_u32(*offset);
                bytes.put_slice(data);
            }
            Self::Cancel {
                index,
                offset,
                length,
            } => {
                bytes.put_u32(13);
                bytes.put_u8(8);
                bytes.put_u32(*index);
                bytes.put_u32(*offset);
                bytes.put_u32(*length);
            }
        }
        bytes.freeze()
    }

    const fn encode_length(&self) -> usize {
        match self {
            Self::KeepAlive => 4,
            Self::Choke
            | Self::Unchoke
            | Self::Interested
            | Self::NotInterested => 5,
            Self::Have(_) => 9,
            Self::Bitfield(bitfield) => 5 + bitfield.len(),
            Self::Request { .. } | Self::Cancel { .. } => 17,
            Self::Piece { data, .. } => 13 + data.len(),
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]
mod test {
    use crate::peer::Message;
    use bytes::Bytes;

    #[test]
    fn parsing_valid_message() {
        Message::decode(3, Bytes::new()).unwrap();
    }

    #[test]
    fn decoding_invalid_message_id() {
        assert!(Message::decode(9, Bytes::new()).is_err());
    }

    #[test]
    fn decoding_empty_piece() {
        let bytes = Bytes::new();
        assert!(Message::decode(7, bytes).is_err());
    }

    #[test]
    fn decoding_empty_bitfield() {
        assert!(Message::decode(5, Bytes::new()).is_err());
    }

    #[test]
    fn decoding_valid_bitfield() {
        Message::decode(5, vec![1u8; 8].into()).unwrap();
    }

    #[test]
    fn decoding_valid_piece() {
        Message::decode(7, vec![0u8; 10].into()).unwrap();
    }

    #[test]
    fn decoding_and_encoding_request_and_cancel() {
        let req_payload: Bytes =
            [0, 0, 0, 3, 0, 0, 0, 4, 0, 0, 64, 0].as_slice().into();
        let req = Message::decode(6, req_payload).unwrap();
        assert_eq!(
            req,
            Message::Request {
                index: 3,
                offset: 4,
                length: 16384
            }
        );

        let cancel = Message::Cancel {
            index: 7,
            offset: 16384,
            length: 16384,
        };
        let encoded = cancel.encode();
        assert_eq!(encoded.len(), 17);
        assert_eq!(encoded[4], 8);
        let decoded = Message::decode(8, encoded.slice(5..)).unwrap();
        assert_eq!(decoded, cancel);

        assert!(Message::decode(6, vec![0u8; 11].into()).is_err());
        assert!(Message::decode(8, vec![0u8; 13].into()).is_err());
    }

    #[test]
    fn keep_alive_encode_length_matches_output() {
        let msg = Message::KeepAlive;
        assert_eq!(msg.encode_length(), 4);
        assert_eq!(msg.encode().as_ref(), &[0, 0, 0, 0]);
    }

    #[test]
    fn encoding_messages_with_no_payload() {
        assert_eq!([0, 0, 0, 1, 0], Message::Choke.encode().as_ref());
        assert_eq!([0, 0, 0, 1, 1], Message::Unchoke.encode().as_ref());
        assert_eq!([0, 0, 0, 1, 2], Message::Interested.encode().as_ref());
        assert_eq!([0, 0, 0, 1, 3], Message::NotInterested.encode().as_ref());
    }

    #[test]
    fn encoding_request_messages() {
        let message = Message::Request {
            index: 3,
            offset: 4,
            length: 16384,
        };
        let expected_bytes =
            [0, 0, 0, 13, 6, 0, 0, 0, 3, 0, 0, 0, 4, 0, 0, 64, 0];

        assert_eq!(expected_bytes, message.encode().as_ref());
    }

    #[test]
    fn encoding_message_with_bitfield() {
        let bitfield: Bytes = [0b1010_0011, 0b1010_0000].as_ref().into();
        let message = Message::Bitfield(bitfield.clone());
        let mut expected_bytes = vec![0, 0, 0, 3, 5];
        expected_bytes.extend_from_slice(bitfield.as_ref());
        assert_eq!(expected_bytes, message.encode().as_ref());
    }

    #[test]
    fn encoding_message_with_piece() {
        let piece: Bytes = [
            0b1010_0011,
            0b1010_0000,
            0b1010_0011,
            0b1010_0000,
            0b1010_0011,
            0b1010_0000,
        ]
        .as_ref()
        .into();
        let message = Message::Piece {
            index: 3,
            offset: 4,
            data: piece.clone(),
        };

        let mut expected_bytes = vec![0, 0, 0, 15, 7, 0, 0, 0, 3, 0, 0, 0, 4];
        expected_bytes.extend_from_slice(piece.as_ref());

        assert_eq!(expected_bytes, message.encode().as_ref());
    }
}
