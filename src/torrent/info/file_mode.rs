use serde::Deserialize;

use crate::torrent::info::InfoFile;

/// Single-file or multi-file payload structure from a torrent `info` dictionary.
#[derive(Debug, Deserialize, Clone)]
#[serde(untagged)]
pub enum FileMode {
    /// Single payload file of `length` bytes.
    Single {
        /// Total file size in bytes.
        length: u64,
    },
    /// Directory of multiple payload files.
    Multiple {
        /// Ordered list of files in the torrent.
        files: Vec<InfoFile>,
    },
}

impl AsRef<Self> for FileMode {
    fn as_ref(&self) -> &Self {
        self
    }
}
