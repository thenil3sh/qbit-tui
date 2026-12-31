//! Parsed torrent `info` dictionary types, `InfoHash`, `NormalisedInfo`, and `FileLayout`.

mod core;
mod file_mode;
mod hash;
/// Path-safe file layout mapping torrent byte offsets to output/staging files.
pub mod layout;
mod normalised;

pub use core::{Info, InfoFile, RawInfo};
pub use file_mode::FileMode;
pub use hash::InfoHash;
pub use normalised::NormalisedInfo;
