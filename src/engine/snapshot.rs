use std::{net::SocketAddr, path::PathBuf};

use crate::torrent::InfoHash;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TorrentStatus {
    Checking,
    Downloading,
    Seeding,
    Paused,
    Completed,
    Error(String),
}

impl TorrentStatus {
    #[must_use]
    pub const fn label(&self) -> &'static str {
        match self {
            Self::Checking => "Checking",
            Self::Downloading => "Downloading",
            Self::Seeding => "Seeding",
            Self::Paused => "Paused",
            Self::Completed => "Completed",
            Self::Error(_) => "Error",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PieceVisualState {
    Missing,
    InFlight,
    Complete,
}

#[derive(Debug, Clone)]
pub struct FileSnapshot {
    pub path: PathBuf,
    pub length: u64,
}

#[derive(Debug, Clone)]
#[allow(clippy::struct_excessive_bools)]
pub struct PeerSnapshot {
    pub addr: SocketAddr,
    pub client: String,
    pub down_rate_bps: u64,
    pub up_rate_bps: u64,
    pub downloaded_bytes: u64,
    pub uploaded_bytes: u64,
    pub is_choking: bool,
    pub is_interested: bool,
    pub am_choking: bool,
    pub am_interested: bool,
}

#[derive(Debug, Clone)]
pub struct TorrentSnapshot {
    pub info_hash: InfoHash,
    pub name: String,
    pub total_length: u64,
    pub num_pieces: u32,
    pub completed_pieces: u32,
    pub downloaded_bytes: u64,
    pub uploaded_bytes: u64,
    pub down_rate_bps: u64,
    pub up_rate_bps: u64,
    pub status: TorrentStatus,
    pub piece_states: Vec<PieceVisualState>,
    pub files: Vec<FileSnapshot>,
    pub peers: Vec<PeerSnapshot>,
}

impl TorrentSnapshot {
    #[must_use]
    pub fn progress_ratio(&self) -> f64 {
        if self.num_pieces == 0 {
            return 0.0;
        }
        (f64::from(self.completed_pieces) / f64::from(self.num_pieces))
            .clamp(0.0, 1.0)
    }

    #[must_use]
    pub fn eta_seconds(&self) -> Option<u64> {
        if self.status != TorrentStatus::Downloading || self.down_rate_bps == 0
        {
            return None;
        }
        let remaining_pieces =
            self.num_pieces.saturating_sub(self.completed_pieces);
        if remaining_pieces == 0 || self.num_pieces == 0 {
            return Some(0);
        }
        let avg_piece_bytes = self.total_length / u64::from(self.num_pieces);
        let remaining_bytes =
            avg_piece_bytes.saturating_mul(u64::from(remaining_pieces));
        Some(remaining_bytes / self.down_rate_bps)
    }
}

#[derive(Debug, Clone, Default)]
pub struct ClientSnapshot {
    pub listen_port: u16,
    pub torrents: Vec<TorrentSnapshot>,
    pub total_down_bps: u64,
    pub total_up_bps: u64,
}
