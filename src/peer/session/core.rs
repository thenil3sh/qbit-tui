use std::{collections::VecDeque, sync::Arc};

use tokio::sync::{Mutex, broadcast, mpsc};
use tracing::warn;

use crate::{
    peer::{
        Bitfield, Connection, Message, Piece,
        choking::{PeerMetrics, SessionCommand},
        session,
    },
    torrent::{
        self, CommitEvent, CommitJob, FileLayout, PiecePicker, commit,
        info::NormalisedInfo,
    },
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UploadRequest {
    pub index: u32,
    pub offset: u32,
    pub length: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChokingMode {
    /// Standalone mode: unchokes peers immediately when they send `Interested`.
    AutoUnchoke,
    /// Coordinator mode: choking decisions are driven via `SessionCommand::SetChoking`.
    Managed,
}

#[allow(clippy::struct_excessive_bools)]
pub struct Session {
    pub(crate) commit_tx: mpsc::Sender<CommitJob>,
    pub(crate) commit_rx: broadcast::Receiver<commit::Event>,
    pub(crate) connection: Connection,
    pub(crate) torrent_info: Arc<NormalisedInfo>,
    pub(crate) file_layout: Arc<FileLayout>,
    pub(crate) current_piece: Option<Piece>,
    pub(crate) current_piece_endgame: bool,
    pub(crate) state: Arc<Mutex<torrent::State>>,
    pub(crate) picker: Arc<Mutex<PiecePicker>>,
    pub(crate) cmd_rx: Option<mpsc::Receiver<SessionCommand>>,
    pub(crate) choking_mode: ChokingMode,
    pub(crate) metrics: Arc<PeerMetrics>,
    pub(crate) pending_uploads: VecDeque<UploadRequest>,
    pub(crate) is_choking: bool,
    pub(crate) is_interested: bool,
    pub(crate) am_choking: bool,
    pub(crate) am_interested: bool,
    pub(crate) bit_field: Bitfield,
    pub(crate) bad_piece_strikes: u8,
}

impl Session {
    /// Creates a standalone [`Session`] with a local [`PiecePicker`] and auto-unchoke behavior.
    #[must_use]
    pub fn new(
        connection: Connection,
        torrent_info: Arc<NormalisedInfo>,
        file_layout: Arc<FileLayout>,
        state: Arc<Mutex<torrent::State>>,
        commit_tx: mpsc::Sender<CommitJob>,
        commit_rx: broadcast::Receiver<commit::Event>,
    ) -> Self {
        let num_pieces = torrent_info.num_pieces();
        let picker = Arc::new(Mutex::new(PiecePicker::new(num_pieces)));
        let metrics = Arc::new(PeerMetrics::new(
            connection.peer.socket_addr(),
            connection.peer.id,
        ));
        Self {
            commit_tx,
            commit_rx,
            connection,
            torrent_info,
            file_layout,
            state,
            picker,
            cmd_rx: None,
            choking_mode: ChokingMode::AutoUnchoke,
            metrics,
            pending_uploads: VecDeque::new(),
            current_piece: None,
            current_piece_endgame: false,
            is_choking: true,
            is_interested: false,
            am_choking: true,
            am_interested: false,
            bit_field: Bitfield::new(usize::try_from(num_pieces).unwrap_or(0)),
            bad_piece_strikes: 0,
        }
    }

    /// Creates a swarm-managed [`Session`] wired to a shared [`PiecePicker`],
    /// [`PeerMetrics`], and [`ChokeCoordinator`] command channel.
    #[must_use]
    #[allow(clippy::too_many_arguments)]
    pub fn with_coordinator(
        connection: Connection,
        torrent_info: Arc<NormalisedInfo>,
        file_layout: Arc<FileLayout>,
        state: Arc<Mutex<torrent::State>>,
        picker: Arc<Mutex<PiecePicker>>,
        metrics: Arc<PeerMetrics>,
        cmd_rx: mpsc::Receiver<SessionCommand>,
        commit_tx: mpsc::Sender<CommitJob>,
        commit_rx: broadcast::Receiver<commit::Event>,
    ) -> Self {
        let num_pieces =
            usize::try_from(torrent_info.num_pieces()).unwrap_or(0);
        Self {
            commit_tx,
            commit_rx,
            connection,
            torrent_info,
            file_layout,
            state,
            picker,
            cmd_rx: Some(cmd_rx),
            choking_mode: ChokingMode::Managed,
            metrics,
            pending_uploads: VecDeque::new(),
            current_piece: None,
            current_piece_endgame: false,
            is_choking: true,
            is_interested: false,
            am_choking: true,
            am_interested: false,
            bit_field: Bitfield::new(num_pieces),
            bad_piece_strikes: 0,
        }
    }

    pub(crate) fn sync_metrics_flags(&self) {
        self.metrics.set_flags(
            self.is_choking,
            self.is_interested,
            self.am_choking,
            self.am_interested,
        );
    }

    pub(crate) async fn handle_commit_event(
        &mut self,
        event: commit::Event,
    ) -> session::Result<()> {
        match event {
            CommitEvent::PieceCommit(index) => {
                self.connection.send(Message::Have(index)).await?;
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
            }
            CommitEvent::FailedCommit => {
                warn!(peer = %self.connection.peer.ip, "committer reported a failed piece commit");
            }
        }
        Ok(())
    }

    /// Repeatedly places piece block requests into the pipeline up to `Piece`'s capacity.
    pub(crate) async fn pump_requests(&mut self) -> session::Result<()> {
        if self.is_choking || !self.am_interested {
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
}
