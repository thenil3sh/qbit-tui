use std::{
    sync::PoisonError,
    time::{Duration, Instant},
};

use tokio::{
    io,
    sync::{broadcast::error::RecvError, mpsc},
    time::MissedTickBehavior,
};
use tracing::warn;

use crate::{
    peer::{
        Message, PeerSession as Session, Piece, SessionError as Error,
        choking::SessionCommand, session,
    },
    torrent::{CommitEvent, commit},
};

const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(90);
const PEER_INACTIVITY_TIMEOUT: Duration = Duration::from_secs(120);
const SNUB_TIMEOUT: Duration = Duration::from_secs(30);

async fn next_coordinator_cmd(
    cmd_rx: Option<&mut mpsc::Receiver<SessionCommand>>,
) -> Option<SessionCommand> {
    match cmd_rx {
        Some(rx) => rx.recv().await,
        None => std::future::pending().await,
    }
}

async fn wait_snub_deadline(deadline: Option<Instant>) {
    match deadline {
        Some(at) => tokio::time::sleep_until(at.into()).await,
        None => std::future::pending().await,
    }
}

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

        let result = loop {
            let inactivity_deadline = last_rx
                .checked_add(inactivity_timeout)
                .unwrap_or_else(Instant::now);
            let snub_deadline = self
                .current_piece
                .as_ref()
                .and_then(|p| p.request_deadline(snub_timeout));
            let wait_piece_release = self.current_piece.is_none()
                && !self.flags.is_choking()
                && self.flags.am_interested();

            let step: session::Result<bool> = tokio::select! {
                message = self.connection.read_message() => {
                    self.process_wire_turn(message, &mut last_rx).await
                }
                commit = self.commit_rx.recv() => {
                    self.process_commit_recv(commit).await
                }
                cmd = next_coordinator_cmd(self.cmd_rx.as_mut()) => {
                    self.handle_coordinator_cmd(cmd).await
                }
                res = self.piece_released_rx.changed(), if wait_piece_release => {
                    Ok(res.is_ok())
                }
                _ = keepalive.tick() => {
                    self.connection.send(Message::KeepAlive).await.map(|()| true)
                }
                () = tokio::time::sleep_until(inactivity_deadline.into()) => {
                    Err(Error::TimeOut)
                }
                () = wait_snub_deadline(snub_deadline) => {
                    let _ = self.cancel_stalled_piece().await;
                    Err(Error::TimeOut)
                }
            };

            match step {
                Ok(true) => {}
                Ok(false) => break Ok(()),
                Err(err) => break Err(err),
            }
            if let Err(err) = self.try_reschedule().await {
                break Err(err);
            }
        };

        self.cleanup();
        result
    }

    async fn process_wire_turn(
        &mut self,
        res: io::Result<Message>,
        last_rx: &mut Instant,
    ) -> session::Result<bool> {
        let message = res?;
        *last_rx = Instant::now();
        self.handle_message(message).await?;
        self.drain_pending_uploads().await?;
        Ok(true)
    }

    async fn process_commit_recv(
        &mut self,
        res: Result<commit::Event, RecvError>,
    ) -> session::Result<bool> {
        match res {
            Ok(ev) => {
                self.handle_commit_event(ev).await?;
                Ok(true)
            }
            Err(RecvError::Lagged(_)) => {
                self.reconcile_lagged_commits().await?;
                Ok(true)
            }
            Err(RecvError::Closed) => Ok(false),
        }
    }

    async fn handle_commit_event(
        &mut self,
        event: commit::Event,
    ) -> session::Result<()> {
        match event {
            CommitEvent::PieceCommit(index) => {
                self.connection.send(Message::Have(index)).await?;
                if self
                    .current_piece
                    .as_ref()
                    .is_some_and(|piece| piece.index() == index)
                {
                    self.cancel_current_piece().await?;
                }
            }
            CommitEvent::FailedCommit => {
                warn!(peer = %self.connection.peer.ip, "committer reported a failed piece commit");
            }
        }
        Ok(())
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
                if self
                    .current_piece
                    .as_ref()
                    .is_some_and(|piece| piece.index() == index)
                {
                    self.cancel_current_piece().await?;
                }
                Ok(true)
            }
            Some(SessionCommand::Shutdown) | None => Ok(false),
        }
    }

    async fn cancel_stalled_piece(&mut self) -> session::Result<()> {
        if let Some(piece) = self.release_current_piece() {
            self.send_piece_cancels(piece).await?;
        }
        Ok(())
    }

    async fn cancel_current_piece(&mut self) -> session::Result<()> {
        let Some(piece) = self.current_piece.take() else {
            return Ok(());
        };
        self.current_piece_endgame = false;
        self.send_piece_cancels(piece).await
    }

    async fn send_piece_cancels(
        &mut self,
        mut piece: Piece,
    ) -> session::Result<()> {
        let index = piece.index();
        for (offset, length) in piece.drain_on_fly() {
            self.connection
                .send(Message::Cancel {
                    index,
                    offset,
                    length,
                })
                .await?;
        }
        Ok(())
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
        if should_cancel {
            self.cancel_current_piece().await?;
        }
        Ok(())
    }

    fn cleanup(&mut self) {
        let _ = self.release_current_piece();
        self.picker
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .on_peer_disconnect(&self.bit_field);
    }

    /// Reconciles interest state, reserves a piece when unchoked, and pipelines requests.
    async fn try_reschedule(&mut self) -> session::Result<()> {
        if !self.reconcile_interest().await? || self.flags.is_choking() {
            return Ok(());
        }

        if self.current_piece.is_none() {
            // Mark current release generation seen before reading `state` so a
            // concurrent `remove_in_flight` + `send(())` cannot be missed.
            self.piece_released_rx.mark_unchanged();
            if let Some((index, is_endgame)) = self.reserve_interesting_piece()
                && let Some(piece_len) = self.torrent_info.piece_len(index)
            {
                self.current_piece = Some(Piece::new(index, piece_len));
                self.current_piece_endgame = is_endgame;
            }
        }

        self.pump_requests().await
    }

    async fn pump_requests(&mut self) -> session::Result<()> {
        if self.flags.is_choking() || !self.flags.am_interested() {
            return Ok(());
        }
        let Some(ref mut current_piece) = self.current_piece else {
            return Ok(());
        };
        while current_piece.can_request_more() {
            let Some(piece_request) = current_piece.next_block() else {
                break;
            };
            self.connection.send(piece_request).await?;
        }
        Ok(())
    }

    async fn reconcile_interest(&mut self) -> session::Result<bool> {
        let should_be = self.should_be_interested();
        if should_be && !self.flags.am_interested() {
            self.flags.set_am_interested(true);
            self.sync_metrics_flags();
            self.connection.send(Message::Interested).await?;
        } else if !should_be && self.flags.am_interested() {
            self.flags.set_am_interested(false);
            self.sync_metrics_flags();
            self.connection.send(Message::NotInterested).await?;
        }
        Ok(should_be)
    }
}
