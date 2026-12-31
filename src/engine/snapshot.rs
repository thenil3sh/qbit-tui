use std::{net::SocketAddr, path::PathBuf, sync::Arc};

use crate::{peer::PeerWireFlags, torrent::InfoHash};

/// High-level lifecycle status of a managed torrent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TorrentStatus {
    /// Verifying existing pieces on disk against expected SHA-1 hashes.
    Checking,
    /// Actively downloading missing pieces from peers.
    Downloading,
    /// All pieces complete; uploading to interested peers.
    Seeding,
    /// Swarm stopped by user; state preserved on disk.
    Paused,
    /// Download finished (and seeding disabled or ratio reached).
    Completed,
    /// Unrecoverable torrent error description.
    Error(String),
}

impl TorrentStatus {
    /// Returns a short display label for UI and headless output.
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

/// Visual state of a single piece in UI telemetry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PieceVisualState {
    /// Piece has not been downloaded or requested.
    Missing,
    /// Piece is currently reserved in flight.
    InFlight,
    /// Piece has been verified and committed to disk.
    Complete,
}

/// Immutable file metadata entry included in a [`TorrentSnapshot`].
#[derive(Debug, Clone)]
pub struct FileSnapshot {
    /// Final destination path on disk.
    pub path: PathBuf,
    /// File length in bytes.
    pub length: u64,
}

/// Telemetry snapshot for a single connected peer.
#[derive(Debug, Clone)]
pub struct PeerSnapshot {
    /// Remote socket address.
    pub addr: SocketAddr,
    /// Printable peer client prefix (e.g. `-OREKOO-`).
    pub client: String,
    /// Smoothed download throughput in bytes/sec.
    pub down_rate_bps: u64,
    /// Smoothed upload throughput in bytes/sec.
    pub up_rate_bps: u64,
    /// Total bytes downloaded from this peer in the current session.
    pub downloaded_bytes: u64,
    /// Total bytes uploaded to this peer in the current session.
    pub uploaded_bytes: u64,
    /// Bit-packed choking and interest flags.
    pub flags: PeerWireFlags,
}

/// Telemetry snapshot for a single torrent managed by [`Engine`](crate::engine::Engine).
#[derive(Debug, Clone)]
pub struct TorrentSnapshot {
    /// 20-byte SHA-1 info-hash.
    pub info_hash: InfoHash,
    /// Display name from the torrent `info` dictionary.
    pub name: String,
    /// Total payload size in bytes.
    pub total_length: u64,
    /// Total number of pieces.
    pub num_pieces: u32,
    /// Number of verified/completed pieces.
    pub completed_pieces: u32,
    /// Cumulative downloaded bytes across sessions.
    pub downloaded_bytes: u64,
    /// Cumulative uploaded bytes across sessions.
    pub uploaded_bytes: u64,
    /// Aggregate download throughput in bytes/sec.
    pub down_rate_bps: u64,
    /// Aggregate upload throughput in bytes/sec.
    pub up_rate_bps: u64,
    /// Current lifecycle status.
    pub status: TorrentStatus,
    /// Per-piece completion/in-flight state.
    pub piece_states: Vec<PieceVisualState>,
    /// Shared immutable list of torrent files.
    pub files: Arc<[FileSnapshot]>,
    /// Connected peer snapshots sorted by download rate.
    pub peers: Vec<PeerSnapshot>,
}

impl TorrentSnapshot {
    /// Returns completion progress in `[0.0, 1.0]`.
    #[must_use]
    pub fn progress_ratio(&self) -> f64 {
        if self.num_pieces == 0 {
            return 0.0;
        }
        (f64::from(self.completed_pieces) / f64::from(self.num_pieces))
            .clamp(0.0, 1.0)
    }

    /// Estimates remaining download duration in seconds, or `None` when not downloading or stalled.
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

/// Top-level telemetry snapshot broadcast by [`EngineHandle`](crate::engine::EngineHandle).
#[derive(Debug, Clone, Default)]
pub struct ClientSnapshot {
    /// Active TCP listen port for incoming peers.
    pub listen_port: u16,
    /// Snapshots for all loaded torrents in insertion order.
    pub torrents: Vec<TorrentSnapshot>,
    /// Aggregate download throughput across all torrents in bytes/sec.
    pub total_down_bps: u64,
    /// Aggregate upload throughput across all torrents in bytes/sec.
    pub total_up_bps: u64,
}
