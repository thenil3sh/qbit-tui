/// Notifications broadcast by [`Committer`](crate::torrent::Committer) to peer sessions and actors.
#[derive(Clone, Debug)]
pub enum Event {
    /// Piece `u32` was written to disk and persisted to state.
    PieceCommit(u32),
    /// Writing a queued piece failed after all retry attempts.
    FailedCommit,
}
