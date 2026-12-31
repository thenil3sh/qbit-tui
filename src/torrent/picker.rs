use rand::seq::IteratorRandom;

use crate::{peer::Bitfield, torrent::State};

/// Swarm piece availability tracker implementing rarest-first, random-first-piece,
/// and endgame fallback selection.
#[derive(Debug)]
pub struct PiecePicker {
    availability: Vec<u32>,
}

impl PiecePicker {
    /// Creates a [`PiecePicker`] for `num_pieces` pieces with zero initial availability.
    #[must_use]
    pub fn new(num_pieces: u32) -> Self {
        let len = usize::try_from(num_pieces).unwrap_or(0);
        Self {
            availability: vec![0; len],
        }
    }

    /// Increments piece availability counts for all pieces marked in `peer_bf`.
    pub fn on_peer_bitfield(&mut self, peer_bf: &Bitfield) {
        for idx in peer_bf.iter_set() {
            if let Ok(i) = usize::try_from(idx)
                && let Some(slot) = self.availability.get_mut(i)
            {
                *slot = slot.saturating_add(1);
            }
        }
    }

    /// Increments availability for a single piece announced via `Have`.
    pub fn on_peer_have(&mut self, index: u32) {
        if let Ok(i) = usize::try_from(index)
            && let Some(slot) = self.availability.get_mut(i)
        {
            *slot = slot.saturating_add(1);
        }
    }

    /// Decrements availability counts when a peer disconnects.
    pub fn on_peer_disconnect(&mut self, peer_bf: &Bitfield) {
        for idx in peer_bf.iter_set() {
            if let Ok(i) = usize::try_from(idx)
                && let Some(slot) = self.availability.get_mut(i)
            {
                *slot = slot.saturating_sub(1);
            }
        }
    }

    /// Returns the recorded swarm availability count for piece `index`.
    #[must_use]
    pub fn availability(&self, index: u32) -> u32 {
        usize::try_from(index)
            .ok()
            .and_then(|i| self.availability.get(i).copied())
            .unwrap_or(0)
    }

    /// Selects the next piece to request from a peer with `peer_bf` given our `state`.
    ///
    /// Returns `Some((piece_index, is_endgame))`:
    /// - If `state.completed_pieces() == 0`, picks a random available piece not in flight.
    /// - Otherwise, picks a rarest available piece not in flight (breaking ties randomly).
    /// - If every missing piece available from `peer_bf` is already in flight, picks a random
    ///   missing piece available from `peer_bf` in endgame mode (`is_endgame = true`).
    #[must_use]
    pub fn pick_next(
        &self,
        peer_bf: &Bitfield,
        state: &State,
    ) -> Option<(u32, bool)> {
        let mut rng = rand::rng();

        if state.completed_pieces() == 0
            && let Some(idx) = peer_bf
                .iter_missing_for(state.bitfield())
                .filter(|&idx| {
                    !state.is_in_flight(idx) && !state.is_pending_commit(idx)
                })
                .choose(&mut rng)
        {
            return Some((idx, false));
        }

        if let Some(idx) = self.pick_rarest(peer_bf, state, &mut rng) {
            return Some((idx, false));
        }

        // Endgame: only pieces still in flight (not already verified/pending commit).
        peer_bf
            .iter_missing_for(state.bitfield())
            .filter(|&idx| !state.is_pending_commit(idx))
            .choose(&mut rng)
            .map(|idx| (idx, true))
    }

    fn pick_rarest(
        &self,
        peer_bf: &Bitfield,
        state: &State,
        rng: &mut impl rand::Rng,
    ) -> Option<u32> {
        let mut min_avail = u32::MAX;
        let mut rarest_candidates: Vec<u32> = Vec::new();

        for idx in peer_bf.iter_missing_for(state.bitfield()) {
            if state.is_in_flight(idx) || state.is_pending_commit(idx) {
                continue;
            }
            let avail = self.availability(idx);
            if avail < min_avail {
                min_avail = avail;
                rarest_candidates.clear();
                rarest_candidates.push(idx);
            } else if avail == min_avail {
                rarest_candidates.push(idx);
            }
        }

        rarest_candidates.into_iter().choose(rng)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]
mod tests {
    use super::*;
    use crate::torrent::{
        Info, InfoHash,
        info::{FileMode, NormalisedInfo},
    };
    use serde_bytes::ByteBuf;

    fn make_state(num_pieces: u32) -> State {
        let info = Info {
            name: "test".to_string(),
            piece_length: 16384,
            pieces: ByteBuf::from(vec![
                0u8;
                usize::try_from(num_pieces).unwrap()
                    * 20
            ]),
            file_mode: FileMode::Single {
                length: u64::from(num_pieces) * 16384,
            },
        };
        let norm = NormalisedInfo::try_new(&info, InfoHash::default()).unwrap();
        State::try_from(&norm).unwrap()
    }

    #[test]
    fn rarest_first_selects_lowest_availability_piece() {
        let mut state = make_state(4);
        state.mark_piece_complete(0).unwrap();

        let mut picker = PiecePicker::new(4);

        let mut peer_a = Bitfield::new(4);
        peer_a.update(1).unwrap();
        peer_a.update(2).unwrap();
        peer_a.update(3).unwrap();

        let mut peer_b = Bitfield::new(4);
        peer_b.update(1).unwrap();
        peer_b.update(2).unwrap();

        picker.on_peer_bitfield(&peer_a);
        picker.on_peer_bitfield(&peer_b);

        // Piece 3 has availability 1; pieces 1 and 2 have availability 2.
        let (choice, endgame) = picker.pick_next(&peer_a, &state).unwrap();
        assert_eq!(choice, 3);
        assert!(!endgame);

        // On disconnect, availability decrements properly.
        picker.on_peer_disconnect(&peer_b);
        assert_eq!(picker.availability(1), 1);
        assert_eq!(picker.availability(2), 1);
    }

    #[test]
    fn enters_endgame_when_all_missing_pieces_are_in_flight() {
        let mut state = make_state(2);
        state.mark_piece_complete(0).unwrap();
        state.add_in_flight(1);

        let mut picker = PiecePicker::new(2);
        let mut peer = Bitfield::new(2);
        peer.update(1).unwrap();
        picker.on_peer_bitfield(&peer);

        let (choice, endgame) = picker.pick_next(&peer, &state).unwrap();
        assert_eq!(choice, 1);
        assert!(endgame);
    }
}
