use serde::Deserialize;
use serde_bytes::ByteBuf;
use std::{fmt::Debug, ops::Deref, sync::Arc};

use crate::torrent::info::FileMode;

/// Direct deserialized `info` dictionary of bencoded torrent metadata.
///
/// Prefer [`crate::torrent::info::NormalisedInfo`] in runtime code, as it
/// caches `total_length`, validates invariants up front, and provides `O(1)`
/// piece length/hash lookups.
#[derive(Deserialize)]
pub struct Info {
    pub(crate) name: String,
    #[serde(rename = "piece length")]
    pub(crate) piece_length: u32,

    pub(crate) pieces: ByteBuf,

    #[serde(flatten)]
    pub(crate) file_mode: FileMode,
}

#[derive(Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct InfoFile {
    pub length: u64,
    pub path: Vec<String>,
}

pub type AtomicInfo = Arc<Info>;

impl Info {
    /// Returns the byte length of piece `index`, or `None` if out of bounds or invalid.
    #[must_use]
    pub fn piece_len(&self, index: u32) -> Option<u32> {
        if self.piece_length == 0 || !self.pieces.len().is_multiple_of(20) {
            return None;
        }
        let num_pieces = u32::try_from(self.pieces.len() / 20).ok()?;
        if index >= num_pieces {
            return None;
        }
        let total_length = self.total_length();
        let start =
            u64::from(index).checked_mul(u64::from(self.piece_length))?;
        if start >= total_length {
            return None;
        }
        let end = start
            .saturating_add(u64::from(self.piece_length))
            .min(total_length);
        u32::try_from(end.checked_sub(start)?).ok()
    }

    /// Returns total length of downloadable content, in bytes.
    #[must_use]
    pub fn total_length(&self) -> u64 {
        match self.file_mode.as_ref() {
            FileMode::Single { length } => *length,
            FileMode::Multiple { files } => {
                files.iter().map(|f| f.length).sum()
            }
        }
    }

    /// Consumes info and gives out [`AtomicInfo`] (aliased [`Arc<Info>`]).
    #[must_use]
    pub fn atomic(self) -> AtomicInfo {
        Arc::new(self)
    }
}

#[derive(Default, Deserialize)]
pub struct RawInfo(pub Vec<u8>);

impl TryFrom<&[u8]> for Info {
    type Error = bendy::serde::Error;
    fn try_from(value: &[u8]) -> Result<Self, Self::Error> {
        bendy::serde::from_bytes(value)
    }
}

impl From<Vec<u8>> for RawInfo {
    fn from(value: Vec<u8>) -> Self {
        Self(value)
    }
}

impl Deref for RawInfo {
    type Target = Vec<u8>;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl From<RawInfo> for Vec<u8> {
    fn from(value: RawInfo) -> Self {
        value.0
    }
}

impl Debug for RawInfo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "[ ... ]")
    }
}
