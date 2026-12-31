use std::sync::{Arc, PoisonError};

use crate::{
    engine::{
        actor::TorrentActor,
        snapshot::{
            FileSnapshot, PeerSnapshot, PieceVisualState, TorrentSnapshot,
            TorrentStatus,
        },
    },
    peer::choking::PeerMetrics,
    torrent::{State, info::NormalisedInfo},
};

impl TorrentActor {
    pub(super) fn publish_snapshot(&mut self) {
        let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let metrics = self.choker.metrics_snapshot();
        let snap = Self::build_snapshot_from(
            &self.info,
            self.files_snapshot.clone(),
            &state,
            &self.status,
            &metrics,
            self.total_downloaded_lifetime,
            self.total_uploaded_lifetime,
        );
        drop(state);
        self.snapshot_dirty = false;
        let _ = self.snapshot_tx.send(snap);
    }

    pub(super) fn build_snapshot_from(
        info: &NormalisedInfo,
        files: Arc<[FileSnapshot]>,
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
