use std::{
    collections::{HashSet, VecDeque},
    sync::PoisonError,
    time::{Duration, Instant},
};

use bytes::{Bytes, BytesMut};
use sha1::{Digest, Sha1};

use crate::{
    peer::{
        Message, PeerSession as Session,
        session::{self, piece},
    },
    torrent::CommitJob,
};

pub const DEFAULT_BLOCK_LEN: u32 = 16384;
const PIPELINE_DEPTH: usize = 4;

pub struct Piece {
    index: u32,
    len: u32,
    max_block_len: u32,
    pending: VecDeque<Block>,
    on_fly: HashSet<u32>,
    received: HashSet<u32>,
    oldest_req_at: Option<Instant>,
    buffer: BytesMut,
}

impl Piece {
    #[must_use]
    pub fn new(index: u32, piece_len: u32) -> Self {
        let max_block_len = DEFAULT_BLOCK_LEN;
        let capacity =
            usize::try_from(piece_len.div_ceil(max_block_len)).unwrap_or(1);
        let mut pending = VecDeque::with_capacity(capacity);

        let mut offset = 0u32;
        while offset < piece_len {
            let len = max_block_len.min(piece_len - offset);
            pending.push_back(Block::new(offset, len));
            offset = offset.saturating_add(max_block_len);
        }

        let buf_len = usize::try_from(piece_len).unwrap_or(0);
        let buffer = BytesMut::zeroed(buf_len);
        Self {
            index,
            len: piece_len,
            max_block_len,
            pending,
            on_fly: HashSet::new(),
            received: HashSet::new(),
            oldest_req_at: None,
            buffer,
        }
    }

    #[must_use]
    pub const fn index(&self) -> u32 {
        self.index
    }

    #[must_use]
    pub const fn piece_len(&self) -> u32 {
        self.len
    }

    const fn total_blocks(&self) -> u32 {
        self.len.div_ceil(self.max_block_len)
    }

    /// Returns the deadline by which an in-flight block must arrive before
    /// considering the peer stalled/snubbing.
    #[must_use]
    pub fn request_deadline(&self, timeout: Duration) -> Option<Instant> {
        if self.on_fly.is_empty() {
            return None;
        }
        self.oldest_req_at.and_then(|at| at.checked_add(timeout))
    }

    /// Pops the next block request and marks it as in flight.
    pub fn next_block(&mut self) -> Option<Message> {
        if let Some(Block { offset, length }) = self.pending.pop_front() {
            self.on_fly.insert(offset);
            if self.oldest_req_at.is_none() {
                self.oldest_req_at = Some(Instant::now());
            }
            return Some(Message::Request {
                index: self.index,
                offset,
                length,
            });
        }
        None
    }

    /// Drains all in-flight offsets and converts them into `(offset, length)` pairs
    /// for sending [`Message::Cancel`].
    pub fn drain_on_fly(&mut self) -> Vec<(u32, u32)> {
        self.oldest_req_at = None;
        self.on_fly
            .drain()
            .filter_map(|offset| {
                if offset < self.len {
                    let len = self.max_block_len.min(self.len - offset);
                    Some((offset, len))
                } else {
                    None
                }
            })
            .collect()
    }

    /// Consumes `self` and returns the frozen assembled piece bytes.
    #[must_use]
    pub fn owned_buffer(self) -> Bytes {
        self.buffer.freeze()
    }

    #[must_use]
    pub fn can_request_more(&self) -> bool {
        self.on_fly.len() < PIPELINE_DEPTH
    }

    /// Validates and writes a received block into the piece buffer.
    ///
    /// # Errors
    /// Returns [`Error::InvalidPieceIndex`], [`Error::InvalidBlockLength`],
    /// [`Error::DuplicateBlock`], or [`Error::UnexpectedBlock`] without panicking.
    pub fn update_buffer(
        &mut self,
        index: u32,
        offset: u32,
        data: &[u8],
    ) -> piece::Result<()> {
        if self.index != index {
            return Err(Error::InvalidPieceIndex);
        }
        if offset >= self.len {
            return Err(Error::InvalidBlockLength);
        }
        let expected_len = self.max_block_len.min(self.len - offset);

        if self.received.contains(&offset) {
            return Err(Error::DuplicateBlock {
                index: self.index,
                block: offset,
            });
        }
        if !self.on_fly.contains(&offset) {
            return Err(Error::UnexpectedBlock {
                index: self.index,
                block: offset,
            });
        }
        let expected = usize::try_from(expected_len)
            .map_err(|_| Error::InvalidBlockLength)?;
        if data.len() != expected {
            return Err(Error::InvalidBlockLength);
        }

        let start =
            usize::try_from(offset).map_err(|_| Error::InvalidBlockLength)?;
        let end = start
            .checked_add(data.len())
            .ok_or(Error::InvalidBlockLength)?;
        let dst = self
            .buffer
            .get_mut(start..end)
            .ok_or(Error::InvalidBlockLength)?;
        dst.copy_from_slice(data);

        self.on_fly.remove(&offset);
        self.received.insert(offset);
        self.oldest_req_at = if self.on_fly.is_empty() {
            None
        } else {
            Some(Instant::now())
        };
        Ok(())
    }

    pub fn rebuild_pending(&mut self) {
        self.pending.clear();
        let mut offset = 0u32;
        while offset < self.len {
            let len = self.max_block_len.min(self.len - offset);
            self.pending.push_back(Block::new(offset, len));
            offset = offset.saturating_add(self.max_block_len);
        }
    }

    pub fn reset(&mut self) {
        let buf_len = usize::try_from(self.len).unwrap_or(0);
        self.buffer = BytesMut::zeroed(buf_len);
        self.on_fly.clear();
        self.received.clear();
        self.oldest_req_at = None;
        self.rebuild_pending();
    }

    /// Verifies the assembled buffer against the expected 20-byte SHA-1 hash.
    #[must_use]
    pub fn verify_hash(&self, expected_hash: &[u8; 20]) -> bool {
        let mut hasher = Sha1::new();
        hasher.update(&self.buffer);
        let result: [u8; 20] = hasher.finalize().into();
        &result == expected_hash
    }

    #[must_use]
    pub fn is_complete(&self) -> bool {
        usize::try_from(self.total_blocks())
            .is_ok_and(|total| total == self.received.len())
            && self.on_fly.is_empty()
    }
}

impl Session {
    /// Forwards downloaded piece to committer, clearing `self.current_piece`
    /// and marking the piece as pending commit in [`torrent::State`] so it cannot be
    /// re-requested while disk writes are in flight.
    pub(crate) async fn handle_completed_piece(
        &mut self,
    ) -> session::Result<()> {
        let Some(piece) = self.current_piece.take() else {
            return Ok(());
        };
        let index = piece.index();
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .mark_pending_commit(index);
        let commit_job = CommitJob::from(piece);
        if let Err(err) = self.commit_tx.send(commit_job).await {
            self.state
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clear_pending_commit(index);
            return Err(err.into());
        }
        Ok(())
    }
}

type Result<T> = std::result::Result<T, Error>;

#[derive(thiserror::Error, Debug)]
pub enum Error {
    #[error("Peer sent a duplicate block")]
    DuplicateBlock { index: u32, block: u32 },

    #[error("Received unexpected block from peer")]
    UnexpectedBlock { index: u32, block: u32 },

    #[error("Received block with invalid block length")]
    InvalidBlockLength,

    #[error("Received piece with invalid index")]
    InvalidPieceIndex,
}

struct Block {
    offset: u32,
    length: u32,
}

impl Block {
    const fn new(offset: u32, length: u32) -> Self {
        Self { offset, length }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    #[test]
    fn adversarial_offsets_and_reset_do_not_panic() {
        let mut piece = Piece::new(0, 20_000);
        // Request block 0
        let msg = piece.next_block().unwrap();
        assert!(matches!(
            msg,
            Message::Request {
                index: 0,
                offset: 0,
                length: 16384
            }
        ));

        // Adversarial offset > piece_len must return Err, not panic
        assert!(piece.update_buffer(0, u32::MAX, &[1, 2, 3]).is_err());
        assert!(piece.update_buffer(0, 25_000, &[1, 2, 3]).is_err());
        // Wrong index must return Err
        assert!(piece.update_buffer(1, 0, &[0u8; 16384]).is_err());
        // Wrong length must return Err
        assert!(piece.update_buffer(0, 0, &[0u8; 10]).is_err());

        // Reset must re-allocate zeroed buffer of full length
        piece.reset();
        assert_eq!(piece.buffer.len(), 20_000);
        let _ = piece.next_block().unwrap();
        assert!(piece.update_buffer(0, 0, &[0xAB; 16384]).is_ok());
    }

    #[test]
    fn verifies_sha1_hash_accurately() {
        let payload = vec![0xCD; 100];
        let expected: [u8; 20] = Sha1::digest(&payload).into();

        let mut piece = Piece::new(0, 100);
        let _ = piece.next_block().unwrap();
        piece.update_buffer(0, 0, &payload).unwrap();
        assert!(piece.is_complete());
        assert!(piece.verify_hash(&expected));

        let mut wrong = expected;
        wrong[0] ^= 0xff;
        assert!(!piece.verify_hash(&wrong));
    }
}
