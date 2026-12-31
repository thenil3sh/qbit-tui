use std::io;

use crate::{torrent, tracker};

#[derive(thiserror::Error, Debug)]
pub enum Error {
    #[error(transparent)]
    Torrent(#[from] torrent::Error),
    #[error(transparent)]
    Tracker(#[from] tracker::Error),
    #[error(transparent)]
    Commit(#[from] torrent::CommitError),
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error("Torrent with info_hash {0} is already loaded")]
    AlreadyExists(torrent::InfoHash),
    #[error("Torrent with info_hash {0} was not found")]
    NotFound(torrent::InfoHash),
    #[error("Engine has shut down")]
    Closed,
}

pub type Result<T> = std::result::Result<T, Error>;
