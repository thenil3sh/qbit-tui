use std::io;

use crate::peer::bitfield;

#[derive(thiserror::Error, Debug)]
pub enum Error {
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error("Base directory couldn't be found")]
    BaseDirectoryNotFound,
    #[error("Invalid piece index {0}")]
    InvalidPieceIndex(u32),
    #[error(transparent)]
    Bitfield(#[from] bitfield::Error),
}

pub type Result<T> = std::result::Result<T, Error>;
