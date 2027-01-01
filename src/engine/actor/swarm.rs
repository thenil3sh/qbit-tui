use std::{
    collections::HashMap,
    net::SocketAddr,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use tokio::{
    sync::{broadcast, mpsc, watch},
    task::{Id as TaskId, JoinError, JoinHandle, JoinSet},
    time::timeout,
};
use tracing::{debug, warn};

use crate::{
    engine::actor::pool::PeerPool,
    peer::{
        self, Connection, CoordinatorHandles, Handshake, Peer, PeerSession,
        SessionContext,
        choking::{ChokeCoordinator, PeerMetrics},
        id::Id as PeerId,
    },
    torrent::{
        CommitEvent, Committer, CommitterHandle, FileLayout, InfoHash,
        PiecePicker, State, info::NormalisedInfo,
    },
};

const PEER_CONNECT_TIMEOUT: Duration = Duration::from_secs(8);
const PEER_COOLDOWN: Duration = Duration::from_secs(60);
const SESSION_COOLDOWN: Duration = Duration::from_secs(15);
const HEALTHY_SESSION_THRESHOLD: Duration = Duration::from_secs(60);
const MAX_CONCURRENT_DIALS: usize = 8;

#[derive(Copy, Clone)]
struct RegisteredSession {
    session_id: u64,
    addr: SocketAddr,
    started_at: Instant,
}

pub(super) struct ActiveSessionOutcome {
    pub(super) session_id: u64,
    pub(super) addr: SocketAddr,
    pub(super) result: Result<(), peer::SessionError>,
}

pub(super) enum DialOutcome {
    Connected(Connection),
    Failed(SocketAddr),
}

pub(super) enum SwarmEvent {
    Dial(DialOutcome),
    SessionExit(Result<(TaskId, ActiveSessionOutcome), JoinError>),
    Commit(Result<CommitEvent, broadcast::error::RecvError>),
    PieceInFlight { piece_index: u32, active: bool },
}

#[derive(Clone, Copy)]
pub(super) struct SwarmSessionContext<'a> {
    pub(super) info: &'a Arc<NormalisedInfo>,
    pub(super) layout: &'a Arc<FileLayout>,
    pub(super) state: &'a Arc<Mutex<State>>,
    pub(super) picker: &'a Arc<Mutex<PiecePicker>>,
    pub(super) state_dir: Option<&'a PathBuf>,
    pub(super) max_peers: usize,
    pub(super) own_peer_id: PeerId,
}

/// Owns the single-writer [`Committer`] task, shutdown channel, and event subscription.
#[derive(Default)]
pub(super) struct CommitterSupervisor {
    client: Option<CommitterHandle>,
    shutdown_tx: Option<watch::Sender<bool>>,
    handle: Option<JoinHandle<()>>,
    commit_rx: Option<broadcast::Receiver<CommitEvent>>,
}

impl CommitterSupervisor {
    pub(super) const fn is_active(&self) -> bool {
        self.handle.is_some()
    }

    pub(super) const fn client(&self) -> Option<&CommitterHandle> {
        self.client.as_ref()
    }

    pub(super) fn ensure_started(
        &mut self,
        state: &Arc<Mutex<State>>,
        info_hash: InfoHash,
        info: &Arc<NormalisedInfo>,
        layout: &Arc<FileLayout>,
        state_dir: Option<&PathBuf>,
    ) {
        if self.handle.is_some() {
            return;
        }
        let (mut committer, committer_client) = Committer::new(
            state.clone(),
            info_hash,
            info.clone(),
            layout.clone(),
        );
        committer = committer.with_state_dir(state_dir.cloned());
        let rx = committer_client.subscribe();
        let (shutdown_tx, shutdown_rx) = watch::channel(false);

        let handle = tokio::spawn(async move {
            if let Err(err) = committer.run_with_shutdown(shutdown_rx).await {
                warn!(error = %err, "committer stopped with error");
            }
        });

        self.client = Some(committer_client);
        self.shutdown_tx = Some(shutdown_tx);
        self.handle = Some(handle);
        self.commit_rx = Some(rx);
    }

    pub(super) async fn recv_event(
        &mut self,
    ) -> Result<CommitEvent, broadcast::error::RecvError> {
        match self.commit_rx.as_mut() {
            Some(rx) => rx.recv().await,
            None => std::future::pending().await,
        }
    }

    pub(super) fn clear_event_rx(&mut self) {
        self.commit_rx = None;
    }

    pub(super) async fn stop(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(true);
        }
        self.client = None;
        self.commit_rx = None;
        if let Some(handle) = self.handle.take() {
            let _ = handle.await;
        }
    }
}

/// Owns active peer sessions, outbound dials, peer address pool, choking coordinator,
/// lifetime swarm byte counters, and the piece [`CommitterSupervisor`].
pub(super) struct Swarm {
    peers: PeerPool,
    choker: ChokeCoordinator,
    committer: CommitterSupervisor,
    piece_released_tx: watch::Sender<()>,
    in_flight_tx: mpsc::Sender<(u32, bool)>,
    in_flight_rx: mpsc::Receiver<(u32, bool)>,
    dial_tasks: JoinSet<DialOutcome>,
    session_tasks: JoinSet<ActiveSessionOutcome>,
    session_registry: HashMap<TaskId, RegisteredSession>,
    total_downloaded_lifetime: u64,
    total_uploaded_lifetime: u64,
}

impl Swarm {
    pub(super) fn new(max_unchoked: usize) -> Self {
        let (piece_released_tx, _) = watch::channel(());
        let (in_flight_tx, in_flight_rx) = mpsc::channel(256);
        Self {
            peers: PeerPool::default(),
            choker: ChokeCoordinator::new(max_unchoked),
            committer: CommitterSupervisor::default(),
            piece_released_tx,
            in_flight_tx,
            in_flight_rx,
            dial_tasks: JoinSet::new(),
            session_tasks: JoinSet::new(),
            session_registry: HashMap::new(),
            total_downloaded_lifetime: 0,
            total_uploaded_lifetime: 0,
        }
    }

    pub(super) fn start(&mut self, ctx: SwarmSessionContext<'_>) {
        self.committer.ensure_started(
            ctx.state,
            ctx.info.info_hash,
            ctx.info,
            ctx.layout,
            ctx.state_dir,
        );
        self.replenish_peers(
            ctx.max_peers,
            ctx.info.info_hash,
            ctx.own_peer_id,
        );
    }

    pub(super) async fn stop(&mut self) -> bool {
        let was_active = self.committer.is_active();
        self.abort_dials().await;
        self.shutdown_sessions().await;
        self.peers.clear_in_progress();
        self.committer.stop().await;
        was_active
    }

    pub(super) async fn abort_dials(&mut self) {
        self.dial_tasks.abort_all();
        while self.dial_tasks.join_next().await.is_some() {}
    }

    async fn shutdown_sessions(&mut self) {
        self.choker.shutdown_all().await;
        // Wait briefly for peer loops to exit gracefully before aborting remaining sockets.
        let _ = timeout(Duration::from_secs(2), async {
            while let Some(res) = self.session_tasks.join_next_with_id().await {
                self.finish_session_exit(res, None);
            }
        })
        .await;

        self.session_tasks.abort_all();
        while let Some(res) = self.session_tasks.join_next_with_id().await {
            self.finish_session_exit(res, None);
        }
        self.session_registry.clear();
    }

    pub(super) async fn next_event(&mut self) -> SwarmEvent {
        loop {
            tokio::select! {
                Some(res) = self.dial_tasks.join_next(), if !self.dial_tasks.is_empty() => {
                    if let Ok(outcome) = res {
                        return SwarmEvent::Dial(outcome);
                    }
                }
                Some(res) = self.session_tasks.join_next_with_id(), if !self.session_tasks.is_empty() => {
                    return SwarmEvent::SessionExit(res);
                }
                commit_ev = self.committer.recv_event() => {
                    return SwarmEvent::Commit(commit_ev);
                }
                Some((piece_index, active)) = self.in_flight_rx.recv() => {
                    return SwarmEvent::PieceInFlight { piece_index, active };
                }
            }
        }
    }

    pub(super) fn clear_commit_rx(&mut self) {
        self.committer.clear_event_rx();
    }

    pub(super) fn enqueue_peers(&mut self, peers: Vec<Peer>) {
        self.peers.enqueue_unique(peers);
    }

    pub(super) fn replenish_peers(
        &mut self,
        max_peers: usize,
        info_hash: InfoHash,
        own_peer_id: PeerId,
    ) {
        while let Some(peer) =
            self.peers.pop_dialable(max_peers, MAX_CONCURRENT_DIALS)
        {
            self.spawn_dial(peer, info_hash, own_peer_id);
        }
    }

    fn spawn_dial(
        &mut self,
        peer: Peer,
        info_hash: InfoHash,
        own_peer_id: PeerId,
    ) {
        let addr = peer.socket_addr();
        self.dial_tasks.spawn(async move {
            let handshake = Handshake::with_peer_id(&info_hash, own_peer_id);
            match timeout(PEER_CONNECT_TIMEOUT, async {
                let mut conn = peer.connect().await?;
                conn.handshake(handshake).await?;
                Ok::<Connection, std::io::Error>(conn)
            })
            .await
            {
                Ok(Ok(conn)) => DialOutcome::Connected(conn),
                _ => DialOutcome::Failed(addr),
            }
        });
    }

    pub(super) fn handle_dial_outcome(
        &mut self,
        outcome: DialOutcome,
        ctx: SwarmSessionContext<'_>,
    ) -> bool {
        match outcome {
            DialOutcome::Connected(conn) => {
                let retries =
                    self.peers.mark_dial_connected(&conn.peer.socket_addr());
                self.attach_with_origin(conn, Some(retries), ctx)
            }
            DialOutcome::Failed(addr) => {
                self.peers.mark_dial_failed(&addr, PEER_COOLDOWN);
                false
            }
        }
    }

    pub(super) fn handle_session_exit(
        &mut self,
        res: Result<(TaskId, ActiveSessionOutcome), JoinError>,
    ) {
        self.finish_session_exit(res, Some(SESSION_COOLDOWN));
    }

    fn finish_session_exit(
        &mut self,
        res: Result<(TaskId, ActiveSessionOutcome), JoinError>,
        cooldown: Option<Duration>,
    ) {
        match res {
            Ok((task_id, outcome)) => {
                let healthy = self
                    .session_registry
                    .remove(&task_id)
                    .is_some_and(|entry| {
                        entry.started_at.elapsed() >= HEALTHY_SESSION_THRESHOLD
                    });
                if healthy {
                    self.peers.reset_outbound_retries(&outcome.addr);
                }
                self.unregister_session(
                    outcome.session_id,
                    outcome.addr,
                    cooldown,
                );
                if let Err(err) = outcome.result {
                    debug!(peer = %outcome.addr, error = %err, "peer session ended");
                }
            }
            Err(join_err) => {
                if let Some(entry) =
                    self.session_registry.remove(&join_err.id())
                {
                    self.unregister_session(entry.session_id, entry.addr, None);
                }
            }
        }
    }

    fn unregister_session(
        &mut self,
        session_id: u64,
        addr: SocketAddr,
        cooldown: Option<Duration>,
    ) {
        if let Some(metrics) = self.choker.unregister(session_id) {
            self.total_downloaded_lifetime = self
                .total_downloaded_lifetime
                .saturating_add(metrics.downloaded_bytes());
            self.total_uploaded_lifetime = self
                .total_uploaded_lifetime
                .saturating_add(metrics.uploaded_bytes());
        }
        self.peers.remove_active(&addr, cooldown);
    }

    pub(super) fn can_accept_peer(
        &self,
        addr: SocketAddr,
        peer_id: Option<PeerId>,
        max_peers: usize,
        own_peer_id: PeerId,
    ) -> bool {
        if self.peers.total_slots() >= max_peers
            || self.peers.contains_active(&addr)
        {
            return false;
        }
        if let Some(pid) = peer_id
            && (pid == own_peer_id || self.choker.has_peer_id(pid))
        {
            return false;
        }
        true
    }

    pub(super) fn attach_inbound(
        &mut self,
        conn: Connection,
        ctx: SwarmSessionContext<'_>,
    ) -> bool {
        self.attach_with_origin(conn, None, ctx)
    }

    fn attach_with_origin(
        &mut self,
        conn: Connection,
        outbound_retries: Option<u32>,
        ctx: SwarmSessionContext<'_>,
    ) -> bool {
        let Some(client) = self.committer.client() else {
            return false;
        };
        let addr = conn.peer.socket_addr();
        if !self.can_accept_peer(
            addr,
            conn.peer.id,
            ctx.max_peers,
            ctx.own_peer_id,
        ) {
            return false;
        }

        let commit_tx = client.sender();
        let commit_rx = client.subscribe();
        if let Some(retries) = outbound_retries {
            self.peers.mark_outbound_active(conn.peer, retries);
        } else {
            self.peers.mark_inbound_active(addr);
        }

        let (session_id, metrics, cmd_rx) =
            self.choker.register(addr, conn.peer.id);
        let mut session = PeerSession::with_coordinator(
            conn,
            SessionContext {
                torrent_info: ctx.info.clone(),
                file_layout: ctx.layout.clone(),
                state: ctx.state.clone(),
                commit_tx,
                commit_rx,
            },
            CoordinatorHandles {
                picker: ctx.picker.clone(),
                metrics,
                cmd_rx,
                piece_released_tx: self.piece_released_tx.clone(),
                in_flight_tx: Some(self.in_flight_tx.clone()),
            },
        );

        let abort_handle = self.session_tasks.spawn(async move {
            let result = session.run().await;
            ActiveSessionOutcome {
                session_id,
                addr,
                result,
            }
        });
        self.session_registry.insert(
            abort_handle.id(),
            RegisteredSession {
                session_id,
                addr,
                started_at: Instant::now(),
            },
        );
        true
    }

    pub(super) fn sample_rates(&self, elapsed: Duration) {
        self.choker.sample_rates(elapsed);
    }

    pub(super) fn evaluate_choking(
        &mut self,
        is_seeding: bool,
        advance_round: bool,
    ) {
        self.choker.evaluate(is_seeding, advance_round);
    }

    pub(super) fn evaluate_idle_choking(&mut self, is_seeding: bool) {
        if self.choker.has_idle_interested_slots() {
            self.choker.evaluate(is_seeding, false);
        }
    }

    pub(super) fn broadcast_cancel(&self, piece_index: u32) {
        self.choker.broadcast_cancel(piece_index);
    }

    pub(super) fn has_active_peers(&self) -> bool {
        self.peers.has_active_peers()
    }

    pub(super) fn metrics_snapshot(&self) -> Vec<Arc<PeerMetrics>> {
        self.choker.metrics_snapshot()
    }

    pub(super) fn total_downloaded(&self) -> u64 {
        let (active_down, _) = self.choker.total_active_bytes();
        self.total_downloaded_lifetime.saturating_add(active_down)
    }

    pub(super) fn total_uploaded(&self) -> u64 {
        let (_, active_up) = self.choker.total_active_bytes();
        self.total_uploaded_lifetime.saturating_add(active_up)
    }

    pub(super) const fn lifetime_bytes(&self) -> (u64, u64) {
        (self.total_downloaded_lifetime, self.total_uploaded_lifetime)
    }

    #[cfg(test)]
    pub(super) const fn peers_mut_for_test(&mut self) -> &mut PeerPool {
        &mut self.peers
    }

    #[cfg(test)]
    pub(super) fn register_peer_for_test(
        &mut self,
        addr: SocketAddr,
        peer_id: Option<PeerId>,
    ) {
        let _ = self.choker.register(addr, peer_id);
        self.peers.mark_inbound_active(addr);
    }
}
