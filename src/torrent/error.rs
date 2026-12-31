use std::io;

#[derive(thiserror::Error, Debug)]
pub enum Error {
    #[error("Torrent parse failed: {0}")]
    InvalidTorrent(&'static str),
    #[error(transparent)]
    DeserialisationError(#[from] bendy::serde::Error),
    #[error("Bencode decode failed: {0}")]
    BencodeDecode(String),
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error("Data directory missing or not set")]
    DataDirMissing,
    #[error("Invalid path in torrent metadata: {0}")]
    InvalidPath(String),
}

pub type Result<T> = std::result::Result<T, Error>;
