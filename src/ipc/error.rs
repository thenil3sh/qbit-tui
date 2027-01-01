//! Error types for the `qbit` daemon/frontend IPC layer.

use std::io;

use crate::engine;

/// Errors produced by IPC transport, framing, codec, or daemon dispatch.
#[derive(thiserror::Error, Debug)]
pub enum Error {
    /// Underlying socket or filesystem I/O failure.
    #[error(transparent)]
    Io(#[from] io::Error),
    /// `bincode-next` serialization failure.
    #[error("IPC encode error: {0}")]
    Encode(#[from] bincode_next::error::EncodeError),
    /// `bincode-next` deserialization failure.
    #[error("IPC decode error: {0}")]
    Decode(#[from] bincode_next::error::DecodeError),
    /// Encoded datagram exceeds [`crate::ipc::MAX_DATAGRAM_BYTES`].
    #[error("IPC datagram payload size {size} exceeds limit {max} bytes")]
    PayloadTooLarge {
        /// Encoded payload byte length.
        size: usize,
        /// Configured maximum datagram size in bytes.
        max: usize,
    },
    /// Invalid IPC endpoint specification string.
    #[error("Invalid IPC endpoint: {0}")]
    InvalidEndpoint(String),
    /// Engine command execution failure.
    #[error(transparent)]
    Engine(#[from] engine::Error),
}

/// Convenience `Result` alias for IPC operations.
pub type Result<T> = std::result::Result<T, Error>;
