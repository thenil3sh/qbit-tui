use std::sync::PoisonError;

use crate::peer::{
    PeerSession as Session,
    session::{self, Error},
};

const MAX_SERVED_BLOCK_LEN: u32 = 32 * 1024;

impl Session {
    /// Selects and reserves an interesting piece using the shared
    /// [`crate::torrent::PiecePicker`].
    /// Returns `Some((index, is_endgame))` or `None` if no piece is currently selectable.
    pub(crate) fn reserve_interesting_piece(&self) -> Option<(u32, bool)> {
        let mut state =
            self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let picked = {
            let picker =
                self.picker.lock().unwrap_or_else(PoisonError::into_inner);
            picker.pick_next(&self.bit_field, &state)
        };
        let (piece, is_endgame) = picked?;
        if !is_endgame {
            state.add_in_flight(piece);
        }
        drop(state);
        if !is_endgame && let Some(tx) = &self.in_flight_tx {
            let _ = tx.try_send((piece, true));
        }
        Some((piece, is_endgame))
    }

    /// Updates our record of the peer's bitfield with a single announced piece.
    /// Returns `Ok(was_already_set)` or `Err(Error::BadRequest)` if out of bounds.
    pub(crate) fn update_bitfield(
        &mut self,
        index: u32,
    ) -> session::Result<bool> {
        self.bit_field.update(index).map_err(|_| Error::BadRequest)
    }

    /// Checks whether the peer has any piece that we have not yet completed.
    pub(crate) fn should_be_interested(&self) -> bool {
        let my_state =
            self.state.lock().unwrap_or_else(PoisonError::into_inner);
        self.bit_field.has_any(my_state.bitfield())
    }

    /// Validates an incoming `Request { index, offset, length }` against choking state,
    /// torrent piece bounds, max allowed block size, and our completed bitfield.
    pub(crate) fn is_valid_block(
        &self,
        index: u32,
        offset: u32,
        length: u32,
    ) -> bool {
        if self.flags.am_choking()
            || length == 0
            || length > MAX_SERVED_BLOCK_LEN
        {
            return false;
        }
        let Some(piece_len) = self.torrent_info.piece_len(index) else {
            return false;
        };
        let Some(end) = offset.checked_add(length) else {
            return false;
        };
        if end > piece_len {
            return false;
        }
        let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.have_piece(index)
    }
}
