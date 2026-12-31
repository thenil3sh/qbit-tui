use std::io;

/// Errors returned by [`Cache`](crate::cache::Cache) operations.
#[derive(thiserror::Error, Debug)]
pub enum Error {
    /// No XDG or platform cache directory is configured in the environment.
    #[error("Cache directory could not be resolved")]
    CacheDirMissing,
    /// Underlying filesystem I/O failure.
    #[error(transparent)]
    Io(#[from] io::Error),
}

/// Convenience `Result` alias for cache operations.
pub type Result<T> = std::result::Result<T, Error>;
