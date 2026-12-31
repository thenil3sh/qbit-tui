use std::{collections::HashSet, fmt::Debug, fs, path::Path};

use bendy::decoding::Object;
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

/// Parsed `.torrent` metainfo file (BEP-3 / BEP-12 / BEP-19).
#[derive(Debug, Deserialize)]
pub struct Metadata {
    /// Primary tracker announce URL, if present.
    #[serde(default, deserialize_with = "some_from_value")]
    pub announce: Option<String>,
    /// Tiered backup tracker announce URLs (`announce-list`).
    #[serde(rename = "announce-list", default)]
    pub announce_list: Vec<Vec<String>>,
    /// Client/tool identifier recorded in `created by`.
    #[serde(
        rename = "created by",
        default,
        deserialize_with = "some_from_value"
    )]
    pub created_by: Option<String>,
    /// Unix timestamp recorded in `creation date`.
    #[serde(
        rename = "creation date",
        default,
        deserialize_with = "some_from_value"
    )]
    pub creation_date: Option<u64>,

    /// Parsed `info` dictionary.
    pub info: Info,

    /// SHA-1 digest of the exact bencoded `info` dictionary bytes.
    #[serde(skip_deserializing, default)]
    pub info_hash: InfoHash,

    #[serde(skip_deserializing, default)]
    info_byte: RawInfo,

    /// Optional web-seed URLs (`url-list`).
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

    /// Asynchronously reads and parses a `.torrent` file from disk.
    ///
    /// # Errors
    /// Returns [`torrent::Error::Io`] if reading the file fails, or bencode errors
    /// if the file is malformed.
    pub async fn from_file_async<T: AsRef<Path>>(
        file: T,
    ) -> torrent::Result<Self> {
        let bytes = tokio::fs::read(file.as_ref()).await?;
        Self::from_bytes(&bytes)
    }

    /// Parses bencoded `.torrent` bytes in a single pass, extracting raw `info`
    /// bytes and computing `info_hash`.
    ///
    /// # Errors
    /// Returns [`torrent::Error`] if bencode decoding fails or the `info` dictionary is missing.
    pub fn from_bytes(bytes: &[u8]) -> torrent::Result<Self> {
        let mut decoder = bendy::decoding::Decoder::new(bytes);
        let root = decoder
            .next_object()
            .map_err(|e| Error::BencodeDecode(e.to_string()))?
            .ok_or(Error::InvalidTorrent("empty torrent file"))?;
        let Object::Dict(mut dict) = root else {
            return Err(Error::InvalidTorrent(
                "expected a top-level bencoded dictionary",
            ));
        };

        let mut announce = None;
        let mut announce_list = Vec::new();
        let mut created_by = None;
        let mut creation_date = None;
        let mut url_list = Vec::new();
        let mut parsed_info: Option<(Info, RawInfo, InfoHash)> = None;

        while let Some((key, val)) = dict
            .next_pair()
            .map_err(|e| Error::BencodeDecode(e.to_string()))?
        {
            match key {
                b"announce" => {
                    announce = Some(decode_utf8_string(&val, "announce")?);
                }
                b"announce-list" => {
                    announce_list = decode_announce_list(val)?;
                }
                b"created by" => {
                    let Object::Bytes(raw) = val else {
                        return Err(Error::InvalidTorrent("created by"));
                    };
                    created_by =
                        Some(String::from_utf8_lossy(raw).into_owned());
                }
                b"creation date" => {
                    let Object::Integer(raw) = val else {
                        return Err(Error::InvalidTorrent(
                            "expected integer for creation date",
                        ));
                    };
                    let ts = raw.parse::<u64>().map_err(|_| {
                        Error::InvalidTorrent("invalid creation date integer")
                    })?;
                    creation_date = Some(ts);
                }
                b"url-list" => {
                    url_list = decode_url_list(val)?;
                }
                b"info" => {
                    parsed_info = Some(Self::scrape_raw_info(val)?);
                }
                _ => skip_bencode_object(val)?,
            }
        }

        let (info, info_byte, info_hash) = parsed_info
            .ok_or(Error::InvalidTorrent("missing info dictionary"))?;

        Ok(Self {
            announce,
            announce_list,
            created_by,
            creation_date,
            info,
            info_hash,
            info_byte,
            url_list,
        })
    }

    /// Returns the raw bencoded bytes of the `info` dictionary.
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

    fn scrape_raw_info(
        val: Object<'_, '_>,
    ) -> torrent::Result<(Info, RawInfo, InfoHash)> {
        let Object::Dict(dict) = val else {
            return Err(Error::InvalidTorrent(
                "info field is not a dictionary",
            ));
        };
        let raw = dict
            .into_raw()
            .map_err(|e| Error::BencodeDecode(e.to_string()))?;
        let info: Info = bendy::serde::from_bytes(raw)?;
        let raw_info = RawInfo::from(raw.to_vec());
        let info_hash = InfoHash::from(&raw_info);
        Ok((info, raw_info, info_hash))
    }
}

fn decode_utf8_string(
    val: &Object<'_, '_>,
    field: &'static str,
) -> torrent::Result<String> {
    let Object::Bytes(bytes) = val else {
        return Err(Error::InvalidTorrent(field));
    };
    let s = std::str::from_utf8(bytes)
        .map_err(|_| Error::InvalidTorrent("non-UTF-8 string in metadata"))?;
    Ok(s.to_string())
}

fn decode_announce_list(
    val: Object<'_, '_>,
) -> torrent::Result<Vec<Vec<String>>> {
    let Object::List(mut outer) = val else {
        return Err(Error::InvalidTorrent("announce-list is not a list"));
    };
    let mut tiers = Vec::new();
    while let Some(tier_obj) = outer
        .next_object()
        .map_err(|e| Error::BencodeDecode(e.to_string()))?
    {
        let Object::List(mut inner) = tier_obj else {
            return Err(Error::InvalidTorrent(
                "announce-list tier is not a list",
            ));
        };
        let mut urls = Vec::new();
        while let Some(url_obj) = inner
            .next_object()
            .map_err(|e| Error::BencodeDecode(e.to_string()))?
        {
            urls.push(decode_utf8_string(&url_obj, "announce-list url")?);
        }
        tiers.push(urls);
    }
    Ok(tiers)
}

fn decode_url_list(val: Object<'_, '_>) -> torrent::Result<Vec<String>> {
    match val {
        Object::Bytes(bytes) => {
            let s = std::str::from_utf8(bytes).map_err(|_| {
                Error::InvalidTorrent("non-UTF-8 string in url-list")
            })?;
            Ok(if s.is_empty() {
                Vec::new()
            } else {
                vec![s.to_string()]
            })
        }
        Object::List(mut list) => {
            let mut out = Vec::new();
            while let Some(item) = list
                .next_object()
                .map_err(|e| Error::BencodeDecode(e.to_string()))?
            {
                let s = decode_utf8_string(&item, "url-list entry")?;
                if !s.is_empty() {
                    out.push(s);
                }
            }
            Ok(out)
        }
        _ => Err(Error::InvalidTorrent("url-list must be string or list")),
    }
}

fn skip_bencode_object(obj: Object<'_, '_>) -> torrent::Result<()> {
    match obj {
        Object::Bytes(_) | Object::Integer(_) => Ok(()),
        Object::List(mut list) => {
            while let Some(item) = list
                .next_object()
                .map_err(|e| Error::BencodeDecode(e.to_string()))?
            {
                skip_bencode_object(item)?;
            }
            Ok(())
        }
        Object::Dict(mut dict) => {
            while let Some((_, val)) = dict
                .next_pair()
                .map_err(|e| Error::BencodeDecode(e.to_string()))?
            {
                skip_bencode_object(val)?;
            }
            Ok(())
        }
    }
}

impl Metadata {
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
        let mib = crate::u64_to_f64(bytes) / (1024.0 * 1024.0);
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
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    #[test]
    fn parses_minimal_bep3_torrent_without_optional_fields() {
        let bencoded = b"d8:announce18:http://127.0.0.1/a4:infod6:lengthi16384e4:name8:test.bin12:piece lengthi16384e6:pieces20:12345678901234567890ee";
        let meta = Metadata::from_bytes(bencoded).unwrap();
        assert_eq!(meta.announce.as_deref(), Some("http://127.0.0.1/a"));
        assert!(meta.created_by.is_none());
        assert!(meta.creation_date.is_none());
        assert_eq!(meta.url_list, Vec::<String>::new());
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
            "b5641b50d87b711136979587924e52778339e700"
        );
    }

    #[test]
    fn parses_non_utf8_created_by_lossily() {
        let mut raw = b"d10:created by6:test".to_vec();
        raw.extend_from_slice(&[0xff, 0xfe]);
        raw.extend_from_slice(
            b"4:infod6:lengthi16384e4:name8:test.bin12:piece lengthi16384e6:pieces20:12345678901234567890ee",
        );
        let meta = Metadata::from_bytes(&raw).unwrap();
        assert!(meta.created_by.as_deref().unwrap().starts_with("test"));
    }
}
