use serde_bytes::ByteBuf;
use std::{path::PathBuf, sync::Arc};

use crate::torrent::{
    self, Error, Info, InfoHash, Metadata, RawInfo, info::FileMode,
};

/// Validated, pre-indexed representation of a torrent's `info` dictionary.
#[derive(Clone, Debug)]
pub struct NormalisedInfo {
    pub name: String,
    pub(crate) piece_length: u32,
    pub pieces: ByteBuf,
    pub info_hash: InfoHash,
    pub total_length: u64,
    pub file_mode: FileMode,
    num_pieces: u32,
}

impl NormalisedInfo {
    /// Returns the total number of pieces in the torrent.
    #[must_use]
    pub const fn num_pieces(&self) -> u32 {
        self.num_pieces
    }

    /// Returns the byte length of piece `index`, or `None` if `index >= self.num_pieces()`.
    #[must_use]
    pub fn piece_len(&self, index: u32) -> Option<u32> {
        if index >= self.num_pieces {
            return None;
        }
        let start =
            u64::from(index).checked_mul(u64::from(self.piece_length))?;
        let end = start
            .checked_add(u64::from(self.piece_length))
            .unwrap_or(self.total_length)
            .min(self.total_length);
        u32::try_from(end.checked_sub(start)?).ok()
    }

    /// Validates `info` invariants and constructs a [`NormalisedInfo`].
    ///
    /// # Errors
    /// Returns [`Error::InvalidTorrent`] if `piece_length == 0`, `total_length == 0`,
    /// `pieces.len()` is not a multiple of 20, or the piece count disagrees with `total_length`.
    pub(crate) fn try_new(
        info: &Info,
        info_hash: InfoHash,
    ) -> torrent::Result<Self> {
        if info.piece_length == 0 {
            return Err(Error::InvalidTorrent("piece length must be non-zero"));
        }
        if !info.pieces.len().is_multiple_of(20) {
            return Err(Error::InvalidTorrent(
                "pieces byte length must be a multiple of 20",
            ));
        }

        let total_length: u64 = match info.file_mode.as_ref() {
            FileMode::Single { length } => *length,
            FileMode::Multiple { files } => {
                if files.is_empty() {
                    return Err(Error::InvalidTorrent(
                        "multi-file torrent has no files",
                    ));
                }
                files
                    .iter()
                    .try_fold(0u64, |acc, f| acc.checked_add(f.length))
                    .ok_or(Error::InvalidTorrent(
                        "total torrent length overflows u64",
                    ))?
            }
        };

        if total_length == 0 {
            return Err(Error::InvalidTorrent(
                "torrent total length must be non-zero",
            ));
        }

        let expected_pieces =
            total_length.div_ceil(u64::from(info.piece_length));
        let actual_pieces = u64::try_from(info.pieces.len() / 20)
            .map_err(|_| Error::InvalidTorrent("piece count overflows u64"))?;

        if expected_pieces != actual_pieces {
            return Err(Error::InvalidTorrent(
                "pieces hash count does not match total length / piece length",
            ));
        }

        let num_pieces = u32::try_from(actual_pieces).map_err(|_| {
            Error::InvalidTorrent("piece count exceeds u32::MAX")
        })?;

        Ok(Self {
            name: info.name.clone(),
            piece_length: info.piece_length,
            pieces: info.pieces.clone(),
            info_hash,
            total_length,
            file_mode: info.file_mode.clone(),
            num_pieces,
        })
    }

    /// Consumes `NormalisedInfo` to give an `Arc<Self>`.
    #[must_use]
    pub fn atomic(self) -> Arc<Self> {
        Arc::new(self)
    }

    /// Returns the 20-byte SHA-1 hash for piece `index`, or `None` if out of bounds.
    #[must_use]
    pub fn piece_hash(&self, index: u32) -> Option<&[u8; 20]> {
        let idx = usize::try_from(index).ok()?;
        let start = idx.checked_mul(20)?;
        let end = start.checked_add(20)?;
        let slice = self.pieces.get(start..end)?;
        slice.try_into().ok()
    }

    /// Returns the legacy default data directory for this torrent (`<data_dir>/.qbit/<hash>`).
    ///
    /// # Errors
    /// Returns [`Error::DataDirMissing`] if the platform data directory cannot be resolved.
    pub fn base_dir(&self) -> torrent::Result<PathBuf> {
        let base_dir = dirs::data_dir()
            .ok_or(Error::DataDirMissing)?
            .join(".qbit")
            .join(self.info_hash.to_string());
        Ok(base_dir)
    }
}

impl TryFrom<&Metadata> for NormalisedInfo {
    type Error = torrent::Error;
    /// Derives [`NormalisedInfo`] from [`Metadata`].
    ///
    /// # Errors
    /// Fails when metadata violates torrent invariants, yielding [`torrent::Error`].
    fn try_from(metadata: &Metadata) -> Result<Self, Self::Error> {
        let info = &metadata.info;
        let info_hash = metadata.info_hash;
        Self::try_new(info, info_hash)
    }
}

impl TryFrom<&RawInfo> for NormalisedInfo {
    type Error = torrent::Error;
    fn try_from(raw_info: &RawInfo) -> Result<Self, Self::Error> {
        let info: Info = bendy::serde::from_bytes(raw_info.as_ref())?;
        let info_hash = InfoHash::from(raw_info);
        Self::try_new(&info, info_hash)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_zero_piece_length_and_bad_hash_lengths() {
        let mut meta = Metadata::fake();
        meta.info.piece_length = 0;
        assert!(NormalisedInfo::try_from(&meta).is_err());

        let mut meta = Metadata::fake();
        meta.info.pieces = ByteBuf::from(vec![0u8; 19]);
        assert!(NormalisedInfo::try_from(&meta).is_err());

        let mut meta = Metadata::fake();
        meta.info.pieces = ByteBuf::from(vec![0u8; 40]);
        assert!(NormalisedInfo::try_from(&meta).is_err());
    }

    #[test]
    fn piece_len_and_hash_handle_oob_without_panicking() {
        let meta = Metadata::fake();
        let norm = NormalisedInfo::try_from(&meta).unwrap();
        assert_eq!(norm.num_pieces(), 1);
        assert_eq!(norm.piece_len(0), Some(16 * 1024));
        assert_eq!(norm.piece_len(1), None);
        assert_eq!(norm.piece_len(u32::MAX), None);
        assert!(norm.piece_hash(0).is_some());
        assert!(norm.piece_hash(1).is_none());
    }
}
