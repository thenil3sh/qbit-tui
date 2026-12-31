use serde::{Deserialize, Serialize};
use sha1::{Digest, Sha1};
use std::{
    fmt::{Debug, Display, Write as _},
    ops::Deref,
};

use crate::torrent::RawInfo;

/// 20-byte SHA-1 digest of a torrent's bencoded `info` dictionary.
#[derive(Default, Deserialize, Clone, Copy, Serialize, PartialEq, Eq, Hash)]
pub struct InfoHash {
    hash: [u8; 20],
}

impl From<[u8; 20]> for InfoHash {
    fn from(value: [u8; 20]) -> Self {
        Self { hash: value }
    }
}

impl From<&RawInfo> for InfoHash {
    fn from(raw_info: &RawInfo) -> Self {
        let mut hasher = Sha1::new();
        let buffer: &[u8] = raw_info.as_ref();
        hasher.update(buffer);
        let hash: [u8; 20] = hasher.finalize().into();
        Self { hash }
    }
}

impl Display for InfoHash {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for x in &self.hash {
            write!(f, "{x:02x}")?;
        }
        Ok(())
    }
}

impl Debug for InfoHash {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "\"{self}\"")
    }
}

impl InfoHash {
    /// Formats the 20-byte info-hash as uppercase percent-encoded bytes for tracker URLs.
    #[must_use]
    pub fn to_url_encoded(&self) -> String {
        let mut out = String::with_capacity(60);
        for x in &self.hash {
            let _ = write!(out, "%{x:02X}");
        }
        out
    }

    /// Formats the 20-byte info-hash as a 40-character lowercase hexadecimal string.
    #[must_use]
    pub fn to_hex_lower(&self) -> String {
        self.to_string()
    }
}

impl Deref for InfoHash {
    type Target = [u8; 20];
    fn deref(&self) -> &Self::Target {
        &self.hash
    }
}

impl AsRef<[u8]> for InfoHash {
    fn as_ref(&self) -> &[u8] {
        &self.hash
    }
}

#[cfg(test)]
mod tests {
    use super::InfoHash;

    #[test]
    fn zero_padded_hex_is_always_40_chars() {
        let hash = InfoHash::from([0x00; 20]);
        assert_eq!(hash.to_string(), "0".repeat(40));
        assert_eq!(hash.to_hex_lower(), "0".repeat(40));

        let mut bytes = [0u8; 20];
        bytes[0] = 0x05;
        bytes[19] = 0x0a;
        let hash = InfoHash::from(bytes);
        let hex = hash.to_hex_lower();
        assert_eq!(hex.len(), 40);
        assert!(hex.starts_with("05"));
        assert!(hex.ends_with("0a"));
    }
}
