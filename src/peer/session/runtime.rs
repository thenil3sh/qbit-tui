use std::time::Duration;

use tokio::{sync::broadcast::error::RecvError, time::MissedTickBehavior};

use crate::peer::{
    Message, PeerSession as Session, Piece, SessionError as Error,
    choking::SessionCommand, session,
};

const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(90);

impl Session {
    /// Runs the peer wire session loop until the peer disconnects, times out,
    /// violates the protocol, or receives a shutdown command.
    ///
    /// # Errors
    /// Returns [`Error`] on socket I/O failure, timeout, or protocol violation.
    pub async fn run(&mut self) -> Result<(), Error> {
        self.sync_metrics_flags();
        self.send_bitfield().await?;
        self.connection.send(Message::Choke).await?;

        let mut keepalive = tokio::time::interval(KEEPALIVE_INTERVAL);
        keepalive.set_missed_tick_behavior(MissedTickBehavior::Delay);
        keepalive.tick().await; // skip immediate first tick

        let result = 'session: loop {
            tokio::select! {
                message = self.connection.read_message() => {
                    let message = match message {
                        Ok(m) => m,
                        Err(err) => break 'session Err(err.into()),
                    };
                    let event = match self.handle_message(message).await {
                        Ok(ev) => ev,
                        Err(err) => break 'session Err(err),
                    };
                    if let Err(err) = self.handle_event(event).await {
                        break 'session Err(err);
                    }
                    if let Err(err) = self.drain_pending_uploads().await {
                        break 'session Err(err);
                    }
                }
                commit = self.commit_rx.recv() => {
                    match commit {
                        Ok(ev) => {
                            if let Err(err) = self.handle_commit_event(ev).await {
                                break 'session Err(err);
                            }
                        }
                        Err(RecvError::Lagged(_)) => continue,
                        Err(RecvError::Closed) => break 'session Ok(()),
                    }
                }
                cmd = async {
                    match self.cmd_rx.as_mut() {
                        Some(rx) => rx.recv().await,
                        None => std::future::pending().await,
                    }
                } => {
                    match cmd {
                        Some(SessionCommand::SetChoking(choke)) => {
                            if self.flags.am_choking() != choke {
                                self.flags.set_am_choking(choke);
                                self.sync_metrics_flags();
                                let msg = if choke {
                                    self.pending_uploads.clear();
                                    Message::Choke
                                } else {
                                    Message::Unchoke
                                };
                                if let Err(err) = self.connection.send(msg).await {
                                    break 'session Err(err);
                                }
                            }
                        }
                        Some(SessionCommand::CancelPiece(index)) => {
                            if let Some(piece) = self.current_piece.as_ref()
                                && piece.index() == index
                                && let Some(mut cancelled) = self.current_piece.take()
                            {
                                self.current_piece_endgame = false;
                                for (offset, length) in cancelled.drain_on_fly() {
                                    if let Err(err) = self
                                        .connection
                                        .send(Message::Cancel {
                                            index,
                                            offset,
                                            length,
                                        })
                                        .await
                                    {
                                        break 'session Err(err);
                                    }
                                }
                            }
                        }
                        Some(SessionCommand::Shutdown) | None => break 'session Ok(()),
                    }
                }
                _ = keepalive.tick() => {
                    if let Err(err) = self.connection.send(Message::KeepAlive).await {
                        break 'session Err(err);
                    }
                }
            }

            if let Err(err) = self.try_reschedule().await {
                break 'session Err(err);
            }
        };

        self.cleanup().await;
        result
    }

    async fn cleanup(&mut self) {
        if let Some(piece) = self.current_piece.take()
            && !self.current_piece_endgame
        {
            self.state.lock().await.remove_in_flight(piece.index());
        }
        self.current_piece_endgame = false;
        self.picker.lock().await.on_peer_disconnect(&self.bit_field);
    }

    /// Reconciles interest state, reserves a piece when unchoked, and pipelines requests.
    async fn try_reschedule(&mut self) -> session::Result<()> {
        let should_be = self.should_be_interested().await;
        if !should_be {
            if self.flags.am_interested() {
                self.flags.set_am_interested(false);
                self.sync_metrics_flags();
                self.connection.send(Message::NotInterested).await?;
            }
            return Ok(());
        }

        if !self.flags.am_interested() {
            self.flags.set_am_interested(true);
            self.sync_metrics_flags();
            self.connection.send(Message::Interested).await?;
        }

        if self.flags.is_choking() {
            return Ok(());
        }

        if self.current_piece.is_none()
            && let Some((index, is_endgame)) =
                self.reserve_interesting_piece().await
            && let Some(piece_len) = self.torrent_info.piece_len(index)
        {
            self.current_piece = Some(Piece::new(index, piece_len));
            self.current_piece_endgame = is_endgame;
        }

        self.pump_requests().await?;
        Ok(())
    }
}
