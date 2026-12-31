use std::io;

use crate::peer::bitfield;

/// Errors produced by [`Committer`](crate::torrent::Committer) operations.
#[derive(thiserror::Error, Debug)]
pub enum Error {
    /// Filesystem or CBOR state persistence I/O error.
    #[error(transparent)]
    Io(#[from] io::Error),
    /// Piece index was out of bounds for the torrent.
    #[error("Invalid piece index {0}")]
    InvalidPieceIndex(u32),
    /// State bitfield update failed.
    #[error(transparent)]
    Bitfield(#[from] bitfield::Error),
}

/// Convenience `Result` alias for committer operations.
pub type Result<T> = std::result::Result<T, Error>;
