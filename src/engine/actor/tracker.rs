use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use tokio::task::JoinSet;
use tracing::{info, warn};

use crate::{
    peer::Peer,
    torrent::{InfoHash, Metadata},
    tracker::{self, AnnounceParams, Response},
};

pub(super) type TrackerOutcome = tracker::Result<Response>;

const DEFAULT_ANNOUNCE_INTERVAL: Duration = Duration::from_secs(300);
const MIN_ANNOUNCE_INTERVAL_SECS: u64 = 60;

/// Owns periodic and event-driven tracker announce tasks and backoff intervals.
pub(super) struct TrackerScheduler {
    tasks: JoinSet<TrackerOutcome>,
    next_announce_at: Instant,
    announce_interval: Duration,
}

impl TrackerScheduler {
    pub(super) fn new(now: Instant) -> Self {
        Self {
            tasks: JoinSet::new(),
            next_announce_at: now,
            announce_interval: DEFAULT_ANNOUNCE_INTERVAL,
        }
    }

    pub(super) fn is_due(&self, now: Instant) -> bool {
        now >= self.next_announce_at
    }

    pub(super) fn spawn_announce(
        &mut self,
        metadata: &Arc<Metadata>,
        params: AnnounceParams,
        is_event: bool,
    ) {
        if metadata.tracker_urls().is_empty() {
            self.next_announce_at = Instant::now() + DEFAULT_ANNOUNCE_INTERVAL;
            return;
        }
        if !self.tasks.is_empty() && !is_event {
            return;
        }

        let metadata = metadata.clone();
        self.next_announce_at = Instant::now() + self.announce_interval;
        self.tasks
            .spawn(async move { tracker::announce(&metadata, &params).await });
    }

    pub(super) async fn next_outcome(&mut self) -> TrackerOutcome {
        while let Some(res) = self.tasks.join_next().await {
            if let Ok(outcome) = res {
                return outcome;
            }
        }
        std::future::pending().await
    }

    pub(super) fn handle_outcome(
        &mut self,
        outcome: TrackerOutcome,
        info_hash: InfoHash,
    ) -> Option<Vec<Peer>> {
        match outcome {
            Ok(resp) => {
                let interval_secs =
                    u64::from(resp.min_interval.unwrap_or(resp.interval))
                        .max(MIN_ANNOUNCE_INTERVAL_SECS);
                self.announce_interval = Duration::from_secs(interval_secs);
                self.next_announce_at = Instant::now() + self.announce_interval;
                info!(
                    %info_hash,
                    peers = resp.peers.len(),
                    interval_secs,
                    "tracker announce succeeded"
                );
                Some(resp.peers)
            }
            Err(err) => {
                warn!(%info_hash, error = %err, "tracker announce failed");
                self.next_announce_at = Instant::now()
                    + Duration::from_secs(MIN_ANNOUNCE_INTERVAL_SECS);
                None
            }
        }
    }

    pub(super) async fn abort_all(&mut self) {
        self.tasks.abort_all();
        while self.tasks.join_next().await.is_some() {}
    }
}
