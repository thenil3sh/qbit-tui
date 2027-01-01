use std::sync::PoisonError;

use bytes::Bytes;
use tracing::{debug, trace, warn};

use crate::{
    peer::{
        Message, PeerSession as Session, Piece, SessionError as Error,
        session::{self, ChokingMode, core::UploadRequest},
    },
    torrent::{CommitJob, storage::read_block},
};

const MAX_PENDING_UPLOADS: usize = 64;
const MAX_BAD_PIECE_STRIKES: u8 = 3;

impl Session {
    pub(crate) async fn handle_message(
        &mut self,
        message: Message,
    ) -> session::Result<()> {
        match message {
            Message::Bitfield(bytes) => self.on_peer_bitfield(&bytes),
            Message::Have(index) => self.on_peer_have(index),
            Message::Choke => {
                self.handle_choked_me();
                Ok(())
            }
            Message::Unchoke => {
                self.flags.set_is_choking(false);
                self.sync_metrics_flags();
                Ok(())
            }
            Message::Interested => self.on_peer_interested().await,
            Message::NotInterested => {
                self.flags.set_is_interested(false);
                self.sync_metrics_flags();
                self.pending_uploads.clear();
                Ok(())
            }
            Message::Request {
                index,
                offset,
                length,
            } => {
                self.on_piece_request(index, offset, length);
                Ok(())
            }
            Message::Cancel {
                index,
                offset,
                length,
            } => {
                self.pending_uploads.retain(|req| {
                    !(req.index == index
                        && req.offset == offset
                        && req.length == length)
                });
                Ok(())
            }
            Message::Piece {
                index,
                offset,
                data,
            } => self.handle_piece(index, offset, data).await,
            Message::KeepAlive => Ok(()),
        }
    }

    fn on_peer_bitfield(&mut self, bytes: &[u8]) -> session::Result<()> {
        let old_bf =
            (!self.bit_field.is_empty()).then(|| self.bit_field.clone());
        self.bit_field
            .update_from_peer(bytes)
            .map_err(|_| Error::ProtocolViolation)?;
        let mut picker =
            self.picker.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(prev) = old_bf {
            picker.on_peer_disconnect(&prev);
        }
        picker.on_peer_bitfield(&self.bit_field);
        drop(picker);
        Ok(())
    }

    fn on_peer_have(&mut self, index: u32) -> session::Result<()> {
        let was_set = self.update_bitfield(index)?;
        if !was_set {
            self.picker
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .on_peer_have(index);
        }
        Ok(())
    }

    async fn on_peer_interested(&mut self) -> session::Result<()> {
        self.flags.set_is_interested(true);
        if self.choking_mode == ChokingMode::AutoUnchoke
            && self.flags.am_choking()
        {
            self.flags.set_am_choking(false);
            self.sync_metrics_flags();
            self.connection.send(Message::Unchoke).await?;
        } else {
            self.sync_metrics_flags();
        }
        Ok(())
    }

    fn on_piece_request(&mut self, index: u32, offset: u32, length: u32) {
        if !self.is_valid_block(index, offset, length) {
            trace!(peer = %self.connection.peer.ip, "ignoring invalid or unservable peer request");
            return;
        }
        if self.pending_uploads.len() < MAX_PENDING_UPLOADS {
            self.pending_uploads.push_back(UploadRequest {
                index,
                offset,
                length,
            });
        }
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
            if self.is_valid_block(req.index, req.offset, req.length) {
                self.serve_upload_request(req).await?;
            }
        }
        Ok(())
    }

    async fn serve_upload_request(
        &mut self,
        req: UploadRequest,
    ) -> session::Result<()> {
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
        Ok(())
    }

    pub(crate) fn release_current_piece(&mut self) -> Option<Piece> {
        let piece = self.current_piece.take()?;
        if !self.current_piece_endgame {
            self.state
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove_in_flight(piece.index());
            let _ = self.piece_released_tx.send(());
            if let Some(tx) = &self.in_flight_tx {
                let _ = tx.try_send((piece.index(), false));
            }
        }
        self.current_piece_endgame = false;
        Some(piece)
    }

    fn handle_choked_me(&mut self) {
        self.flags.set_is_choking(true);
        self.sync_metrics_flags();
        let _ = self.release_current_piece();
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
            self.verify_and_commit_piece(index).await?;
        }
        Ok(())
    }

    async fn verify_and_commit_piece(
        &mut self,
        index: u32,
    ) -> session::Result<()> {
        let valid = self
            .current_piece
            .as_ref()
            .zip(self.torrent_info.piece_hash(index))
            .is_some_and(|(piece, expected)| piece.verify_hash(expected));

        if valid {
            debug!(peer = %self.connection.peer.ip, index, "verified downloaded piece");
            self.current_piece_endgame = false;
            return self.handle_completed_piece().await;
        }

        warn!(peer = %self.connection.peer.ip, index, "piece SHA-1 verification failed");
        let _ = self.release_current_piece();
        self.bad_piece_strikes = self.bad_piece_strikes.saturating_add(1);
        if self.bad_piece_strikes >= MAX_BAD_PIECE_STRIKES {
            return Err(Error::ProtocolViolation);
        }
        Ok(())
    }

    /// Forwards downloaded piece to committer, clearing `self.current_piece`
    /// and marking the piece as pending commit in [`crate::torrent::State`] so it cannot be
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
            if let Some(tx) = &self.in_flight_tx {
                let _ = tx.try_send((index, false));
            }
            return Err(err.into());
        }
        Ok(())
    }
}
