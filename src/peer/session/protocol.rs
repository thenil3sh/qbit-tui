use std::sync::PoisonError;

use bytes::Bytes;
use tracing::{debug, trace, warn};

use crate::{
    peer::{
        Message, PeerSession as Session, SessionError as Error,
        session::{self, ChokingMode, Event, core::UploadRequest},
    },
    torrent::storage::read_block,
};

const MAX_PENDING_UPLOADS: usize = 64;
const MAX_BAD_PIECE_STRIKES: u8 = 3;

impl Session {
    pub(crate) async fn handle_event(
        &mut self,
        event: Event,
    ) -> session::Result<()> {
        match event {
            Event::BitFieldUpdated
            | Event::UnchokedMe
            | Event::Have
            | Event::KeepAlive => {
                // Interest, piece reservation, and request pipelining are handled
                // uniformly by `try_reschedule()` after every event.
            }
            Event::PieceReceived {
                index,
                offset,
                data,
            } => self.handle_piece(index, offset, data).await?,
            Event::PeerInterested => {
                if self.choking_mode == ChokingMode::AutoUnchoke
                    && self.flags.am_choking()
                {
                    self.flags.set_am_choking(false);
                    self.sync_metrics_flags();
                    self.connection.send(Message::Unchoke).await?;
                }
            }
            Event::PeerNotInterested => {
                self.pending_uploads.clear();
            }
            Event::ChokedMe => self.handle_choked_me(),
            Event::PieceRequested {
                index,
                offset,
                length,
            } => {
                if self.pending_uploads.len() < MAX_PENDING_UPLOADS {
                    self.pending_uploads.push_back(UploadRequest {
                        index,
                        offset,
                        length,
                    });
                }
            }
            Event::PieceCancelled {
                index,
                offset,
                length,
            } => {
                self.pending_uploads.retain(|req| {
                    !(req.index == index
                        && req.offset == offset
                        && req.length == length)
                });
            }
            Event::Ignore => {
                trace!(peer = %self.connection.peer.ip, "ignoring invalid or unservable peer request");
            }
        }
        Ok(())
    }

    pub(crate) async fn send_bitfield(&mut self) -> session::Result<()> {
        let bytes = {
            let state =
                self.state.lock().unwrap_or_else(PoisonError::into_inner);
            state.bitfield().as_bytes().to_vec()
        };
        if !bytes.is_empty() {
            self.connection
                .send(Message::Bitfield(Bytes::from(bytes)))
                .await?;
        }
        Ok(())
    }

    pub(crate) async fn drain_pending_uploads(
        &mut self,
    ) -> session::Result<()> {
        if self.flags.am_choking() {
            self.pending_uploads.clear();
            return Ok(());
        }
        while let Some(req) = self.pending_uploads.pop_front() {
            if !self.is_valid_block(req.index, req.offset, req.length) {
                continue;
            }
            match read_block(
                &self.torrent_info,
                &self.file_layout,
                req.index,
                req.offset,
                req.length,
            )
            .await
            {
                Ok(data) => {
                    let len = u64::try_from(data.len()).unwrap_or(0);
                    self.connection
                        .send(Message::Piece {
                            index: req.index,
                            offset: req.offset,
                            data,
                        })
                        .await?;
                    self.metrics.add_uploaded(len);
                }
                Err(err) => {
                    warn!(
                        peer = %self.connection.peer.ip,
                        index = req.index,
                        offset = req.offset,
                        error = %err,
                        "failed reading block for upload"
                    );
                }
            }
        }
        Ok(())
    }

    fn handle_choked_me(&mut self) {
        self.flags.set_is_choking(true);
        self.sync_metrics_flags();
        if let Some(piece) = self.current_piece.take() {
            if !self.current_piece_endgame {
                self.state
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .remove_in_flight(piece.index());
            }
            self.current_piece_endgame = false;
        }
    }

    async fn handle_piece(
        &mut self,
        index: u32,
        offset: u32,
        data: Bytes,
    ) -> session::Result<()> {
        let Some(ref mut piece) = self.current_piece else {
            // Stale block arriving after choke or endgame cancel.
            return Ok(());
        };
        if piece.index() != index {
            return Ok(());
        }

        match piece.update_buffer(index, offset, data.as_ref()) {
            Ok(()) => {
                self.metrics
                    .add_downloaded(u64::try_from(data.len()).unwrap_or(0));
            }
            Err(
                session::piece::Error::DuplicateBlock { .. }
                | session::piece::Error::UnexpectedBlock { .. },
            ) => {
                return Ok(());
            }
            Err(err) => return Err(err.into()),
        }

        if piece.is_complete() {
            let valid = self
                .torrent_info
                .piece_hash(index)
                .is_some_and(|expected| piece.verify_hash(expected));

            if valid {
                debug!(peer = %self.connection.peer.ip, index, "verified downloaded piece");
                self.current_piece_endgame = false;
                self.handle_completed_piece().await?;
            } else {
                warn!(peer = %self.connection.peer.ip, index, "piece SHA-1 verification failed");
                let _ = self.current_piece.take();
                if !self.current_piece_endgame {
                    self.state
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .remove_in_flight(index);
                }
                self.current_piece_endgame = false;
                self.bad_piece_strikes =
                    self.bad_piece_strikes.saturating_add(1);
                if self.bad_piece_strikes >= MAX_BAD_PIECE_STRIKES {
                    return Err(Error::ProtocolViolation);
                }
            }
        }
        Ok(())
    }

    pub(crate) fn handle_message(
        &mut self,
        message: Message,
    ) -> session::Result<Event> {
        match message {
            Message::Bitfield(x) => {
                let had_bits = !self.bit_field.is_empty();
                let old_bf = if had_bits {
                    Some(self.bit_field.clone())
                } else {
                    None
                };
                self.bit_field
                    .update_from_peer(&x)
                    .map_err(|_| Error::ProtocolViolation)?;
                {
                    let mut picker = self
                        .picker
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner);
                    if let Some(prev) = old_bf {
                        picker.on_peer_disconnect(&prev);
                    }
                    picker.on_peer_bitfield(&self.bit_field);
                }
                Ok(Event::BitFieldUpdated)
            }
            Message::Choke => {
                self.flags.set_is_choking(true);
                self.sync_metrics_flags();
                Ok(Event::ChokedMe)
            }
            Message::Unchoke => {
                self.flags.set_is_choking(false);
                self.sync_metrics_flags();
                Ok(Event::UnchokedMe)
            }
            Message::Request {
                index,
                offset,
                length,
            } => {
                if !self.is_valid_block(index, offset, length) {
                    return Ok(Event::Ignore);
                }
                Ok(Event::PieceRequested {
                    index,
                    offset,
                    length,
                })
            }
            Message::Cancel {
                index,
                offset,
                length,
            } => Ok(Event::PieceCancelled {
                index,
                offset,
                length,
            }),
            Message::Have(x) => {
                let was_set = self.update_bitfield(x)?;
                if !was_set {
                    self.picker
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .on_peer_have(x);
                }
                Ok(Event::Have)
            }
            Message::Interested => {
                self.flags.set_is_interested(true);
                self.sync_metrics_flags();
                Ok(Event::PeerInterested)
            }
            Message::Piece {
                index,
                offset,
                data,
            } => Ok(Event::PieceReceived {
                index,
                offset,
                data,
            }),
            Message::KeepAlive => Ok(Event::KeepAlive),
            Message::NotInterested => {
                self.flags.set_is_interested(false);
                self.sync_metrics_flags();
                Ok(Event::PeerNotInterested)
            }
        }
    }
}
