use std::{
    net::SocketAddr,
    sync::PoisonError,
    time::{Duration, Instant},
};

use tokio::{
    sync::watch,
    task::{Id as TaskId, JoinError},
    time::timeout,
};
use tracing::{debug, warn};

use crate::{
    engine::actor::TorrentActor,
    peer::{
        self, Connection, CoordinatorHandles, Handshake, PeerSession,
        SessionContext, id::Id as PeerId,
    },
    torrent::{Committer, PiecePicker, State},
    tracker::TrackerEvent,
};

const PEER_CONNECT_TIMEOUT: Duration = Duration::from_secs(8);
const PEER_COOLDOWN: Duration = Duration::from_secs(60);
const MAX_CONCURRENT_DIALS: usize = 8;

pub(super) struct ActiveSessionOutcome {
    pub(super) session_id: u64,
    pub(super) addr: SocketAddr,
    pub(super) result: Result<(), peer::SessionError>,
}

pub(super) enum DialOutcome {
    Connected(Connection),
    Failed(SocketAddr),
}

impl TorrentActor {
    pub(super) fn start_swarm(&mut self) {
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

        self.spawn_announce(Some(TrackerEvent::Started));
        self.replenish_peers();
    }

    pub(super) async fn stop_swarm(&mut self, send_stopped: bool) {
        let was_active = self.committer_handle.is_some();

        self.tracker_tasks.abort_all();
        while self.tracker_tasks.join_next().await.is_some() {}

        self.dial_tasks.abort_all();
        while self.dial_tasks.join_next().await.is_some() {}
        self.dialing_addrs.clear();

        self.choker.shutdown_all().await;
        // Wait briefly for peer loops to exit gracefully before aborting remaining sockets.
        let _ = timeout(Duration::from_secs(2), async {
            while let Some(res) = self.session_tasks.join_next_with_id().await {
                self.handle_session_exit(res);
            }
        })
        .await;

        self.session_tasks.abort_all();
        while let Some(res) = self.session_tasks.join_next_with_id().await {
            self.handle_session_exit(res);
        }
        self.session_registry.clear();
        self.active_addrs.clear();

        {
            let mut picker =
                self.picker.lock().unwrap_or_else(PoisonError::into_inner);
            *picker = PiecePicker::new(self.info.num_pieces());
        }

        if let Some(tx) = self.committer_shutdown_tx.take() {
            let _ = tx.send(true);
        }
        self.committer_client = None;
        self.commit_rx = None;
        if let Some(handle) = self.committer_handle.take() {
            let _ = handle.await;
        }

        let state_bytes = {
            let mut state =
                self.state.lock().unwrap_or_else(PoisonError::into_inner);
            state.clear_in_flight();
            state.clear_pending_commits();
            let res = was_active.then(|| state.to_bytes());
            drop(state);
            res
        };
        if let Some(bytes_res) = state_bytes {
            match bytes_res {
                Ok(bytes) => {
                    if let Err(err) =
                        State::save_bytes(&self.info.info_hash, &bytes).await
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

        if was_active && send_stopped {
            self.announce_event_bounded(TrackerEvent::Stopped).await;
        }
    }

    pub(super) fn handle_dial_outcome(&mut self, outcome: DialOutcome) {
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

    pub(super) fn handle_session_exit(
        &mut self,
        res: Result<(TaskId, ActiveSessionOutcome), JoinError>,
    ) {
        match res {
            Ok((task_id, outcome)) => {
                self.session_registry.remove(&task_id);
                self.unregister_session(outcome.session_id, outcome.addr);
                self.cooldowns.insert(
                    outcome.addr,
                    Instant::now() + Duration::from_secs(15),
                );
                if let Err(err) = outcome.result {
                    debug!(peer = %outcome.addr, error = %err, "peer session ended");
                }
            }
            Err(join_err) => {
                if let Some((session_id, addr)) =
                    self.session_registry.remove(&join_err.id())
                {
                    self.unregister_session(session_id, addr);
                }
            }
        }
        self.snapshot_dirty = true;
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

    pub(super) fn replenish_peers(&mut self) {
        let now = Instant::now();
        self.cooldowns.retain(|_, until| *until > now);

        let mut remaining = self.candidate_peers.len();
        while remaining > 0
            && self.active_addrs.len() + self.dialing_addrs.len()
                < self.config.max_peers
            && self.dialing_addrs.len() < MAX_CONCURRENT_DIALS
        {
            remaining -= 1;
            let Some(peer) = self.candidate_peers.pop_front() else {
                break;
            };
            let addr = peer.socket_addr();
            if addr.port() == 0
                || self.active_addrs.contains(&addr)
                || self.dialing_addrs.contains(&addr)
            {
                continue;
            }
            if self.cooldowns.contains_key(&addr) {
                self.candidate_peers.push_back(peer);
                continue;
            }

            self.dialing_addrs.insert(addr);
            let info_hash = self.info.info_hash;
            let peer_id = self.peer_id;
            self.dial_tasks.spawn(async move {
                let handshake = Handshake::with_peer_id(&info_hash, peer_id);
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

    pub(super) fn can_accept_inbound(
        &self,
        addr: SocketAddr,
        peer_id: Option<PeerId>,
    ) -> bool {
        if !matches!(
            self.status,
            crate::engine::snapshot::TorrentStatus::Downloading
                | crate::engine::snapshot::TorrentStatus::Seeding
        ) {
            return false;
        }
        if self.active_addrs.len() + self.dialing_addrs.len()
            >= self.config.max_peers
        {
            return false;
        }
        if self.active_addrs.contains(&addr) {
            return false;
        }
        if let Some(pid) = peer_id {
            if pid == self.peer_id {
                return false;
            }
            if self
                .choker
                .metrics_snapshot()
                .iter()
                .any(|m| m.peer_id == Some(pid))
            {
                return false;
            }
        }
        true
    }

    pub(super) fn attach_connection(&mut self, conn: Connection) {
        let Some(client) = self.committer_client.as_ref() else {
            return;
        };
        let commit_tx = client.sender();
        let commit_rx = client.subscribe();

        let addr = conn.peer.socket_addr();
        if !self.can_accept_inbound(addr, conn.peer.id) {
            return;
        }
        self.active_addrs.insert(addr);
        self.snapshot_dirty = true;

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

        let abort_handle = self.session_tasks.spawn(async move {
            let result = session.run().await;
            ActiveSessionOutcome {
                session_id,
                addr,
                result,
            }
        });
        self.session_registry
            .insert(abort_handle.id(), (session_id, addr));
    }
}
