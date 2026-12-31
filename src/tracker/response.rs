use std::{borrow::Cow, net::Ipv4Addr};

use bendy::decoding::{Decoder, Object};

use crate::{
    peer::{Peer, id::Id},
    tracker::{Error, Result},
};

/// Decoded BEP-3 / BEP-23 tracker announce response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Response {
    /// Recommended interval between regular announces, in seconds.
    pub interval: u32,
    /// Optional minimum announce interval, in seconds.
    pub min_interval: Option<u32>,
    /// Optional seeder count reported by the tracker.
    pub complete: Option<u32>,
    /// Optional leecher count reported by the tracker.
    pub incomplete: Option<u32>,
    /// Returned peer endpoints.
    pub peers: Vec<Peer>,
}

impl TryFrom<&[u8]> for Response {
    type Error = Error;

    fn try_from(value: &[u8]) -> Result<Self> {
        let mut decoder = Decoder::new(value);
        let obj = decoder
            .next_object()
            .map_err(|e| Error::Bencode(Cow::Owned(e.to_string())))?
            .ok_or(Error::Bencode(Cow::Borrowed("empty tracker response")))?;

        let Object::Dict(mut dict) = obj else {
            return Err(Error::Bencode(Cow::Borrowed(
                "expected top-level bencoded dictionary",
            )));
        };

        let mut failure_reason: Option<String> = None;
        let mut interval: Option<u32> = None;
        let mut min_interval: Option<u32> = None;
        let mut complete: Option<u32> = None;
        let mut incomplete: Option<u32> = None;
        let mut peers: Option<Vec<Peer>> = None;

        while let Some((key, val)) = dict
            .next_pair()
            .map_err(|e| Error::Bencode(Cow::Owned(e.to_string())))?
        {
            match key {
                b"failure reason" => {
                    if let Object::Bytes(b) = val {
                        failure_reason =
                            Some(String::from_utf8_lossy(b).into_owned());
                    }
                }
                b"interval" => {
                    if let Object::Integer(s) = val {
                        interval = s.parse::<u32>().ok();
                    }
                }
                b"min interval" => {
                    if let Object::Integer(s) = val {
                        min_interval = s.parse::<u32>().ok();
                    }
                }
                b"complete" => {
                    if let Object::Integer(s) = val {
                        complete = s.parse::<u32>().ok();
                    }
                }
                b"incomplete" => {
                    if let Object::Integer(s) = val {
                        incomplete = s.parse::<u32>().ok();
                    }
                }
                b"peers" => match val {
                    Object::Bytes(raw) => {
                        peers = Some(parse_compact_peers(raw)?);
                    }
                    Object::List(list) => {
                        peers = Some(parse_dict_peers(list)?);
                    }
                    _ => {
                        return Err(Error::Bencode(Cow::Borrowed(
                            "unexpected type for tracker peers field",
                        )));
                    }
                },
                _ => {
                    skip_object(val)?;
                }
            }
        }

        if let Some(reason) = failure_reason {
            return Err(Error::FailureReason(reason));
        }

        let interval = interval.unwrap_or(900);
        let peers = peers.unwrap_or_default();

        Ok(Self {
            interval,
            min_interval,
            complete,
            incomplete,
            peers,
        })
    }
}

fn skip_object(obj: Object<'_, '_>) -> Result<()> {
    match obj {
        Object::Bytes(_) | Object::Integer(_) => Ok(()),
        Object::List(mut list) => {
            while let Some(item) = list
                .next_object()
                .map_err(|e| Error::Bencode(Cow::Owned(e.to_string())))?
            {
                skip_object(item)?;
            }
            Ok(())
        }
        Object::Dict(mut dict) => {
            while let Some((_, val)) = dict
                .next_pair()
                .map_err(|e| Error::Bencode(Cow::Owned(e.to_string())))?
            {
                skip_object(val)?;
            }
            Ok(())
        }
    }
}

fn parse_compact_peers(raw: &[u8]) -> Result<Vec<Peer>> {
    if !raw.len().is_multiple_of(6) {
        return Err(Error::Bencode(Cow::Owned(format!(
            "compact peers byte length {} is not a multiple of 6",
            raw.len()
        ))));
    }

    let (chunks, _) = raw.as_chunks::<6>();
    let peers = chunks
        .iter()
        .map(|chunk| {
            let ip = Ipv4Addr::new(chunk[0], chunk[1], chunk[2], chunk[3]);
            let port = u16::from_be_bytes([chunk[4], chunk[5]]);
            Peer::new(ip, port)
        })
        .collect();
    Ok(peers)
}

fn parse_dict_peers(
    mut list: bendy::decoding::ListDecoder<'_, '_>,
) -> Result<Vec<Peer>> {
    let mut peers = Vec::new();
    while let Some(item) = list
        .next_object()
        .map_err(|e| Error::Bencode(Cow::Owned(e.to_string())))?
    {
        let Object::Dict(mut dict) = item else {
            return Err(Error::Bencode(Cow::Borrowed(
                "expected dictionary inside peers list",
            )));
        };

        let mut ip: Option<Ipv4Addr> = None;
        let mut port: Option<u16> = None;
        let mut id: Option<Id> = None;

        while let Some((k, v)) = dict
            .next_pair()
            .map_err(|e| Error::Bencode(Cow::Owned(e.to_string())))?
        {
            match k {
                b"ip" => {
                    if let Object::Bytes(b) = v {
                        let s = std::str::from_utf8(b).map_err(|e| {
                            Error::Bencode(Cow::Owned(e.to_string()))
                        })?;
                        ip = s.parse::<Ipv4Addr>().ok();
                    }
                }
                b"port" => {
                    if let Object::Integer(s) = v {
                        port = s.parse::<u16>().ok();
                    }
                }
                b"peer id" | b"id" => {
                    if let Object::Bytes(b) = v
                        && let Ok(arr) = <[u8; 20]>::try_from(b)
                    {
                        id = Some(Id::from(arr));
                    }
                }
                _ => {
                    skip_object(v)?;
                }
            }
        }

        if let (Some(ip), Some(port)) = (ip, port) {
            peers.push(Peer { ip, port, id });
        }
    }
    Ok(peers)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    #[test]
    fn parsing_valid_dict_response() {
        let response =
            b"d8:intervali900e5:peersld2:ip7:0.0.0.04:porti3421eed2:ip7:1.2.3.44:porti1234eeee";
        let expected = Response {
            interval: 900,
            min_interval: None,
            complete: None,
            incomplete: None,
            peers: vec![
                Peer::new(Ipv4Addr::UNSPECIFIED, 3421),
                Peer::new(Ipv4Addr::new(1, 2, 3, 4), 1234),
            ],
        };

        let parsed = Response::try_from(response.as_slice()).unwrap();
        assert_eq!(expected, parsed);
    }

    #[test]
    fn parsing_compact_bep23_peers() {
        let mut raw = b"d8:intervali1800e5:peers12:".to_vec();
        raw.extend_from_slice(&[127, 0, 0, 1, 0x1A, 0xE1]); // 127.0.0.1:6881
        raw.extend_from_slice(&[192, 168, 1, 10, 0xC8, 0xD5]); // 192.168.1.10:51413
        raw.push(b'e');

        let parsed = Response::try_from(raw.as_slice()).unwrap();
        assert_eq!(parsed.interval, 1800);
        assert_eq!(
            parsed.peers,
            vec![
                Peer::new(Ipv4Addr::LOCALHOST, 6881),
                Peer::new(Ipv4Addr::new(192, 168, 1, 10), 51413),
            ]
        );
    }

    #[test]
    fn rejects_invalid_compact_length_and_failure_reason() {
        let bad_compact = b"d8:intervali900e5:peers5:12345e";
        assert!(Response::try_from(bad_compact.as_slice()).is_err());

        let failure = b"d14:failure reason12:invalid hash8:intervali900ee";
        assert!(matches!(
            Response::try_from(failure.as_slice()),
            Err(Error::FailureReason(msg)) if msg == "invalid hash"
        ));

        let truncated =
            b"d8:intervali900e5:peersld2:ip7:0.0.0.04:porti3421eed2:ip7:1.2.3.44:porti1234ee";
        assert!(Response::try_from(truncated.as_slice()).is_err());
    }
}
