use std::{borrow::Cow, io};

use reqwest::StatusCode;

use crate::cache;

#[derive(thiserror::Error, Debug)]
pub enum Error {
    #[error("No usable tracker URL found in torrent metadata")]
    MissingTracker,
    #[error("Invalid tracker URL: {0}")]
    InvalidUrl(String),
    #[error("Unsupported tracker scheme: {0}")]
    UnsupportedScheme(String),
    #[error(transparent)]
    Http(#[from] reqwest::Error),
    #[error("Tracker returned HTTP status {0}")]
    HttpStatus(StatusCode),
    #[error("Tracker bencode decode error: {0}")]
    Bencode(Cow<'static, str>),
    #[error("Tracker returned failure reason: {0}")]
    FailureReason(String),
    #[error(transparent)]
    Cache(#[from] cache::Error),
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error("UDP tracker protocol error: {0}")]
    UdpProtocol(&'static str),
    #[error("Tracker request timed out")]
    Timeout,
}

pub type Result<T> = std::result::Result<T, Error>;
