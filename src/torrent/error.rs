use std::io;

/// Errors returned while parsing torrent metadata or building file layouts.
#[derive(thiserror::Error, Debug)]
pub enum Error {
    /// Torrent metadata violates BEP-3 structural or arithmetic invariants.
    #[error("Torrent parse failed: {0}")]
    InvalidTorrent(&'static str),
    /// Serde bencode deserialization error.
    #[error(transparent)]
    DeserialisationError(#[from] bendy::serde::Error),
    /// Streaming bencode decoding error.
    #[error("Bencode decode failed: {0}")]
    BencodeDecode(String),
    /// Filesystem I/O failure.
    #[error(transparent)]
    Io(#[from] io::Error),
    /// Torrent contains an unsafe or invalid path segment (e.g. `..`).
    #[error("Invalid path in torrent metadata: {0}")]
    InvalidPath(String),
}

/// Convenience `Result` alias for torrent operations.
pub type Result<T> = std::result::Result<T, Error>;
