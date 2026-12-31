use tokio::sync::mpsc::error::SendError;

use crate::{peer::session::piece, torrent::CommitJob};

/// Errors produced by [`Session`](crate::peer::session::Session) operations.
#[derive(thiserror::Error, Debug)]
pub enum Error {
    /// Remote peer violated the BEP-3 wire protocol (e.g. repeated bad pieces).
    #[error("Protocol violation")]
    ProtocolViolation,
    /// Remote peer referenced an out-of-bounds piece index.
    #[error("Bad Request")]
    BadRequest,
    /// Session exceeded inactivity or block-snub deadline.
    #[error("Session timed out")]
    TimeOut,
    /// Underlying socket I/O error.
    #[error(transparent)]
    Io(#[from] std::io::Error),
    /// Piece assembly error.
    #[error(transparent)]
    PieceError(#[from] piece::Error),
    /// Failed forwarding completed piece to the disk committer.
    #[error(transparent)]
    CommitError(#[from] SendError<CommitJob>),
}

/// Convenience `Result` alias for peer session operations.
pub type Result<T> = std::result::Result<T, Error>;
