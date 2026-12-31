//! Torrent metadata parsing, layouts, piece picking, verification, state, and disk commits.

pub(crate) mod commit;
mod error;
/// Bencoded `info` dictionary types, `InfoHash`, and `FileLayout`.
pub mod info;
/// `.torrent` file metadata parser and tracker URL extraction.
pub mod metadata;
/// Rarest-first and endgame piece selection.
pub mod picker;
mod state;
/// Multi-file block read and staging finalization helpers.
pub mod storage;
/// Full-torrent on-disk SHA-1 piece verification.
pub mod verify;

pub use commit::{
    CommitEvent, Committer, CommitterHandle, Error as CommitError,
    Job as CommitJob,
};
pub use error::{Error, Result};
pub use info::Info;
pub use info::InfoHash;
pub use info::RawInfo;
pub use info::layout::FileLayout;
pub use metadata::Metadata;
pub use picker::PiecePicker;
pub use state::State;
pub use verify::{VerifySummary, verify_on_disk, verify_pieces_on_disk};
