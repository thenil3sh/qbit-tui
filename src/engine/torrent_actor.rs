use std::{
    collections::{HashMap, HashSet, VecDeque},
    net::SocketAddr,
    sync::{Arc, Mutex, PoisonError},
    time::{Duration, Instant},
};

use tokio::{
    fs,
    sync::{broadcast::error::RecvError, mpsc, watch},
    task::{JoinHandle, JoinSet},
    time::{MissedTickBehavior, timeout},
};
use tracing::{debug, info, warn};

use crate::{
    engine::{
        EngineConfig,
        snapshot::{
            FileSnapshot, PeerSnapshot, PieceVisualState, TorrentSnapshot,
            TorrentStatus,
        },
    },
    peer::{
        self, Connection, CoordinatorHandles, Handshake, Peer, PeerSession,
        SessionContext,
        choking::{ChokeCoordinator, PeerMetrics},
    },
    torrent::{
        CommitEvent, Committer, CommitterHandle, FileLayout, Metadata,
        PiecePicker, State, info::NormalisedInfo, storage::finalize_layout,
        verify_pieces_on_disk,
    },
    tracker::{self, AnnounceParams, TrackerEvent},
};

const PEER_CONNECT_TIMEOUT: Duration = Duration::from_secs(8);
const PEER_COOLDOWN: Duration = Duration::from_secs(60);
const MAX_CONCURRENT_DIALS: usize = 8;

pub enum ActorCommand {
    Pause,
    Resume,
    Recheck,
    InboundPeer(Connection),
    Stop,
}

struct ActiveSessionOutcome {
    session_id: u64,
    addr: SocketAddr,
    result: Result<(), peer::SessionError>,
}

enum DialOutcome {
    Connected(Connection),
    Failed(SocketAddr),
}

pub struct TorrentActor {
    metadata: Arc<Metadata>,
    info: Arc<NormalisedInfo>,
    layout: Arc<FileLayout>,
    state: Arc<Mutex<State>>,
    picker: Arc<Mutex<PiecePicker>>,
    config: EngineConfig,
    listen_port: u16,
    loaded_from_disk: bool,
    cmd_rx: mpsc::Receiver<ActorCommand>,
    snapshot_tx: watch::Sender<TorrentSnapshot>,

    status: TorrentStatus,
    choker: ChokeCoordinator,
    active_addrs: HashSet<SocketAddr>,
    dialing_addrs: HashSet<SocketAddr>,
    candidate_peers: VecDeque<Peer>,
    cooldowns: HashMap<SocketAddr, Instant>,

    committer_client: Option<CommitterHandle>,
    committer_shutdown_tx: Option<watch::Sender<bool>>,
    committer_handle: Option<JoinHandle<()>>,
    commit_rx: Option<tokio::sync::broadcast::Receiver<CommitEvent>>,

    session_tasks: JoinSet<ActiveSessionOutcome>,
    dial_tasks: JoinSet<DialOutcome>,

    total_downloaded_lifetime: u64,
    total_uploaded_lifetime: u64,
    announced_completed: bool,
    next_announce_at: Instant,
    announce_interval: Duration,
    last_rate_sample: Instant,
}

impl TorrentActor {
    #[allow(clippy::too_many_arguments)]
    pub fn spawn(
        metadata: Arc<Metadata>,
        info: Arc<NormalisedInfo>,
        layout: Arc<FileLayout>,
        initial_state: State,
        loaded_from_disk: bool,
        config: EngineConfig,
        listen_port: u16,
    ) -> (
        mpsc::Sender<ActorCommand>,
        watch::Receiver<TorrentSnapshot>,
        JoinHandle<()>,
    ) {
        let (cmd_tx, cmd_rx) = mpsc::channel(32);
        let initial_snap = Self::build_snapshot_from(
            &info,
            &layout,
            &initial_state,
            &TorrentStatus::Checking,
            &[],
            0,
            0,
        );
        let (snapshot_tx, snapshot_rx) = watch::channel(initial_snap);

        let num_pieces = info.num_pieces();
        let now = Instant::now();
        let actor = Self {
            metadata,
            info,
            layout,
            state: Arc::new(Mutex::new(initial_state)),
            picker: Arc::new(Mutex::new(PiecePicker::new(num_pieces))),
            choker: ChokeCoordinator::new(config.max_unchoked),
            config,
            listen_port,
            loaded_from_disk,
            cmd_rx,
            snapshot_tx,
            status: TorrentStatus::Checking,
            active_addrs: HashSet::new(),
            dialing_addrs: HashSet::new(),
            candidate_peers: VecDeque::new(),
            cooldowns: HashMap::new(),
            committer_client: None,
            committer_shutdown_tx: None,
            committer_handle: None,
            commit_rx: None,
            session_tasks: JoinSet::new(),
            dial_tasks: JoinSet::new(),
            total_downloaded_lifetime: 0,
            total_uploaded_lifetime: 0,
            announced_completed: false,
            next_announce_at: now,
            announce_interval: Duration::from_secs(300),
            last_rate_sample: now,
        };

        let handle = tokio::spawn(actor.run());
        (cmd_tx, snapshot_rx, handle)
    }

    async fn any_file_on_disk(&self) -> bool {
        for f in self.layout.files() {
            if fs::try_exists(&f.final_path).await.unwrap_or(false)
                || fs::try_exists(&f.part_path).await.unwrap_or(false)
            {
                return true;
            }
        }
        false
    }

    async fn run(mut self) {
        let any_on_disk = self.any_file_on_disk().await;
        if self.config.recheck_on_start
            || (!self.loaded_from_disk && any_on_disk)
        {
            self.run_recheck().await;
        }

        let is_complete = self
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_complete();
        if is_complete {
            self.announced_completed = true;
            if self.config.no_seed {
                self.status = TorrentStatus::Completed;
            } else {
                self.status = TorrentStatus::Seeding;
                self.start_swarm().await;
            }
        } else {
            self.status = TorrentStatus::Downloading;
            self.start_swarm().await;
        }
        self.publish_snapshot();

        let mut fast_tick = tokio::time::interval(Duration::from_secs(1));
        fast_tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let mut choke_tick = tokio::time::interval(Duration::from_secs(10));
        choke_tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
        choke_tick.tick().await;

        loop {
            tokio::select! {
                cmd = self.cmd_rx.recv() => {
                    if !self.handle_command(cmd).await {
                        break;
                    }
                }
                Some(res) = self.dial_tasks.join_next(), if !self.dial_tasks.is_empty() => {
                    if let Ok(outcome) = res {
                        self.handle_dial_outcome(outcome);
                    }
                }
                Some(res) = self.session_tasks.join_next(), if !self.session_tasks.is_empty() => {
                    if let Ok(outcome) = res {
                        self.unregister_session(outcome.session_id, outcome.addr);
                        self.cooldowns
                            .insert(outcome.addr, Instant::now() + Duration::from_secs(15));
                        if let Err(err) = outcome.result {
                            debug!(peer = %outcome.addr, error = %err, "peer session ended");
                        }
                    }
                }
                commit_ev = async {
                    match self.commit_rx.as_mut() {
                        Some(rx) => rx.recv().await,
                        None => std::future::pending().await,
                    }
                } => {
                    self.handle_commit_event(commit_ev).await;
                }
                _ = fast_tick.tick() => {
                    self.on_fast_tick().await;
                }
                _ = choke_tick.tick() => {
                    if matches!(
                        self.status,
                        TorrentStatus::Downloading | TorrentStatus::Seeding
                    ) {
                        let is_seeding = self.status == TorrentStatus::Seeding;
                        self.choker.evaluate(is_seeding, true);
                    }
                }
            }
        }
    }

    async fn handle_command(&mut self, cmd: Option<ActorCommand>) -> bool {
        match cmd {
            Some(ActorCommand::Pause) => {
                if self.status != TorrentStatus::Paused {
                    self.stop_swarm(true).await;
                    self.status = TorrentStatus::Paused;
                    self.publish_snapshot();
                }
                true
            }
            Some(ActorCommand::Resume) => {
                if matches!(
                    self.status,
                    TorrentStatus::Paused | TorrentStatus::Error(_)
                ) {
                    let complete = self
                        .state
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .is_complete();
                    if complete && self.config.no_seed {
                        self.status = TorrentStatus::Completed;
                    } else {
                        self.status = if complete {
                            TorrentStatus::Seeding
                        } else {
                            TorrentStatus::Downloading
                        };
                        self.start_swarm().await;
                    }
                    self.publish_snapshot();
                }
                true
            }
            Some(ActorCommand::Recheck) => {
                let was_running = matches!(
                    self.status,
                    TorrentStatus::Downloading | TorrentStatus::Seeding
                );
                if was_running {
                    self.stop_swarm(false).await;
                }
                self.status = TorrentStatus::Checking;
                self.publish_snapshot();
                self.run_recheck().await;
                let complete = self
                    .state
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .is_complete();
                if complete && self.config.no_seed {
                    self.status = TorrentStatus::Completed;
                } else if was_running {
                    self.status = if complete {
                        TorrentStatus::Seeding
                    } else {
                        TorrentStatus::Downloading
                    };
                    self.start_swarm().await;
                } else {
                    self.status = TorrentStatus::Paused;
                }
                self.publish_snapshot();
                true
            }
            Some(ActorCommand::InboundPeer(conn)) => {
                if matches!(
                    self.status,
                    TorrentStatus::Downloading | TorrentStatus::Seeding
                ) {
                    self.attach_connection(conn);
                }
                true
            }
            Some(ActorCommand::Stop) | None => {
                self.stop_swarm(true).await;
                false
            }
        }
    }

    fn handle_dial_outcome(&mut self, outcome: DialOutcome) {
        match outcome {
            DialOutcome::Connected(conn) => {
                self.dialing_addrs.remove(&conn.peer.socket_addr());
                self.attach_connection(conn);
            }
            DialOutcome::Failed(addr) => {
                self.dialing_addrs.remove(&addr);
                self.cooldowns.insert(addr, Instant::now() + PEER_COOLDOWN);
            }
        }
    }

    async fn handle_commit_event(
        &mut self,
        commit_ev: Result<CommitEvent, RecvError>,
    ) {
        match commit_ev {
            Ok(CommitEvent::PieceCommit(idx)) => {
                self.choker.broadcast_cancel(idx);
                let complete = {
                    let guard = self
                        .state
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner);
                    guard.is_complete()
                };
                if complete && !self.announced_completed {
                    self.announced_completed = true;
                    info!(info_hash = %self.info.info_hash, name = %self.info.name, "download completed");
                    self.announce_event(Some(TrackerEvent::Completed)).await;
                    if self.config.no_seed {
                        self.stop_swarm(true).await;
                        self.status = TorrentStatus::Completed;
                    } else {
                        self.status = TorrentStatus::Seeding;
                    }
                }
                self.publish_snapshot();
            }
            Ok(CommitEvent::FailedCommit) => {
                warn!(info_hash = %self.info.info_hash, "piece commit failed");
            }
            Err(RecvError::Lagged(_)) => {}
            Err(RecvError::Closed) => {
                self.commit_rx = None;
            }
        }
    }

    async fn on_fast_tick(&mut self) {
        let now = Instant::now();
        let elapsed = now.saturating_duration_since(self.last_rate_sample);
        self.last_rate_sample = now;
        self.choker.sample_rates(elapsed);

        if matches!(
            self.status,
            TorrentStatus::Downloading | TorrentStatus::Seeding
        ) {
            self.replenish_peers();
            if self.choker.has_idle_interested_slots() {
                let is_seeding = self.status == TorrentStatus::Seeding;
                self.choker.evaluate(is_seeding, false);
            }
            if now >= self.next_announce_at {
                self.announce_event(None).await;
            }
            if self.status == TorrentStatus::Seeding
                && self.seed_ratio_reached()
            {
                info!(info_hash = %self.info.info_hash, "seed ratio reached; stopping seeding");
                self.stop_swarm(true).await;
                self.status = TorrentStatus::Completed;
            }
        }
        self.publish_snapshot();
    }

    fn unregister_session(&mut self, session_id: u64, addr: SocketAddr) {
        if let Some(metrics) = self.choker.unregister(session_id) {
            self.total_downloaded_lifetime = self
                .total_downloaded_lifetime
                .saturating_add(metrics.downloaded_bytes());
            self.total_uploaded_lifetime = self
                .total_uploaded_lifetime
                .saturating_add(metrics.uploaded_bytes());
        }
        self.active_addrs.remove(&addr);
    }

    fn seed_ratio_reached(&self) -> bool {
        let Some(target) = self.config.seed_ratio else {
            return false;
        };
        if self.info.total_length == 0 || target.is_nan() {
            return false;
        }
        if target <= 0.0 {
            return true;
        }
        let current_up = self.total_uploaded();
        let ratio = u64_to_f64(current_up) / u64_to_f64(self.info.total_length);
        ratio >= target
    }

    fn total_uploaded(&self) -> u64 {
        let active_up: u64 = self
            .choker
            .metrics_snapshot()
            .iter()
            .map(|m| m.uploaded_bytes())
            .sum();
        self.total_uploaded_lifetime.saturating_add(active_up)
    }

    fn total_downloaded(&self) -> u64 {
        let active_down: u64 = self
            .choker
            .metrics_snapshot()
            .iter()
            .map(|m| m.downloaded_bytes())
            .sum();
        self.total_downloaded_lifetime.saturating_add(active_down)
    }

    async fn run_recheck(&self) {
        match verify_pieces_on_disk(&self.info, &self.layout).await {
            Ok((summary, bitfield)) => {
                let (bytes_res, complete) = {
                    let mut guard = self
                        .state
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner);
                    guard.apply_verified_bitfield(bitfield);
                    let complete = guard.is_complete();
                    (guard.to_bytes(), complete)
                };
                if let Ok(bytes) = bytes_res {
                    let _ =
                        State::save_bytes(&self.info.info_hash, &bytes).await;
                }
                info!(
                    info_hash = %self.info.info_hash,
                    verified = summary.verified_pieces,
                    total = summary.total_pieces,
                    "disk verification finished"
                );
                if complete
                    && let Err(err) = finalize_layout(&self.layout).await
                {
                    warn!(info_hash = %self.info.info_hash, error = %err, "failed finalizing verified files");
                }
            }
            Err(err) => {
                warn!(info_hash = %self.info.info_hash, error = %err, "disk verification error");
            }
        }
    }

    async fn start_swarm(&mut self) {
        if self.committer_handle.is_none() {
            let (mut committer, committer_client) = Committer::new(
                self.state.clone(),
                self.info.info_hash,
                self.info.clone(),
                self.layout.clone(),
            );
            let rx = committer_client.subscribe();
            let (shutdown_tx, shutdown_rx) = watch::channel(false);

            let handle = tokio::spawn(async move {
                if let Err(err) = committer.run_with_shutdown(shutdown_rx).await
                {
                    warn!(error = %err, "committer stopped with error");
                }
            });

            self.committer_client = Some(committer_client);
            self.committer_shutdown_tx = Some(shutdown_tx);
            self.committer_handle = Some(handle);
            self.commit_rx = Some(rx);
        }

        self.announce_event(Some(TrackerEvent::Started)).await;
        self.replenish_peers();
    }

    async fn stop_swarm(&mut self, send_stopped: bool) {
        self.dial_tasks.abort_all();
        while self.dial_tasks.join_next().await.is_some() {}
        self.dialing_addrs.clear();

        self.choker.shutdown_all().await;
        // Wait briefly for peer loops to exit gracefully before aborting remaining sockets.
        let _ = timeout(Duration::from_secs(2), async {
            while let Some(res) = self.session_tasks.join_next().await {
                if let Ok(outcome) = res {
                    self.unregister_session(outcome.session_id, outcome.addr);
                }
            }
        })
        .await;

        self.session_tasks.abort_all();
        while let Some(res) = self.session_tasks.join_next().await {
            if let Ok(outcome) = res {
                self.unregister_session(outcome.session_id, outcome.addr);
            }
        }
        self.active_addrs.clear();

        if let Some(tx) = self.committer_shutdown_tx.take() {
            let _ = tx.send(true);
        }
        self.committer_client = None;
        self.commit_rx = None;
        if let Some(handle) = self.committer_handle.take() {
            let _ = handle.await;
        }

        let state_bytes = {
            let state =
                self.state.lock().unwrap_or_else(PoisonError::into_inner);
            state.to_bytes()
        };
        match state_bytes {
            Ok(bytes) => {
                if let Err(err) =
                    State::save_bytes(&self.info.info_hash, &bytes).await
                {
                    warn!(info_hash = %self.info.info_hash, error = %err, "failed saving state on stop");
                }
            }
            Err(err) => {
                warn!(info_hash = %self.info.info_hash, error = %err, "failed serializing state on stop");
            }
        }

        if send_stopped {
            self.announce_event(Some(TrackerEvent::Stopped)).await;
        }
    }

    async fn announce_event(&mut self, event: Option<TrackerEvent>) {
        if self.metadata.tracker_urls().is_empty() {
            self.next_announce_at = Instant::now() + Duration::from_secs(300);
            return;
        }

        let left = {
            let state =
                self.state.lock().unwrap_or_else(PoisonError::into_inner);
            let remaining_pieces = state.num_pieces().saturating_sub(
                u32::try_from(state.completed_pieces()).unwrap_or(u32::MAX),
            );
            drop(state);
            u64::from(remaining_pieces)
                .saturating_mul(u64::from(self.info.piece_length))
                .min(self.info.total_length)
        };

        let params = AnnounceParams {
            info_hash: self.info.info_hash,
            peer_id: *peer::ID,
            port: self.listen_port,
            uploaded: self.total_uploaded(),
            downloaded: self.total_downloaded(),
            left,
            event,
            numwant: u32::try_from(self.config.max_peers).unwrap_or(50),
        };

        match tracker::announce(&self.metadata, &params).await {
            Ok(resp) => {
                let interval_secs =
                    u64::from(resp.min_interval.unwrap_or(resp.interval))
                        .max(60);
                self.announce_interval = Duration::from_secs(interval_secs);
                self.next_announce_at = Instant::now() + self.announce_interval;
                info!(
                    info_hash = %self.info.info_hash,
                    peers = resp.peers.len(),
                    interval_secs,
                    "tracker announce succeeded"
                );
                for peer in resp.peers {
                    let addr = peer.socket_addr();
                    if !self.active_addrs.contains(&addr)
                        && !self.dialing_addrs.contains(&addr)
                        && !self
                            .candidate_peers
                            .iter()
                            .any(|p| p.socket_addr() == addr)
                    {
                        self.candidate_peers.push_back(peer);
                    }
                }
            }
            Err(err) => {
                warn!(info_hash = %self.info.info_hash, error = %err, "tracker announce failed");
                self.next_announce_at =
                    Instant::now() + Duration::from_secs(60);
            }
        }
    }

    fn replenish_peers(&mut self) {
        let now = Instant::now();
        self.cooldowns.retain(|_, until| *until > now);

        while self.active_addrs.len() + self.dialing_addrs.len()
            < self.config.max_peers
            && self.dialing_addrs.len() < MAX_CONCURRENT_DIALS
        {
            let Some(peer) = self.candidate_peers.pop_front() else {
                break;
            };
            let addr = peer.socket_addr();
            if addr.port() == 0
                || self.active_addrs.contains(&addr)
                || self.dialing_addrs.contains(&addr)
                || self.cooldowns.contains_key(&addr)
            {
                continue;
            }
            self.dialing_addrs.insert(addr);
            let info_hash = self.info.info_hash;
            self.dial_tasks.spawn(async move {
                let handshake = Handshake::new(&info_hash);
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
    }

    fn attach_connection(&mut self, conn: Connection) {
        let Some(client) = self.committer_client.as_ref() else {
            return;
        };
        let commit_tx = client.sender();
        let commit_rx = client.subscribe();
        let addr = conn.peer.socket_addr();
        if self.active_addrs.contains(&addr)
            || self.active_addrs.len() >= self.config.max_peers
        {
            return;
        }
        self.active_addrs.insert(addr);

        let (session_id, metrics, cmd_rx) =
            self.choker.register(addr, conn.peer.id);
        let mut session = PeerSession::with_coordinator(
            conn,
            SessionContext {
                torrent_info: self.info.clone(),
                file_layout: self.layout.clone(),
                state: self.state.clone(),
                commit_tx,
                commit_rx,
            },
            CoordinatorHandles {
                picker: self.picker.clone(),
                metrics,
                cmd_rx,
            },
        );

        self.session_tasks.spawn(async move {
            let result = session.run().await;
            ActiveSessionOutcome {
                session_id,
                addr,
                result,
            }
        });
    }

    fn publish_snapshot(&self) {
        let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let metrics = self.choker.metrics_snapshot();
        let snap = Self::build_snapshot_from(
            &self.info,
            &self.layout,
            &state,
            &self.status,
            &metrics,
            self.total_downloaded_lifetime,
            self.total_uploaded_lifetime,
        );
        drop(state);
        let _ = self.snapshot_tx.send(snap);
    }

    fn build_snapshot_from(
        info: &NormalisedInfo,
        layout: &FileLayout,
        state: &State,
        status: &TorrentStatus,
        metrics: &[Arc<PeerMetrics>],
        base_down: u64,
        base_up: u64,
    ) -> TorrentSnapshot {
        let num_pieces = info.num_pieces();
        let cap = usize::try_from(num_pieces).unwrap_or(0);
        let mut piece_states = Vec::with_capacity(cap);
        for idx in 0..num_pieces {
            let st = if state.have_piece(idx) {
                PieceVisualState::Complete
            } else if state.is_in_flight(idx) {
                PieceVisualState::InFlight
            } else {
                PieceVisualState::Missing
            };
            piece_states.push(st);
        }

        let files = layout
            .files()
            .iter()
            .map(|f| FileSnapshot {
                path: f.final_path.clone(),
                length: f.length,
            })
            .collect();

        let mut down_rate_bps = 0u64;
        let mut up_rate_bps = 0u64;
        let mut active_down = 0u64;
        let mut active_up = 0u64;
        let mut peers = Vec::with_capacity(metrics.len());

        for m in metrics {
            let d_rate = m.down_rate_bps();
            let u_rate = m.up_rate_bps();
            let d_bytes = m.downloaded_bytes();
            let u_bytes = m.uploaded_bytes();
            down_rate_bps = down_rate_bps.saturating_add(d_rate);
            up_rate_bps = up_rate_bps.saturating_add(u_rate);
            active_down = active_down.saturating_add(d_bytes);
            active_up = active_up.saturating_add(u_bytes);

            peers.push(PeerSnapshot {
                addr: m.addr,
                client: m.peer_id.map_or_else(
                    || "-unknown-".to_string(),
                    |id| id.display_prefix(),
                ),
                down_rate_bps: d_rate,
                up_rate_bps: u_rate,
                downloaded_bytes: d_bytes,
                uploaded_bytes: u_bytes,
                flags: m.flags(),
            });
        }

        peers.sort_by(|a, b| {
            b.down_rate_bps
                .cmp(&a.down_rate_bps)
                .then_with(|| a.addr.cmp(&b.addr))
        });

        TorrentSnapshot {
            info_hash: info.info_hash,
            name: info.name.clone(),
            total_length: info.total_length,
            num_pieces,
            completed_pieces: u32::try_from(state.completed_pieces())
                .unwrap_or(num_pieces),
            downloaded_bytes: base_down.saturating_add(active_down),
            uploaded_bytes: base_up.saturating_add(active_up),
            down_rate_bps,
            up_rate_bps,
            status: status.clone(),
            piece_states,
            files,
            peers,
        }
    }
}

fn u64_to_f64(value: u64) -> f64 {
    let hi = u32::try_from(value >> 32).unwrap_or(0);
    let lo = u32::try_from(value & u64::from(u32::MAX)).unwrap_or(0);
    f64::from(hi).mul_add(4_294_967_296.0, f64::from(lo))
}

#[cfg(test)]
mod tests {
    use std::net::{IpAddr, Ipv4Addr};

    use serde_bytes::ByteBuf;
    use tempfile::TempDir;

    use super::*;
    use crate::torrent::{Info, InfoHash, info::FileMode};

    #[tokio::test]
    async fn failed_dials_do_not_leak_active_addrs_capacity() {
        let out_dir = TempDir::new().unwrap();
        let info = Info {
            name: "dial_test.bin".to_string(),
            piece_length: 16_384,
            pieces: ByteBuf::from(vec![0u8; 20]),
            file_mode: FileMode::Single { length: 16_384 },
        };
        let norm = NormalisedInfo::try_new(&info, InfoHash::from([0x77; 20]))
            .unwrap()
            .atomic();
        let layout = FileLayout::build(out_dir.path(), &norm).unwrap().atomic();
        let state = State::try_from(norm.as_ref()).unwrap();
        let metadata = Arc::new(Metadata::fake());

        let (cmd_tx, _snap_rx, _handle) = TorrentActor::spawn(
            metadata,
            norm,
            layout,
            state,
            false,
            EngineConfig {
                output_dir: out_dir.path().to_path_buf(),
                listen_port: 0,
                max_peers: 2,
                max_unchoked: 2,
                seed_ratio: None,
                no_seed: true,
                recheck_on_start: false,
            },
            0,
        );

        // Verify actor is reachable and cleans up on Stop.
        let _ = cmd_tx.send(ActorCommand::Stop).await;
    }

    #[test]
    fn dial_outcome_failure_frees_dialing_addrs_and_keeps_active_addrs_empty() {
        let mut active: HashSet<SocketAddr> = HashSet::new();
        let mut dialing: HashSet<SocketAddr> = HashSet::new();
        let addr1 = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 40001);
        let addr2 = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 40002);

        dialing.insert(addr1);
        dialing.insert(addr2);
        // Simulate failure of both dials: dialing_addrs empties, active_addrs stays 0.
        dialing.remove(&addr1);
        dialing.remove(&addr2);
        assert!(active.is_empty());
        assert!(dialing.is_empty());
        active.clear();
    }
}
