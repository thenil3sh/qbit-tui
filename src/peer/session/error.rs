use tokio::sync::mpsc::error::SendError;

use crate::{peer::session::piece, torrent::CommitJob};

#[derive(thiserror::Error, Debug)]
pub enum Error {
    #[error("Protocol violation")]
    ProtocolViolation,
    #[error("Bad Request")]
    BadRequest,
    #[error("Session timed out")]
    TimeOut,
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    PieceError(#[from] piece::Error),
    #[error(transparent)]
    CommitError(#[from] SendError<CommitJob>),
}

pub type Result<T> = std::result::Result<T, Error>;
