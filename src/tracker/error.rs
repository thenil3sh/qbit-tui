use std::{borrow::Cow, io};

use reqwest::StatusCode;

use crate::cache;

/// Errors returned by HTTP/HTTPS and UDP tracker announcements.
#[derive(thiserror::Error, Debug)]
pub enum Error {
    /// Torrent metadata contains neither `announce` nor `announce-list` URLs.
    #[error("No usable tracker URL found in torrent metadata")]
    MissingTracker,
    /// Tracker URL could not be parsed or resolved.
    #[error("Invalid tracker URL: {0}")]
    InvalidUrl(String),
    /// Tracker URL uses an unsupported protocol scheme.
    #[error("Unsupported tracker scheme: {0}")]
    UnsupportedScheme(String),
    /// Underlying `reqwest` transport failure.
    #[error(transparent)]
    Http(#[from] reqwest::Error),
    /// Tracker returned a non-2xx HTTP status code.
    #[error("Tracker returned HTTP status {0}")]
    HttpStatus(StatusCode),
    /// Tracker response bencode was malformed.
    #[error("Tracker bencode decode error: {0}")]
    Bencode(Cow<'static, str>),
    /// Tracker returned an explicit `failure reason`.
    #[error("Tracker returned failure reason: {0}")]
    FailureReason(String),
    /// Tracker response cache read/write failure.
    #[error(transparent)]
    Cache(#[from] cache::Error),
    /// Socket or DNS I/O failure.
    #[error(transparent)]
    Io(#[from] io::Error),
    /// Malformed BEP-15 UDP tracker packet or transaction mismatch.
    #[error("UDP tracker protocol error: {0}")]
    UdpProtocol(&'static str),
    /// Tracker did not respond before the retry timeout elapsed.
    #[error("Tracker request timed out")]
    Timeout,
}

/// Convenience `Result` alias for tracker operations.
pub type Result<T> = std::result::Result<T, Error>;
