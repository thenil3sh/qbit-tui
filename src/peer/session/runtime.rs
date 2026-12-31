use std::{
    sync::PoisonError,
    time::{Duration, Instant},
};

use tokio::{sync::broadcast::error::RecvError, time::MissedTickBehavior};

use crate::peer::{
    Message, PeerSession as Session, Piece, SessionError as Error,
    choking::SessionCommand, session,
};

const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(90);
const PEER_INACTIVITY_TIMEOUT: Duration = Duration::from_secs(120);
const SNUB_TIMEOUT: Duration = Duration::from_secs(30);

impl Session {
    /// Runs the peer wire session loop until the peer disconnects, times out,
    /// violates the protocol, or receives a shutdown command.
    ///
    /// # Errors
    /// Returns [`Error`] on socket I/O failure, timeout, or protocol violation.
    pub async fn run(&mut self) -> Result<(), Error> {
        self.run_with_timeouts(
            KEEPALIVE_INTERVAL,
            PEER_INACTIVITY_TIMEOUT,
            SNUB_TIMEOUT,
        )
        .await
    }

    pub(crate) async fn run_with_timeouts(
        &mut self,
        keepalive_interval: Duration,
        inactivity_timeout: Duration,
        snub_timeout: Duration,
    ) -> Result<(), Error> {
        self.sync_metrics_flags();
        self.send_bitfield().await?;
        self.connection.send(Message::Choke).await?;

        let mut keepalive = tokio::time::interval(keepalive_interval);
        keepalive.set_missed_tick_behavior(MissedTickBehavior::Delay);
        keepalive.tick().await; // skip immediate first tick

        let mut last_rx = Instant::now();

        let result = 'session: loop {
            let inactivity_deadline = last_rx
                .checked_add(inactivity_timeout)
                .unwrap_or_else(Instant::now);
            let snub_deadline = self
                .current_piece
                .as_ref()
                .and_then(|p| p.request_deadline(snub_timeout));

            tokio::select! {
                message = self.connection.read_message() => {
                    let message = match message {
                        Ok(m) => {
                            last_rx = Instant::now();
                            m
                        }
                        Err(err) => break 'session Err(err.into()),
                    };
                    let event = match self.handle_message(message) {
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
                        Err(RecvError::Lagged(_)) => {
                            if let Err(err) = self.reconcile_lagged_commits().await {
                                break 'session Err(err);
                            }
                        }
                        Err(RecvError::Closed) => break 'session Ok(()),
                    }
                }
                cmd = async {
                    match self.cmd_rx.as_mut() {
                        Some(rx) => rx.recv().await,
                        None => std::future::pending().await,
                    }
                } => {
                    match self.handle_coordinator_cmd(cmd).await {
                        Ok(true) => {}
                        Ok(false) => break 'session Ok(()),
                        Err(err) => break 'session Err(err),
                    }
                }
                _ = keepalive.tick() => {
                    if let Err(err) = self.connection.send(Message::KeepAlive).await {
                        break 'session Err(err);
                    }
                }
                () = tokio::time::sleep_until(inactivity_deadline.into()) => {
                    break 'session Err(Error::TimeOut);
                }
                () = async {
                    match snub_deadline {
                        Some(deadline) => tokio::time::sleep_until(deadline.into()).await,
                        None => std::future::pending().await,
                    }
                } => {
                    self.cancel_stalled_piece().await;
                    break 'session Err(Error::TimeOut);
                }
            }

            if let Err(err) = self.try_reschedule().await {
                break 'session Err(err);
            }
        };

        self.cleanup();
        result
    }

    async fn handle_coordinator_cmd(
        &mut self,
        cmd: Option<SessionCommand>,
    ) -> session::Result<bool> {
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
                    self.connection.send(msg).await?;
                }
                Ok(true)
            }
            Some(SessionCommand::CancelPiece(index)) => {
                if let Some(piece) = self.current_piece.as_ref()
                    && piece.index() == index
                    && let Some(mut cancelled) = self.current_piece.take()
                {
                    self.current_piece_endgame = false;
                    for (offset, length) in cancelled.drain_on_fly() {
                        self.connection
                            .send(Message::Cancel {
                                index,
                                offset,
                                length,
                            })
                            .await?;
                    }
                }
                Ok(true)
            }
            Some(SessionCommand::Shutdown) | None => Ok(false),
        }
    }

    async fn cancel_stalled_piece(&mut self) {
        if let Some(mut stalled) = self.current_piece.take() {
            let index = stalled.index();
            if !self.current_piece_endgame {
                self.state
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .remove_in_flight(index);
            }
            self.current_piece_endgame = false;
            for (offset, length) in stalled.drain_on_fly() {
                let _ = self
                    .connection
                    .send(Message::Cancel {
                        index,
                        offset,
                        length,
                    })
                    .await;
            }
        }
    }

    pub(crate) async fn reconcile_lagged_commits(
        &mut self,
    ) -> session::Result<()> {
        let should_cancel = self.current_piece.as_ref().is_some_and(|piece| {
            self.state
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .have_piece(piece.index())
        });
        if should_cancel && let Some(mut cancelled) = self.current_piece.take()
        {
            let index = cancelled.index();
            self.current_piece_endgame = false;
            for (offset, length) in cancelled.drain_on_fly() {
                self.connection
                    .send(Message::Cancel {
                        index,
                        offset,
                        length,
                    })
                    .await?;
            }
        }
        Ok(())
    }

    fn cleanup(&mut self) {
        if let Some(piece) = self.current_piece.take()
            && !self.current_piece_endgame
        {
            self.state
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove_in_flight(piece.index());
        }
        self.current_piece_endgame = false;
        self.picker
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .on_peer_disconnect(&self.bit_field);
    }

    /// Reconciles interest state, reserves a piece when unchoked, and pipelines requests.
    async fn try_reschedule(&mut self) -> session::Result<()> {
        let should_be = self.should_be_interested();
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
            && let Some((index, is_endgame)) = self.reserve_interesting_piece()
            && let Some(piece_len) = self.torrent_info.piece_len(index)
        {
            self.current_piece = Some(Piece::new(index, piece_len));
            self.current_piece_endgame = is_endgame;
        }

        self.pump_requests().await?;
        Ok(())
    }
}
