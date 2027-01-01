mod pool;
mod recheck;
mod snapshot;
mod swarm;
mod tracker;

use std::{
    net::SocketAddr,
    path::PathBuf,
    sync::{Arc, Mutex, PoisonError},
    time::{Duration, Instant},
};

use tokio::{
    sync::{broadcast, mpsc, oneshot, watch},
    task::{JoinHandle, JoinSet},
    time::{MissedTickBehavior, timeout},
};
use tracing::{info, warn};

use crate::{
    engine::{
        EngineConfig,
        event::{EngineEvent, HydrationFile, TorrentHydration},
        snapshot::{FileSnapshot, TorrentSnapshot, TorrentStatus},
    },
    peer::{Connection, id::Id as PeerId},
    torrent::{
        CommitEvent, FileLayout, Metadata, PiecePicker, State,
        info::NormalisedInfo, storage::any_file_exists,
    },
    tracker::{self as tracker_client, AnnounceParams, TrackerEvent},
};

use recheck::{PostRecheck, RecheckOutcome};
use swarm::{Swarm, SwarmEvent, SwarmSessionContext};
use tracker::TrackerScheduler;

const EVENT_ANNOUNCE_TIMEOUT: Duration = Duration::from_secs(3);

pub enum ActorCommand {
    Pause,
    Resume,
    Recheck,
    Hydrate {
        reply: oneshot::Sender<TorrentHydration>,
    },
    CanAcceptInbound {
        addr: SocketAddr,
        peer_id: Option<PeerId>,
        reply: oneshot::Sender<bool>,
    },
    InboundPeer(Connection),
    Stop,
}

/// Parameters required to spawn a [`TorrentActor`].
pub struct TorrentActorArgs {
    pub metadata: Arc<Metadata>,
    pub info: Arc<NormalisedInfo>,
    pub layout: Arc<FileLayout>,
    pub initial_state: State,
    pub loaded_from_disk: bool,
    pub state_dir: Option<PathBuf>,
    pub config: EngineConfig,
    pub peer_id: PeerId,
    pub listen_port: u16,
    pub event_tx: broadcast::Sender<EngineEvent>,
}

pub struct TorrentActor {
    metadata: Arc<Metadata>,
    info: Arc<NormalisedInfo>,
    layout: Arc<FileLayout>,
    state: Arc<Mutex<State>>,
    picker: Arc<Mutex<PiecePicker>>,
    config: EngineConfig,
    peer_id: PeerId,
    listen_port: u16,
    loaded_from_disk: bool,
    state_dir: Option<PathBuf>,
    cmd_rx: mpsc::Receiver<ActorCommand>,
    snapshot_tx: watch::Sender<TorrentSnapshot>,
    event_tx: broadcast::Sender<EngineEvent>,
    files_snapshot: Arc<[FileSnapshot]>,
    hydration_files: Arc<[HydrationFile]>,

    status: TorrentStatus,
    swarm: Swarm,
    tracker: TrackerScheduler,
    recheck_tasks: JoinSet<RecheckOutcome>,
    post_recheck: PostRecheck,

    announced_completed: bool,
    last_rate_sample: Instant,
    snapshot_dirty: bool,
}

impl TorrentActor {
    pub fn spawn(
        args: TorrentActorArgs,
    ) -> (
        mpsc::Sender<ActorCommand>,
        watch::Receiver<TorrentSnapshot>,
        JoinHandle<()>,
    ) {
        let (cmd_tx, cmd_rx) = mpsc::channel(32);
        let files_snapshot = build_files_snapshot(&args.layout);
        let hydration_files = build_hydration_files(&args.layout);
        let initial_snap = Self::build_snapshot_from(
            &args.info,
            files_snapshot.clone(),
            &args.initial_state,
            &TorrentStatus::Checking,
            &[],
            0,
            0,
        );
        let (snapshot_tx, snapshot_rx) = watch::channel(initial_snap);
        let actor = Self::new(
            args,
            cmd_rx,
            snapshot_tx,
            files_snapshot,
            hydration_files,
        );
        let handle = tokio::spawn(actor.run());
        (cmd_tx, snapshot_rx, handle)
    }

    fn new(
        args: TorrentActorArgs,
        cmd_rx: mpsc::Receiver<ActorCommand>,
        snapshot_tx: watch::Sender<TorrentSnapshot>,
        files_snapshot: Arc<[FileSnapshot]>,
        hydration_files: Arc<[HydrationFile]>,
    ) -> Self {
        let num_pieces = args.info.num_pieces();
        let now = Instant::now();
        Self {
            metadata: args.metadata,
            info: args.info,
            layout: args.layout,
            state: Arc::new(Mutex::new(args.initial_state)),
            picker: Arc::new(Mutex::new(PiecePicker::new(num_pieces))),
            swarm: Swarm::new(args.config.max_unchoked),
            tracker: TrackerScheduler::new(now),
            config: args.config,
            peer_id: args.peer_id,
            listen_port: args.listen_port,
            loaded_from_disk: args.loaded_from_disk,
            state_dir: args.state_dir,
            cmd_rx,
            snapshot_tx,
            event_tx: args.event_tx,
            files_snapshot,
            hydration_files,
            status: TorrentStatus::Checking,
            recheck_tasks: JoinSet::new(),
            post_recheck: PostRecheck::Pause,
            announced_completed: false,
            last_rate_sample: now,
            snapshot_dirty: true,
        }
    }

    const fn is_active(&self) -> bool {
        matches!(
            self.status,
            TorrentStatus::Downloading | TorrentStatus::Seeding
        )
    }

    pub(super) fn set_status(&mut self, next: TorrentStatus) {
        if self.status != next {
            self.status = next.clone();
            if self.event_tx.receiver_count() > 0 {
                let _ = self.event_tx.send(EngineEvent::TorrentStatusChanged {
                    info_hash: self.info.info_hash,
                    status: next,
                });
            }
        }
    }

    pub(super) fn emit_state_synced(&self) {
        if self.event_tx.receiver_count() == 0 {
            return;
        }
        let (completed, in_flight_pieces, completed_pieces) = {
            let state =
                self.state.lock().unwrap_or_else(PoisonError::into_inner);
            let completed = state.bitfield().clone();
            let in_flight = state.active_in_flight_pieces();
            let done = u32::try_from(state.completed_pieces())
                .unwrap_or_else(|_| self.info.num_pieces());
            drop(state);
            (completed, in_flight, done)
        };
        let _ = self.event_tx.send(EngineEvent::TorrentStateSynced {
            info_hash: self.info.info_hash,
            completed,
            in_flight_pieces,
            completed_pieces,
            status: self.status.clone(),
        });
    }

    pub(super) fn activate_from_state(&mut self) {
        let is_complete = self
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_complete();
        if is_complete {
            self.announced_completed = true;
            if self.config.no_seed {
                self.set_status(TorrentStatus::Completed);
            } else {
                self.set_status(TorrentStatus::Seeding);
                self.start_swarm();
            }
        } else {
            self.set_status(TorrentStatus::Downloading);
            self.start_swarm();
        }
    }

    async fn run(mut self) {
        self.initialize_startup().await;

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
                swarm_ev = self.swarm.next_event() => {
                    self.handle_swarm_event(swarm_ev).await;
                }
                outcome = self.tracker.next_outcome() => {
                    self.on_tracker_outcome(outcome);
                }
                Some(res) = self.recheck_tasks.join_next(), if !self.recheck_tasks.is_empty() => {
                    if let Ok(outcome) = res {
                        self.handle_recheck_outcome(outcome).await;
                    }
                }
                _ = fast_tick.tick() => {
                    self.on_fast_tick().await;
                }
                _ = choke_tick.tick() => {
                    self.on_choke_tick();
                }
            }
        }
    }

    async fn handle_swarm_event(&mut self, event: SwarmEvent) {
        match event {
            SwarmEvent::Dial(outcome) => {
                let ctx = SwarmSessionContext {
                    info: &self.info,
                    layout: &self.layout,
                    state: &self.state,
                    picker: &self.picker,
                    state_dir: self.state_dir.as_ref(),
                    max_peers: self.config.max_peers,
                    own_peer_id: self.peer_id,
                };
                if self.swarm.handle_dial_outcome(outcome, ctx) {
                    self.snapshot_dirty = true;
                }
            }
            SwarmEvent::SessionExit(res) => {
                self.swarm.handle_session_exit(res);
                self.snapshot_dirty = true;
            }
            SwarmEvent::Commit(commit_ev) => {
                self.handle_commit_event(commit_ev).await;
            }
            SwarmEvent::PieceInFlight {
                piece_index,
                active,
            } => {
                if self.event_tx.receiver_count() > 0 {
                    let _ = self.event_tx.send(EngineEvent::PieceInFlight {
                        info_hash: self.info.info_hash,
                        piece_index,
                        active,
                    });
                }
            }
        }
    }

    async fn initialize_startup(&mut self) {
        let any_on_disk = any_file_exists(&self.layout).await;
        if self.config.recheck_on_start
            || (!self.loaded_from_disk && any_on_disk)
        {
            self.start_recheck(PostRecheck::Resume);
        } else {
            self.activate_from_state();
            self.publish_snapshot();
        }
    }

    async fn handle_command(&mut self, cmd: Option<ActorCommand>) -> bool {
        match cmd {
            Some(ActorCommand::Pause) => {
                self.pause().await;
                true
            }
            Some(ActorCommand::Resume) => {
                self.resume();
                true
            }
            Some(ActorCommand::Recheck) => {
                self.recheck().await;
                true
            }
            Some(ActorCommand::Hydrate { reply }) => {
                let _ = reply.send(self.build_hydration());
                true
            }
            Some(ActorCommand::CanAcceptInbound {
                addr,
                peer_id,
                reply,
            }) => {
                let accept = self.can_accept_inbound(addr, peer_id);
                let _ = reply.send(accept);
                true
            }
            Some(ActorCommand::InboundPeer(conn)) => {
                if self.is_active() {
                    let ctx = SwarmSessionContext {
                        info: &self.info,
                        layout: &self.layout,
                        state: &self.state,
                        picker: &self.picker,
                        state_dir: self.state_dir.as_ref(),
                        max_peers: self.config.max_peers,
                        own_peer_id: self.peer_id,
                    };
                    if self.swarm.attach_inbound(conn, ctx) {
                        self.snapshot_dirty = true;
                    }
                }
                true
            }
            Some(ActorCommand::Stop) | None => {
                self.abort_recheck().await;
                self.stop_swarm(true).await;
                false
            }
        }
    }

    async fn pause(&mut self) {
        if matches!(
            self.status,
            TorrentStatus::Paused | TorrentStatus::Completed
        ) {
            return;
        }
        if self.status == TorrentStatus::Checking {
            self.abort_recheck().await;
            self.post_recheck = PostRecheck::Pause;
        } else {
            self.stop_swarm(true).await;
        }
        self.set_status(TorrentStatus::Paused);
        self.publish_snapshot();
        self.emit_state_synced();
    }

    fn resume(&mut self) {
        if !matches!(
            self.status,
            TorrentStatus::Paused | TorrentStatus::Error(_)
        ) {
            return;
        }
        self.activate_from_state();
        self.publish_snapshot();
    }

    async fn recheck(&mut self) {
        if self.status == TorrentStatus::Checking {
            return;
        }
        let post = if self.is_active() {
            self.stop_swarm(false).await;
            PostRecheck::Resume
        } else {
            PostRecheck::Pause
        };
        self.start_recheck(post);
    }

    fn start_swarm(&mut self) {
        let ctx = SwarmSessionContext {
            info: &self.info,
            layout: &self.layout,
            state: &self.state,
            picker: &self.picker,
            state_dir: self.state_dir.as_ref(),
            max_peers: self.config.max_peers,
            own_peer_id: self.peer_id,
        };
        self.swarm.start(ctx);
        let params = self.build_announce_params(Some(TrackerEvent::Started));
        self.tracker.spawn_announce(&self.metadata, params, true);
    }

    pub(super) async fn stop_swarm(&mut self, send_stopped: bool) {
        self.tracker.abort_all().await;
        let was_active = self.swarm.stop().await;
        self.reset_picker();
        self.clear_and_save_state(was_active).await;

        if was_active && send_stopped {
            self.announce_event_bounded(TrackerEvent::Stopped).await;
        }
    }

    fn reset_picker(&self) {
        let mut picker =
            self.picker.lock().unwrap_or_else(PoisonError::into_inner);
        *picker = PiecePicker::new(self.info.num_pieces());
    }

    async fn clear_and_save_state(&self, should_save: bool) {
        let state_bytes = {
            let mut state =
                self.state.lock().unwrap_or_else(PoisonError::into_inner);
            state.clear_in_flight();
            state.clear_pending_commits();
            let res = should_save.then(|| state.to_bytes());
            drop(state);
            res
        };
        let Some(bytes_res) = state_bytes else {
            return;
        };
        match bytes_res {
            Ok(bytes) => {
                if let Err(err) = State::save_bytes_in(
                    self.state_dir.as_deref(),
                    &self.info.info_hash,
                    &bytes,
                )
                .await
                {
                    warn!(
                        info_hash = %self.info.info_hash,
                        error = %err,
                        "failed saving state on stop"
                    );
                }
            }
            Err(err) => {
                warn!(
                    info_hash = %self.info.info_hash,
                    error = %err,
                    "failed serializing state on stop"
                );
            }
        }
    }

    fn on_tracker_outcome(&mut self, outcome: tracker::TrackerOutcome) {
        if let Some(peers) =
            self.tracker.handle_outcome(outcome, self.info.info_hash)
        {
            self.swarm.enqueue_peers(peers);
            self.swarm.replenish_peers(
                self.config.max_peers,
                self.info.info_hash,
                self.peer_id,
            );
        }
    }

    fn can_accept_inbound(
        &self,
        addr: SocketAddr,
        peer_id: Option<PeerId>,
    ) -> bool {
        self.is_active()
            && self.swarm.can_accept_peer(
                addr,
                peer_id,
                self.config.max_peers,
                self.peer_id,
            )
    }

    async fn handle_commit_event(
        &mut self,
        commit_ev: Result<CommitEvent, broadcast::error::RecvError>,
    ) {
        match commit_ev {
            Ok(CommitEvent::PieceCommit(idx)) => {
                self.swarm.broadcast_cancel(idx);
                if self.event_tx.receiver_count() > 0 {
                    let completed_pieces = {
                        let st = self
                            .state
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner);
                        u32::try_from(st.completed_pieces())
                            .unwrap_or_else(|_| self.info.num_pieces())
                    };
                    let _ = self.event_tx.send(EngineEvent::PieceCommitted {
                        info_hash: self.info.info_hash,
                        piece_index: idx,
                        completed_pieces,
                    });
                }
                self.check_download_completed().await;
            }
            Ok(CommitEvent::FailedCommit) => {
                warn!(info_hash = %self.info.info_hash, "piece commit failed");
                self.emit_state_synced();
            }
            Err(broadcast::error::RecvError::Lagged(_)) => {
                self.check_download_completed().await;
                self.emit_state_synced();
            }
            Err(broadcast::error::RecvError::Closed) => {
                self.swarm.clear_commit_rx();
            }
        }
    }

    async fn check_download_completed(&mut self) {
        let complete = {
            let guard =
                self.state.lock().unwrap_or_else(PoisonError::into_inner);
            guard.is_complete() && !guard.is_finalizing()
        };
        self.snapshot_dirty = true;
        if complete && !self.announced_completed {
            self.on_download_completed().await;
        }
        self.publish_snapshot();
    }

    async fn on_download_completed(&mut self) {
        self.announced_completed = true;
        info!(
            info_hash = %self.info.info_hash,
            name = %self.info.name,
            "download completed"
        );
        if self.config.no_seed {
            self.announce_event_bounded(TrackerEvent::Completed).await;
            self.stop_swarm(true).await;
            self.set_status(TorrentStatus::Completed);
        } else {
            let params =
                self.build_announce_params(Some(TrackerEvent::Completed));
            self.tracker.spawn_announce(&self.metadata, params, true);
            self.set_status(TorrentStatus::Seeding);
        }
        self.emit_state_synced();
    }

    async fn on_fast_tick(&mut self) {
        let now = Instant::now();
        let elapsed = now.saturating_duration_since(self.last_rate_sample);
        self.last_rate_sample = now;
        self.swarm.sample_rates(elapsed);

        if self.is_active() {
            self.tick_active_swarm(now).await;
        }

        if self.swarm.has_active_peers() || self.snapshot_dirty {
            self.publish_snapshot();
        }
    }

    async fn tick_active_swarm(&mut self, now: Instant) {
        self.swarm.replenish_peers(
            self.config.max_peers,
            self.info.info_hash,
            self.peer_id,
        );
        self.swarm
            .evaluate_idle_choking(self.status == TorrentStatus::Seeding);

        if self.tracker.is_due(now) {
            let params = self.build_announce_params(None);
            self.tracker.spawn_announce(&self.metadata, params, false);
        }

        if self.status == TorrentStatus::Seeding && self.seed_ratio_reached() {
            info!(
                info_hash = %self.info.info_hash,
                "seed ratio reached; stopping seeding"
            );
            self.stop_swarm(true).await;
            self.set_status(TorrentStatus::Completed);
            self.emit_state_synced();
            self.snapshot_dirty = true;
        }
    }

    fn on_choke_tick(&mut self) {
        if self.is_active() {
            self.swarm
                .evaluate_choking(self.status == TorrentStatus::Seeding, true);
        }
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
        let ratio = crate::u64_to_f64(self.swarm.total_uploaded())
            / crate::u64_to_f64(self.info.total_length);
        ratio >= target
    }

    fn build_announce_params(
        &self,
        event: Option<TrackerEvent>,
    ) -> AnnounceParams {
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

        AnnounceParams {
            info_hash: self.info.info_hash,
            peer_id: self.peer_id,
            port: self.listen_port,
            uploaded: self.swarm.total_uploaded(),
            downloaded: self.swarm.total_downloaded(),
            left,
            event,
            numwant: u32::try_from(self.config.max_peers).unwrap_or(50),
        }
    }

    async fn announce_event_bounded(&self, event: TrackerEvent) {
        if self.metadata.tracker_urls().is_empty() {
            return;
        }
        let params = self.build_announce_params(Some(event));
        let _ = timeout(
            EVENT_ANNOUNCE_TIMEOUT,
            tracker_client::announce(&self.metadata, &params),
        )
        .await;
    }
}

fn build_files_snapshot(layout: &FileLayout) -> Arc<[FileSnapshot]> {
    layout
        .files()
        .iter()
        .map(|f| FileSnapshot {
            path: f.final_path.clone(),
            length: f.length,
        })
        .collect::<Vec<_>>()
        .into()
}

pub(super) fn build_hydration_files(
    layout: &FileLayout,
) -> Arc<[HydrationFile]> {
    layout
        .files()
        .iter()
        .map(|f| HydrationFile {
            path: f.final_path.clone(),
            length: f.length,
            offset: f.offset,
        })
        .collect::<Vec<_>>()
        .into()
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]
mod tests {
    use std::net::{IpAddr, Ipv4Addr};

    use serde_bytes::ByteBuf;
    use tempfile::TempDir;

    use super::*;
    use crate::{
        peer::Peer,
        torrent::{Info, InfoHash, info::FileMode},
    };
    use pool::PeerPool;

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

        let (cmd_tx, _snap_rx, _handle) =
            TorrentActor::spawn(TorrentActorArgs {
                metadata,
                info: norm,
                layout,
                initial_state: state,
                loaded_from_disk: false,
                state_dir: None,
                config: EngineConfig {
                    output_dir: out_dir.path().to_path_buf(),
                    listen_port: 0,
                    max_peers: 2,
                    max_unchoked: 2,
                    seed_ratio: None,
                    no_seed: true,
                    recheck_on_start: false,
                },
                peer_id: PeerId::generate(),
                listen_port: 0,
                event_tx: broadcast::channel(16).0,
            });

        let _ = cmd_tx.send(ActorCommand::Stop).await;
    }

    #[test]
    fn dial_outcome_failure_frees_dialing_addrs_and_keeps_active_addrs_empty() {
        let mut pool = PeerPool::default();
        let addr1 = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 40001);
        let addr2 = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 40002);

        pool.enqueue_unique(vec![
            Peer::new(Ipv4Addr::LOCALHOST, 40001),
            Peer::new(Ipv4Addr::LOCALHOST, 40002),
        ]);
        assert!(pool.pop_dialable(2, 2).is_some());
        assert!(pool.pop_dialable(2, 2).is_some());
        assert!(pool.is_dialing_for_test(&addr1));
        assert!(pool.is_dialing_for_test(&addr2));

        pool.mark_dial_failed(&addr1, Duration::from_secs(60));
        pool.mark_dial_failed(&addr2, Duration::from_secs(60));
        assert!(!pool.has_active_peers());
        assert_eq!(pool.total_slots(), 0);
    }

    fn make_test_actor(
        out_dir: &std::path::Path,
        max_peers: usize,
        no_seed: bool,
    ) -> (
        TorrentActor,
        mpsc::Sender<ActorCommand>,
        watch::Receiver<TorrentSnapshot>,
    ) {
        let info = Info {
            name: "actor_test.bin".to_string(),
            piece_length: 16_384,
            pieces: ByteBuf::from(vec![0u8; 40]),
            file_mode: FileMode::Single { length: 32_768 },
        };
        let norm = NormalisedInfo::try_new(&info, InfoHash::from([0x78; 20]))
            .unwrap()
            .atomic();
        let layout = FileLayout::build(out_dir, &norm).unwrap().atomic();
        let state = State::try_from(norm.as_ref()).unwrap();
        let (cmd_tx, cmd_rx) = mpsc::channel(32);
        let files_snapshot = build_files_snapshot(&layout);
        let snap = TorrentActor::build_snapshot_from(
            &norm,
            files_snapshot.clone(),
            &state,
            &TorrentStatus::Downloading,
            &[],
            0,
            0,
        );
        let (snapshot_tx, snapshot_rx) = watch::channel(snap);
        let mut actor = TorrentActor::new(
            TorrentActorArgs {
                metadata: Arc::new(Metadata::fake()),
                info: norm,
                layout: layout.clone(),
                initial_state: state,
                loaded_from_disk: false,
                state_dir: None,
                config: EngineConfig {
                    output_dir: out_dir.to_path_buf(),
                    listen_port: 0,
                    max_peers,
                    max_unchoked: 2,
                    seed_ratio: None,
                    no_seed,
                    recheck_on_start: false,
                },
                peer_id: PeerId::generate(),
                listen_port: 0,
                event_tx: broadcast::channel(16).0,
            },
            cmd_rx,
            snapshot_tx,
            files_snapshot,
            build_hydration_files(&layout),
        );
        actor.status = TorrentStatus::Downloading;
        actor.snapshot_dirty = false;
        (actor, cmd_tx, snapshot_rx)
    }

    #[tokio::test]
    async fn replenish_peers_defers_cooldown_peer_and_dials_after_expiry() {
        let out_dir = TempDir::new().unwrap();
        let (mut actor, _tx, _rx) = make_test_actor(out_dir.path(), 2, true);
        let listener =
            tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let peer = Peer::new(Ipv4Addr::LOCALHOST, port);
        let addr = peer.socket_addr();

        let info_hash = actor.info.info_hash;
        let own_id = actor.peer_id;
        let max_peers = actor.config.max_peers;

        actor
            .swarm
            .peers_mut_for_test()
            .push_candidate_for_test(peer);
        actor.swarm.peers_mut_for_test().insert_cooldown_for_test(
            addr,
            Instant::now() + Duration::from_secs(30),
        );

        // While in cooldown, peer stays queued and is not dialed.
        actor.swarm.replenish_peers(max_peers, info_hash, own_id);
        assert_eq!(
            actor
                .swarm
                .peers_mut_for_test()
                .candidate_peers_for_test()
                .len(),
            1
        );
        assert!(!actor.swarm.peers_mut_for_test().is_dialing_for_test(&addr));

        // Once cooldown expires, replenish_peers dials it.
        actor.swarm.peers_mut_for_test().insert_cooldown_for_test(
            addr,
            Instant::now().checked_sub(Duration::from_secs(1)).unwrap(),
        );
        actor.swarm.replenish_peers(max_peers, info_hash, own_id);
        assert_eq!(
            actor
                .swarm
                .peers_mut_for_test()
                .candidate_peers_for_test()
                .len(),
            0
        );
        assert!(actor.swarm.peers_mut_for_test().is_dialing_for_test(&addr));

        actor.swarm.abort_dials().await;
    }

    #[test]
    fn can_accept_inbound_rejects_full_capacity_and_duplicate_or_self_peer_id()
    {
        let out_dir = TempDir::new().unwrap();
        let (mut actor, _tx, _rx) = make_test_actor(out_dir.path(), 1, true);
        let own_id = actor.peer_id;
        let other_id = PeerId::generate();
        let third_id = PeerId::generate();
        let addr1 = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 41001);
        let addr2 = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 41002);

        // Self peer_id rejected.
        assert!(!actor.can_accept_inbound(addr1, Some(own_id)));

        // Non-active status rejected.
        actor.status = TorrentStatus::Paused;
        assert!(!actor.can_accept_inbound(addr1, Some(other_id)));
        actor.status = TorrentStatus::Downloading;

        // Register one peer (reaches max_peers=1) and verify both duplicate peer_id & full capacity reject.
        actor.swarm.register_peer_for_test(addr1, Some(other_id));
        assert!(!actor.can_accept_inbound(addr2, Some(other_id)));
        assert!(!actor.can_accept_inbound(addr2, Some(third_id)));

        // Free capacity; duplicate peer_id still rejected while fresh peer_id accepted.
        actor.config.max_peers = 2;
        assert!(!actor.can_accept_inbound(addr2, Some(other_id)));
        assert!(actor.can_accept_inbound(addr2, Some(third_id)));
    }

    #[tokio::test]
    async fn recheck_interrupted_by_pause_aborts_cleanly() {
        let out_dir = TempDir::new().unwrap();
        let (mut actor, _tx, _rx) = make_test_actor(out_dir.path(), 2, true);
        // Add a dummy state reservation to verify Pause stops cleanly without corrupting state.
        actor.state.lock().unwrap().add_in_flight(0);
        actor.start_recheck(PostRecheck::Resume);
        assert_eq!(actor.status, TorrentStatus::Checking);

        let keep_running =
            actor.handle_command(Some(ActorCommand::Pause)).await;
        assert!(keep_running);
        assert_eq!(actor.status, TorrentStatus::Paused);
        assert!(actor.recheck_tasks.is_empty());
    }

    #[tokio::test]
    async fn handle_commit_event_lagged_completes_and_stop_clears_pending() {
        let out_dir = TempDir::new().unwrap();
        let (mut actor, _tx, rx) = make_test_actor(out_dir.path(), 2, true);
        {
            let mut st = actor.state.lock().unwrap();
            st.add_in_flight(0);
            st.mark_pending_commit(1);
        }

        // Simulate stop_swarm clearing orphaned pending_commit & in_flight.
        actor.stop_swarm(false).await;
        {
            let st = actor.state.lock().unwrap();
            assert!(!st.is_in_flight(0));
            assert!(!st.is_pending_commit(1));
            drop(st);
        }

        // Simulate all pieces completed and TorrentActor receiving RecvError::Lagged.
        {
            let mut st = actor.state.lock().unwrap();
            st.mark_piece_complete(0).unwrap();
            st.mark_piece_complete(1).unwrap();
        }
        actor
            .handle_commit_event(Err(broadcast::error::RecvError::Lagged(3)))
            .await;
        assert_eq!(rx.borrow().status, TorrentStatus::Completed);
        assert!(actor.announced_completed);
    }

    #[tokio::test]
    async fn swarm_stop_does_not_penalize_active_outbound_peers_with_cooldown()
    {
        let out_dir = TempDir::new().unwrap();
        let (mut actor, _tx, _rx) = make_test_actor(out_dir.path(), 2, true);

        let listener =
            tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let peer_addr = listener.local_addr().unwrap();
        let _accept_task = tokio::spawn(async move {
            let (_sock, _) = listener.accept().await.unwrap();
            tokio::time::sleep(Duration::from_secs(5)).await;
        });

        let peer = Peer::from_socket_addr(peer_addr);
        let conn = Connection::connect(peer).await.unwrap();

        let ctx = SwarmSessionContext {
            info: &actor.info,
            layout: &actor.layout,
            state: &actor.state,
            picker: &actor.picker,
            state_dir: actor.state_dir.as_ref(),
            max_peers: actor.config.max_peers,
            own_peer_id: actor.peer_id,
        };
        actor.swarm.start(ctx);
        actor.swarm.peers_mut_for_test().enqueue_unique(vec![peer]);
        assert_eq!(
            actor.swarm.peers_mut_for_test().pop_dialable(2, 2),
            Some(peer)
        );
        assert!(
            actor
                .swarm
                .handle_dial_outcome(swarm::DialOutcome::Connected(conn), ctx,)
        );
        assert!(actor.swarm.has_active_peers());

        // Stopping swarm (e.g. Pause) must not insert the peer into cooldowns.
        assert!(actor.swarm.stop().await);
        actor.swarm.peers_mut_for_test().enqueue_unique(vec![peer]);
        assert_eq!(
            actor.swarm.peers_mut_for_test().pop_dialable(2, 2),
            Some(peer)
        );
        actor.swarm.abort_dials().await;
    }
}
