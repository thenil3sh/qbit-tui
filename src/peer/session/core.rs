use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
};

use tokio::sync::{broadcast, mpsc, watch};

use crate::{
    peer::{
        Bitfield, Connection, PeerWireFlags, Piece,
        choking::{PeerMetrics, SessionCommand},
    },
    torrent::{
        self, CommitJob, FileLayout, PiecePicker, commit, info::NormalisedInfo,
    },
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UploadRequest {
    pub index: u32,
    pub offset: u32,
    pub length: u32,
}

/// Choking policy for a [`Session`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChokingMode {
    /// Standalone mode: unchokes peers immediately when they send `Interested`.
    AutoUnchoke,
    /// Coordinator mode: choking decisions are driven via `SessionCommand::SetChoking`.
    Managed,
}

/// Shared torrent resources passed to a [`Session`].
pub struct SessionContext {
    /// Validated torrent info dictionary.
    pub torrent_info: Arc<NormalisedInfo>,
    /// Precomputed output/staging file layout.
    pub file_layout: Arc<FileLayout>,
    /// Shared piece-completion and in-flight state.
    pub state: Arc<Mutex<torrent::State>>,
    /// Channel to queue verified pieces for disk commit.
    pub commit_tx: mpsc::Sender<CommitJob>,
    /// Broadcast receiver for piece commit notifications.
    pub commit_rx: broadcast::Receiver<commit::Event>,
}

/// Swarm coordinator handles wired into a managed [`Session`].
pub struct CoordinatorHandles {
    /// Shared rarest-first piece picker.
    pub picker: Arc<Mutex<PiecePicker>>,
    /// Lock-free metrics shared with the choking coordinator and snapshots.
    pub metrics: Arc<PeerMetrics>,
    /// Command receiver driven by `ChokeCoordinator`.
    pub cmd_rx: mpsc::Receiver<SessionCommand>,
    /// Shared wakeup signal fired when a non-endgame `in_flight` piece is released without committing.
    pub piece_released_tx: watch::Sender<()>,
    /// Optional channel notified when a non-endgame piece enters (`true`) or leaves (`false`) in-flight reservation.
    pub in_flight_tx: Option<mpsc::Sender<(u32, bool)>>,
}

/// Asynchronous peer wire session managing BEP-3 download and upload state.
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
    pub(crate) flags: PeerWireFlags,
    pub(crate) bit_field: Bitfield,
    pub(crate) bad_piece_strikes: u8,
    pub(crate) piece_released_tx: watch::Sender<()>,
    pub(crate) piece_released_rx: watch::Receiver<()>,
    pub(crate) in_flight_tx: Option<mpsc::Sender<(u32, bool)>>,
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
        let (piece_released_tx, piece_released_rx) = watch::channel(());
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
            flags: PeerWireFlags::INITIAL,
            bit_field: Bitfield::new(usize::try_from(num_pieces).unwrap_or(0)),
            bad_piece_strikes: 0,
            piece_released_tx,
            piece_released_rx,
            in_flight_tx: None,
        }
    }

    /// Creates a swarm-managed [`Session`] wired to a shared [`PiecePicker`],
    /// [`PeerMetrics`], and [`ChokeCoordinator`](crate::peer::choking::ChokeCoordinator)
    /// command channel.
    #[must_use]
    pub fn with_coordinator(
        connection: Connection,
        ctx: SessionContext,
        coord: CoordinatorHandles,
    ) -> Self {
        let num_pieces =
            usize::try_from(ctx.torrent_info.num_pieces()).unwrap_or(0);
        let piece_released_rx = coord.piece_released_tx.subscribe();
        Self {
            commit_tx: ctx.commit_tx,
            commit_rx: ctx.commit_rx,
            connection,
            torrent_info: ctx.torrent_info,
            file_layout: ctx.file_layout,
            state: ctx.state,
            picker: coord.picker,
            cmd_rx: Some(coord.cmd_rx),
            choking_mode: ChokingMode::Managed,
            metrics: coord.metrics,
            pending_uploads: VecDeque::new(),
            current_piece: None,
            current_piece_endgame: false,
            flags: PeerWireFlags::INITIAL,
            bit_field: Bitfield::new(num_pieces),
            bad_piece_strikes: 0,
            piece_released_tx: coord.piece_released_tx,
            piece_released_rx,
            in_flight_tx: coord.in_flight_tx,
        }
    }

    pub(crate) fn sync_metrics_flags(&self) {
        self.metrics.set_flags(self.flags);
    }
}
