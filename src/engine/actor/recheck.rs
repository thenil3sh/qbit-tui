use std::sync::PoisonError;

use tracing::{info, warn};

use crate::{
    engine::{actor::TorrentActor, snapshot::TorrentStatus},
    peer::Bitfield,
    torrent::{
        self, PiecePicker, State, VerifySummary, storage::finalize_layout,
        verify_pieces_on_disk,
    },
};

pub(super) type RecheckOutcome = torrent::Result<(VerifySummary, Bitfield)>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PostRecheck {
    Pause,
    Resume,
}

impl TorrentActor {
    pub(super) fn start_recheck(&mut self, post_recheck: PostRecheck) {
        self.set_status(TorrentStatus::Checking);
        self.post_recheck = post_recheck;
        self.snapshot_dirty = true;
        self.publish_snapshot();

        let info = self.info.clone();
        let layout = self.layout.clone();
        self.recheck_tasks
            .spawn(async move { verify_pieces_on_disk(&info, &layout).await });
    }

    pub(super) async fn abort_recheck(&mut self) {
        self.recheck_tasks.abort_all();
        while self.recheck_tasks.join_next().await.is_some() {}
    }

    pub(super) async fn handle_recheck_outcome(
        &mut self,
        outcome: RecheckOutcome,
    ) {
        match outcome {
            Ok((summary, bitfield)) => {
                self.apply_verified_bitfield(summary, bitfield).await;
            }
            Err(err) => {
                warn!(
                    info_hash = %self.info.info_hash,
                    error = %err,
                    "disk verification error"
                );
            }
        }

        if self.post_recheck == PostRecheck::Resume {
            self.activate_from_state();
        } else {
            let complete = self
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .is_complete();
            let next_status = if complete && self.config.no_seed {
                TorrentStatus::Completed
            } else {
                TorrentStatus::Paused
            };
            self.set_status(next_status);
        }
        self.post_recheck = PostRecheck::Pause;
        self.snapshot_dirty = true;
        self.publish_snapshot();
        self.emit_state_synced();
    }

    async fn apply_verified_bitfield(
        &mut self,
        summary: VerifySummary,
        bitfield: Bitfield,
    ) {
        let (bytes_res, complete) = {
            let mut guard =
                self.state.lock().unwrap_or_else(PoisonError::into_inner);
            guard.apply_verified_bitfield(bitfield);
            let complete = guard.is_complete();
            let bytes = guard.to_bytes();
            drop(guard);
            (bytes, complete)
        };
        {
            let mut picker =
                self.picker.lock().unwrap_or_else(PoisonError::into_inner);
            *picker = PiecePicker::new(self.info.num_pieces());
        }
        self.announced_completed = complete;

        if let Ok(bytes) = bytes_res {
            let _ = State::save_bytes_in(
                self.state_dir.as_deref(),
                &self.info.info_hash,
                &bytes,
            )
            .await;
        }
        info!(
            info_hash = %self.info.info_hash,
            verified = summary.verified_pieces,
            total = summary.total_pieces,
            "disk verification finished"
        );
        if complete && let Err(err) = finalize_layout(&self.layout).await {
            warn!(
                info_hash = %self.info.info_hash,
                error = %err,
                "failed finalizing verified files"
            );
        }
    }
}
