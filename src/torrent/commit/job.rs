use bytes::Bytes;

use crate::peer::Piece;

/// Verified piece write job queued for [`Committer`](crate::torrent::Committer).
pub struct Job {
    pub(crate) index: u32,
    pub(crate) bytes: Bytes,
}

impl From<Piece> for Job {
    fn from(piece: Piece) -> Self {
        Self {
            index: piece.index(),
            bytes: piece.owned_buffer(),
        }
    }
}
