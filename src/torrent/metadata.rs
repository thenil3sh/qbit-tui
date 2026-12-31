use std::{collections::HashSet, fmt::Debug, fs, path::Path};

use bendy::decoding::Object::Dict;
use serde::{Deserialize, Deserializer};

use crate::torrent::{self, Error, Info, InfoHash, RawInfo};

fn some_from_value<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(deserializer).map(Some)
}

fn deserialize_url_list<'de, D>(
    deserializer: D,
) -> Result<Vec<String>, D::Error>
where
    D: Deserializer<'de>,
{
    struct UrlListVisitor;

    impl<'de> serde::de::Visitor<'de> for UrlListVisitor {
        type Value = Vec<String>;

        fn expecting(
            &self,
            formatter: &mut std::fmt::Formatter<'_>,
        ) -> std::fmt::Result {
            formatter.write_str("a url string or list of url strings")
        }

        fn visit_str<E>(self, v: &str) -> Result<Self::Value, E>
        where
            E: serde::de::Error,
        {
            Ok(if v.is_empty() {
                Vec::new()
            } else {
                vec![v.to_string()]
            })
        }

        fn visit_bytes<E>(self, v: &[u8]) -> Result<Self::Value, E>
        where
            E: serde::de::Error,
        {
            let s = std::str::from_utf8(v).map_err(serde::de::Error::custom)?;
            self.visit_str(s)
        }

        fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
        where
            A: serde::de::SeqAccess<'de>,
        {
            let mut out = Vec::new();
            while let Some(item) = seq.next_element::<String>()? {
                if !item.is_empty() {
                    out.push(item);
                }
            }
            Ok(out)
        }
    }

    deserializer.deserialize_any(UrlListVisitor)
}

#[derive(Debug, Deserialize)]
pub struct Metadata {
    #[serde(default, deserialize_with = "some_from_value")]
    pub announce: Option<String>,
    #[serde(rename = "announce-list", default)]
    pub announce_list: Vec<Vec<String>>,
    #[serde(
        rename = "created by",
        default,
        deserialize_with = "some_from_value"
    )]
    pub created_by: Option<String>,
    #[serde(
        rename = "creation date",
        default,
        deserialize_with = "some_from_value"
    )]
    pub creation_date: Option<u64>,

    pub info: Info,

    #[serde(default)]
    pub info_hash: InfoHash,

    #[serde(default)]
    info_byte: RawInfo,

    #[serde(
        rename = "url-list",
        default,
        deserialize_with = "deserialize_url_list"
    )]
    pub url_list: Vec<String>,
}

impl Metadata {
    /// Parses a `.torrent` file from disk, extracting raw `info` bytes and computing `info_hash`.
    ///
    /// # Errors
    /// Returns [`torrent::Error::Io`] if reading the file fails, or deserialisation/bencode errors
    /// if the file is malformed.
    pub fn from_file<T: AsRef<Path>>(file: T) -> torrent::Result<Self> {
        let bytes = fs::read(file.as_ref())?;
        Self::from_bytes(&bytes)
    }

    /// Parses bencoded `.torrent` bytes, extracting raw `info` bytes and computing `info_hash`.
    ///
    /// # Errors
    /// Returns [`torrent::Error`] if bencode decoding fails or the `info` dictionary is missing.
    pub fn from_bytes(bytes: &[u8]) -> torrent::Result<Self> {
        let mut metadata: Self = bendy::serde::from_bytes(bytes)?;
        let raw_info = RawInfo::from(Self::scrap_raw_info(bytes)?);
        let info_hash = InfoHash::from(&raw_info);
        metadata.info_byte = raw_info;
        metadata.info_hash = info_hash;
        Ok(metadata)
    }

    #[must_use]
    pub fn info_byte(&self) -> &[u8] {
        self.info_byte.as_ref()
    }

    /// Returns all tracker URLs in priority order (`announce`, then flattened `announce-list`),
    /// deduplicated while preserving order.
    #[must_use]
    pub fn tracker_urls(&self) -> Vec<&str> {
        let mut seen = HashSet::new();
        let mut urls = Vec::new();

        if let Some(primary) = self.announce.as_deref()
            && !primary.is_empty()
            && seen.insert(primary)
        {
            urls.push(primary);
        }

        for tier in &self.announce_list {
            for url in tier {
                if !url.is_empty() && seen.insert(url.as_str()) {
                    urls.push(url.as_str());
                }
            }
        }

        urls
    }

    fn scrap_raw_info(buffer: &[u8]) -> torrent::Result<Vec<u8>> {
        let mut decoder = bendy::decoding::Decoder::new(buffer);

        let torrent_object = decoder
            .next_object()
            .map_err(|e| Error::BencodeDecode(e.to_string()))?
            .ok_or(Error::InvalidTorrent("empty torrent file"))?;
        let Dict(mut dict) = torrent_object else {
            return Err(Error::InvalidTorrent(
                "expected a top-level bencoded dictionary",
            ));
        };

        while let Ok(Some(object)) = dict.next_pair() {
            if let (b"info", Dict(x)) = object {
                let raw = x
                    .into_raw()
                    .map_err(|e| Error::BencodeDecode(e.to_string()))?;
                return Ok(raw.to_vec());
            }
        }
        Err(Error::InvalidTorrent("missing info dictionary"))
    }

    /// Gives out fake metadata (only for tests).
    #[cfg(test)]
    pub(crate) fn fake() -> Self {
        use crate::torrent::info::FileMode;
        use serde_bytes::ByteBuf;

        let piece_length = 16 * 1024u64;
        let length = piece_length;

        Self {
            announce: None,
            announce_list: Vec::new(),
            created_by: None,
            creation_date: None,
            info: Info {
                file_mode: FileMode::Single { length },
                name: "fake".to_string(),
                piece_length: 16 * 1024,
                pieces: ByteBuf::from(vec![0u8; 20]),
            },
            info_hash: InfoHash::from([0u8; 20]),
            info_byte: RawInfo(Vec::new()),
            url_list: Vec::new(),
        }
    }
}

impl Debug for Info {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let bytes = self.total_length();
        let hi = u32::try_from(bytes >> 32).unwrap_or(0);
        let lo = u32::try_from(bytes & u64::from(u32::MAX)).unwrap_or(0);
        let mib = f64::from(hi).mul_add(4_294_967_296.0, f64::from(lo))
            / (1024.0 * 1024.0);
        f.debug_struct("Info")
            .field("length", &format!("{bytes} bytes ({mib:.2} MiB)"))
            .field("name", &self.name)
            .field("piece_size", &self.piece_length)
            .field("file_mode", &self.file_mode)
            .field("pieces", &"[ ... ]")
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_minimal_bep3_torrent_without_optional_fields() {
        let bencoded = b"d8:announce18:http://127.0.0.1/a4:infod6:lengthi16384e4:name8:test.bin12:piece lengthi16384e6:pieces20:12345678901234567890ee";
        let meta = Metadata::from_bytes(bencoded).unwrap();
        assert_eq!(meta.announce.as_deref(), Some("http://127.0.0.1/a"));
        assert!(meta.created_by.is_none());
        assert!(meta.creation_date.is_none());
        assert!(meta.url_list.is_empty());
        assert_eq!(meta.tracker_urls(), vec!["http://127.0.0.1/a"]);
    }

    #[test]
    fn parses_single_string_url_list_and_announce_list() {
        let bencoded = b"d13:announce-listll18:http://127.0.0.1/ael17:udp://127.0.0.1:9ee4:infod6:lengthi16384e4:name8:test.bin12:piece lengthi16384e6:pieces20:12345678901234567890e8:url-list18:http://127.0.0.1/be";
        let meta = Metadata::from_bytes(bencoded).unwrap();
        assert_eq!(
            meta.tracker_urls(),
            vec!["http://127.0.0.1/a", "udp://127.0.0.1:9"]
        );
        assert_eq!(meta.url_list, vec!["http://127.0.0.1/b"]);
    }

    #[test]
    fn rejects_invalid_or_empty_torrent_without_panicking() {
        assert!(Metadata::from_bytes(b"").is_err());
        assert!(Metadata::from_bytes(b"not bencode").is_err());
        assert!(
            Metadata::from_file("/nonexistent/path/to/torrent.torrent")
                .is_err()
        );
    }

    #[test]
    fn parses_debian_fixture_cleanly() {
        let meta = Metadata::from_file("test/debian.torrent").unwrap();
        assert_eq!(
            meta.info_hash.to_hex_lower(),
            "7f23b66ebc763f6d931e999583adfd22a7d796fa"
        );
    }
}
