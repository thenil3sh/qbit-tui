use std::io;

use crate::{torrent, tracker};

/// Errors produced by [`Engine`](crate::engine::Engine) and [`EngineHandle`](crate::engine::EngineHandle).
#[derive(thiserror::Error, Debug)]
pub enum Error {
    /// Torrent metadata, layout, or state validation error.
    #[error(transparent)]
    Torrent(#[from] torrent::Error),
    /// Tracker announcement or response decoding error.
    #[error(transparent)]
    Tracker(#[from] tracker::Error),
    /// Disk committer failure.
    #[error(transparent)]
    Commit(#[from] torrent::CommitError),
    /// Listener bind or filesystem I/O failure.
    #[error(transparent)]
    Io(#[from] io::Error),
    /// Torrent with the given [`torrent::InfoHash`] is already registered.
    #[error("Torrent with info_hash {0} is already loaded")]
    AlreadyExists(torrent::InfoHash),
    /// Requested torrent [`torrent::InfoHash`] is not loaded in the engine.
    #[error("Torrent with info_hash {0} was not found")]
    NotFound(torrent::InfoHash),
    /// Engine runtime has already shut down.
    #[error("Engine has shut down")]
    Closed,
}

/// Convenience `Result` alias for engine operations.
pub type Result<T> = std::result::Result<T, Error>;
