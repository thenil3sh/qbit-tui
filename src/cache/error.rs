use std::io;

#[derive(thiserror::Error, Debug)]
pub enum Error {
    #[error("Cache directory could not be resolved")]
    CacheDirMissing,
    #[error(transparent)]
    Io(#[from] io::Error),
}

pub type Result<T> = std::result::Result<T, Error>;
