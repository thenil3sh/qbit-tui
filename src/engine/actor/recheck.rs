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
        self.status = TorrentStatus::Checking;
        self.post_recheck = post_recheck;
        self.snapshot_dirty = true;
        self.publish_snapshot();

        let info = self.info.clone();
        let layout = self.layout.clone();
        self.recheck_tasks
            .spawn(async move { verify_pieces_on_disk(&info, &layout).await });
    }

    pub(super) async fn handle_recheck_outcome(
        &mut self,
        outcome: RecheckOutcome,
    ) {
        match outcome {
            Ok((summary, bitfield)) => {
                let (bytes_res, complete) = {
                    let mut guard = self
                        .state
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner);
                    guard.apply_verified_bitfield(bitfield);
                    let complete = guard.is_complete();
                    let bytes = guard.to_bytes();
                    drop(guard);
                    (bytes, complete)
                };
                {
                    let mut picker = self
                        .picker
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner);
                    *picker = PiecePicker::new(self.info.num_pieces());
                }
                self.announced_completed = complete;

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
                    warn!(
                        info_hash = %self.info.info_hash,
                        error = %err,
                        "failed finalizing verified files"
                    );
                }
            }
            Err(err) => {
                warn!(
                    info_hash = %self.info.info_hash,
                    error = %err,
                    "disk verification error"
                );
            }
        }

        let complete = self
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_complete();
        if complete && self.config.no_seed {
            self.status = TorrentStatus::Completed;
        } else if self.post_recheck == PostRecheck::Resume {
            self.status = if complete {
                TorrentStatus::Seeding
            } else {
                TorrentStatus::Downloading
            };
            self.start_swarm();
        } else {
            self.status = TorrentStatus::Paused;
        }
        self.post_recheck = PostRecheck::Pause;
        self.snapshot_dirty = true;
        self.publish_snapshot();
    }
}
