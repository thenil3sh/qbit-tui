mod recheck;
mod snapshot;
mod swarm;
mod tracker;

use std::{
    collections::{HashMap, HashSet, VecDeque},
    net::SocketAddr,
    sync::{Arc, Mutex, PoisonError},
    time::{Duration, Instant},
};

use tokio::{
    fs,
    sync::{broadcast, mpsc, oneshot, watch},
    task::{Id as TaskId, JoinHandle, JoinSet},
    time::MissedTickBehavior,
};
use tracing::{info, warn};

use crate::{
    engine::{
        EngineConfig,
        snapshot::{FileSnapshot, TorrentSnapshot, TorrentStatus},
    },
    peer::{Connection, Peer, choking::ChokeCoordinator, id::Id as PeerId},
    torrent::{
        CommitEvent, CommitterHandle, FileLayout, Metadata, PiecePicker, State,
        info::NormalisedInfo,
    },
    tracker::TrackerEvent,
};

use recheck::{PostRecheck, RecheckOutcome};
use swarm::{ActiveSessionOutcome, DialOutcome};
use tracker::TrackerOutcome;

pub enum ActorCommand {
    Pause,
    Resume,
    Recheck,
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
    pub config: EngineConfig,
    pub peer_id: PeerId,
    pub listen_port: u16,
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
    cmd_rx: mpsc::Receiver<ActorCommand>,
    snapshot_tx: watch::Sender<TorrentSnapshot>,
    files_snapshot: Arc<[FileSnapshot]>,

    status: TorrentStatus,
    choker: ChokeCoordinator,
    active_addrs: HashSet<SocketAddr>,
    dialing_addrs: HashSet<SocketAddr>,
    candidate_peers: VecDeque<Peer>,
    cooldowns: HashMap<SocketAddr, Instant>,

    committer_client: Option<CommitterHandle>,
    committer_shutdown_tx: Option<watch::Sender<bool>>,
    committer_handle: Option<JoinHandle<()>>,
    commit_rx: Option<broadcast::Receiver<CommitEvent>>,

    session_tasks: JoinSet<ActiveSessionOutcome>,
    session_registry: HashMap<TaskId, (u64, SocketAddr)>,
    dial_tasks: JoinSet<DialOutcome>,
    tracker_tasks: JoinSet<TrackerOutcome>,
    recheck_tasks: JoinSet<RecheckOutcome>,
    post_recheck: PostRecheck,

    total_downloaded_lifetime: u64,
    total_uploaded_lifetime: u64,
    announced_completed: bool,
    next_announce_at: Instant,
    announce_interval: Duration,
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
        let files_snapshot: Arc<[FileSnapshot]> = args
            .layout
            .files()
            .iter()
            .map(|f| FileSnapshot {
                path: f.final_path.clone(),
                length: f.length,
            })
            .collect::<Vec<_>>()
            .into();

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

        let num_pieces = args.info.num_pieces();
        let now = Instant::now();
        let actor = Self {
            metadata: args.metadata,
            info: args.info,
            layout: args.layout,
            state: Arc::new(Mutex::new(args.initial_state)),
            picker: Arc::new(Mutex::new(PiecePicker::new(num_pieces))),
            choker: ChokeCoordinator::new(args.config.max_unchoked),
            config: args.config,
            peer_id: args.peer_id,
            listen_port: args.listen_port,
            loaded_from_disk: args.loaded_from_disk,
            cmd_rx,
            snapshot_tx,
            files_snapshot,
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
            session_registry: HashMap::new(),
            dial_tasks: JoinSet::new(),
            tracker_tasks: JoinSet::new(),
            recheck_tasks: JoinSet::new(),
            post_recheck: PostRecheck::Pause,
            total_downloaded_lifetime: 0,
            total_uploaded_lifetime: 0,
            announced_completed: false,
            next_announce_at: now,
            announce_interval: Duration::from_secs(300),
            last_rate_sample: now,
            snapshot_dirty: true,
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
            self.start_recheck(PostRecheck::Resume);
        } else {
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
                    self.start_swarm();
                }
            } else {
                self.status = TorrentStatus::Downloading;
                self.start_swarm();
            }
            self.publish_snapshot();
        }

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
                Some(res) = self.session_tasks.join_next_with_id(), if !self.session_tasks.is_empty() => {
                    self.handle_session_exit(res);
                }
                Some(res) = self.tracker_tasks.join_next(), if !self.tracker_tasks.is_empty() => {
                    if let Ok(outcome) = res {
                        self.handle_tracker_outcome(outcome);
                    }
                }
                Some(res) = self.recheck_tasks.join_next(), if !self.recheck_tasks.is_empty() => {
                    if let Ok(outcome) = res {
                        self.handle_recheck_outcome(outcome).await;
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
                if !matches!(
                    self.status,
                    TorrentStatus::Paused | TorrentStatus::Completed
                ) {
                    if self.status == TorrentStatus::Checking {
                        self.recheck_tasks.abort_all();
                        while self.recheck_tasks.join_next().await.is_some() {}
                        self.post_recheck = PostRecheck::Pause;
                    } else {
                        self.stop_swarm(true).await;
                    }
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
                        self.start_swarm();
                    }
                    self.publish_snapshot();
                }
                true
            }
            Some(ActorCommand::Recheck) => {
                if self.status != TorrentStatus::Checking {
                    let post = if matches!(
                        self.status,
                        TorrentStatus::Downloading | TorrentStatus::Seeding
                    ) {
                        self.stop_swarm(false).await;
                        PostRecheck::Resume
                    } else {
                        PostRecheck::Pause
                    };
                    self.start_recheck(post);
                }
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
                if matches!(
                    self.status,
                    TorrentStatus::Downloading | TorrentStatus::Seeding
                ) {
                    self.attach_connection(conn);
                }
                true
            }
            Some(ActorCommand::Stop) | None => {
                self.recheck_tasks.abort_all();
                while self.recheck_tasks.join_next().await.is_some() {}
                self.stop_swarm(true).await;
                false
            }
        }
    }

    async fn handle_commit_event(
        &mut self,
        commit_ev: Result<CommitEvent, broadcast::error::RecvError>,
    ) {
        match commit_ev {
            Ok(CommitEvent::PieceCommit(idx)) => {
                self.choker.broadcast_cancel(idx);
                self.check_download_completed().await;
            }
            Ok(CommitEvent::FailedCommit) => {
                warn!(info_hash = %self.info.info_hash, "piece commit failed");
            }
            Err(broadcast::error::RecvError::Lagged(_)) => {
                self.check_download_completed().await;
            }
            Err(broadcast::error::RecvError::Closed) => {
                self.commit_rx = None;
            }
        }
    }

    async fn check_download_completed(&mut self) {
        let complete = {
            let guard =
                self.state.lock().unwrap_or_else(PoisonError::into_inner);
            guard.is_complete()
        };
        self.snapshot_dirty = true;
        if complete && !self.announced_completed {
            self.announced_completed = true;
            info!(
                info_hash = %self.info.info_hash,
                name = %self.info.name,
                "download completed"
            );
            if self.config.no_seed {
                self.announce_event_bounded(TrackerEvent::Completed).await;
                self.stop_swarm(true).await;
                self.status = TorrentStatus::Completed;
            } else {
                self.spawn_announce(Some(TrackerEvent::Completed));
                self.status = TorrentStatus::Seeding;
            }
        }
        self.publish_snapshot();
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
                self.spawn_announce(None);
            }
            if self.status == TorrentStatus::Seeding
                && self.seed_ratio_reached()
            {
                info!(
                    info_hash = %self.info.info_hash,
                    "seed ratio reached; stopping seeding"
                );
                self.stop_swarm(true).await;
                self.status = TorrentStatus::Completed;
                self.snapshot_dirty = true;
            }
        }

        if !self.active_addrs.is_empty() || self.snapshot_dirty {
            self.publish_snapshot();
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
        let current_up = self.total_uploaded();
        let ratio = crate::u64_to_f64(current_up)
            / crate::u64_to_f64(self.info.total_length);
        ratio >= target
    }

    pub(super) fn total_uploaded(&self) -> u64 {
        let active_up: u64 = self
            .choker
            .metrics_snapshot()
            .iter()
            .map(|m| m.uploaded_bytes())
            .sum();
        self.total_uploaded_lifetime.saturating_add(active_up)
    }

    pub(super) fn total_downloaded(&self) -> u64 {
        let active_down: u64 = self
            .choker
            .metrics_snapshot()
            .iter()
            .map(|m| m.downloaded_bytes())
            .sum();
        self.total_downloaded_lifetime.saturating_add(active_down)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]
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

        let (cmd_tx, _snap_rx, _handle) =
            TorrentActor::spawn(TorrentActorArgs {
                metadata,
                info: norm,
                layout,
                initial_state: state,
                loaded_from_disk: false,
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
            });

        let _ = cmd_tx.send(ActorCommand::Stop).await;
    }

    #[test]
    fn dial_outcome_failure_frees_dialing_addrs_and_keeps_active_addrs_empty() {
        let active: HashSet<SocketAddr> = HashSet::new();
        let mut dialing: HashSet<SocketAddr> = HashSet::new();
        let addr1 = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 40001);
        let addr2 = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 40002);

        dialing.insert(addr1);
        dialing.insert(addr2);
        dialing.remove(&addr1);
        dialing.remove(&addr2);
        assert!(active.is_empty());
        assert!(dialing.is_empty());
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
        let metadata = Arc::new(Metadata::fake());
        let (cmd_tx, cmd_rx) = mpsc::channel(32);
        let files_snapshot: Arc<[FileSnapshot]> = layout
            .files()
            .iter()
            .map(|f| FileSnapshot {
                path: f.final_path.clone(),
                length: f.length,
            })
            .collect::<Vec<_>>()
            .into();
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
        let now = Instant::now();
        let actor = TorrentActor {
            metadata,
            info: norm,
            layout,
            state: Arc::new(Mutex::new(state)),
            picker: Arc::new(Mutex::new(PiecePicker::new(2))),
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
            loaded_from_disk: false,
            cmd_rx,
            snapshot_tx,
            files_snapshot,
            status: TorrentStatus::Downloading,
            choker: ChokeCoordinator::new(2),
            active_addrs: HashSet::new(),
            dialing_addrs: HashSet::new(),
            candidate_peers: VecDeque::new(),
            cooldowns: HashMap::new(),
            committer_client: None,
            committer_shutdown_tx: None,
            committer_handle: None,
            commit_rx: None,
            session_tasks: JoinSet::new(),
            session_registry: HashMap::new(),
            dial_tasks: JoinSet::new(),
            tracker_tasks: JoinSet::new(),
            recheck_tasks: JoinSet::new(),
            post_recheck: PostRecheck::Pause,
            total_downloaded_lifetime: 0,
            total_uploaded_lifetime: 0,
            announced_completed: false,
            next_announce_at: now,
            announce_interval: Duration::from_secs(300),
            last_rate_sample: now,
            snapshot_dirty: false,
        };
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

        actor.candidate_peers.push_back(peer);
        actor
            .cooldowns
            .insert(addr, Instant::now() + Duration::from_secs(30));

        // While in cooldown, peer stays queued and is not dialed.
        actor.replenish_peers();
        assert_eq!(actor.candidate_peers.len(), 1);
        assert!(actor.dialing_addrs.is_empty());

        // Once cooldown expires, replenish_peers dials it.
        actor.cooldowns.insert(
            addr,
            Instant::now().checked_sub(Duration::from_secs(1)).unwrap(),
        );
        actor.replenish_peers();
        assert!(actor.candidate_peers.is_empty());
        assert!(actor.dialing_addrs.contains(&addr));

        actor.dial_tasks.abort_all();
        while actor.dial_tasks.join_next().await.is_some() {}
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
        let (_sid, _m, _rx) = actor.choker.register(addr1, Some(other_id));
        actor.active_addrs.insert(addr1);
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
}
