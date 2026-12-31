use std::{
    sync::PoisonError,
    time::{Duration, Instant},
};

use tokio::time::timeout;
use tracing::{info, warn};

use crate::{
    engine::actor::TorrentActor,
    tracker::{self, AnnounceParams, Response, TrackerEvent},
};

const STOPPED_ANNOUNCE_TIMEOUT: Duration = Duration::from_secs(3);

pub(super) type TrackerOutcome = tracker::Result<Response>;

impl TorrentActor {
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
            uploaded: self.total_uploaded(),
            downloaded: self.total_downloaded(),
            left,
            event,
            numwant: u32::try_from(self.config.max_peers).unwrap_or(50),
        }
    }

    pub(super) fn spawn_announce(&mut self, event: Option<TrackerEvent>) {
        if self.metadata.tracker_urls().is_empty() {
            self.next_announce_at = Instant::now() + Duration::from_secs(300);
            return;
        }
        if !self.tracker_tasks.is_empty() && event.is_none() {
            return;
        }

        let metadata = self.metadata.clone();
        let params = self.build_announce_params(event);
        self.next_announce_at = Instant::now() + self.announce_interval;
        self.tracker_tasks
            .spawn(async move { tracker::announce(&metadata, &params).await });
    }

    pub(super) fn handle_tracker_outcome(&mut self, outcome: TrackerOutcome) {
        match outcome {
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
                self.replenish_peers();
            }
            Err(err) => {
                warn!(
                    info_hash = %self.info.info_hash,
                    error = %err,
                    "tracker announce failed"
                );
                self.next_announce_at =
                    Instant::now() + Duration::from_secs(60);
            }
        }
    }

    pub(super) async fn announce_stopped_bounded(&self) {
        if self.metadata.tracker_urls().is_empty() {
            return;
        }
        let params = self.build_announce_params(Some(TrackerEvent::Stopped));
        let _ = timeout(
            STOPPED_ANNOUNCE_TIMEOUT,
            tracker::announce(&self.metadata, &params),
        )
        .await;
    }
}
