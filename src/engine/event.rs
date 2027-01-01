//! Push-based domain events and late-attach hydration snapshots emitted by `Engine`.
//!
//! These types carry raw `BitTorrent` engine state (`Bitfield`, linearized file offsets,
//! piece transitions, and peer telemetry) without imposing any UI layout or bucketing math.

use std::{path::PathBuf, sync::Arc};

use crate::{
    engine::snapshot::{PeerSnapshot, TorrentStatus},
    peer::Bitfield,
    torrent::InfoHash,
};

/// Linearized file metadata with byte offset for frontend progress calculations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HydrationFile {
    /// Final destination path on disk.
    pub path: PathBuf,
    /// File length in bytes.
    pub length: u64,
    /// Linearized byte offset within the torrent's virtual byte space.
    pub offset: u64,
}

/// Complete point-in-time state for a single torrent.
#[derive(Debug, Clone)]
pub struct TorrentHydration {
    /// 20-byte SHA-1 info-hash.
    pub info_hash: InfoHash,
    /// Display name from the torrent `info` dictionary.
    pub name: String,
    /// Total payload size in bytes.
    pub total_length: u64,
    /// Nominal piece length in bytes.
    pub piece_length: u32,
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
    /// Verified piece completion bitfield.
    pub completed: Bitfield,
    /// Currently reserved in-flight or pending-commit piece indices.
    pub in_flight_pieces: Vec<u32>,
    /// Shared immutable list of linearized torrent files.
    pub files: Arc<[HydrationFile]>,
    /// Connected peer snapshots sorted by download rate.
    pub peers: Vec<PeerSnapshot>,
}

/// Complete point-in-time state across all torrents in `Engine`.
#[derive(Debug, Clone, Default)]
pub struct EngineHydration {
    /// Active TCP listen port for incoming peers.
    pub listen_port: u16,
    /// Full state of all loaded torrents in insertion order.
    pub torrents: Vec<TorrentHydration>,
}

/// Per-torrent periodic throughput and peer telemetry delta.
#[derive(Debug, Clone)]
pub struct TorrentStatsUpdate {
    /// 20-byte SHA-1 info-hash.
    pub info_hash: InfoHash,
    /// Current lifecycle status.
    pub status: TorrentStatus,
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
    /// Connected peer snapshots sorted by download rate.
    pub peers: Vec<PeerSnapshot>,
}

/// Periodic aggregate throughput and per-torrent statistics sample.
#[derive(Debug, Clone, Default)]
pub struct EngineStatsTick {
    /// Active TCP listen port for incoming peers.
    pub listen_port: u16,
    /// Aggregate download throughput across all torrents in bytes/sec.
    pub total_down_bps: u64,
    /// Aggregate upload throughput across all torrents in bytes/sec.
    pub total_up_bps: u64,
    /// Updated torrent statistics in insertion order.
    pub torrents: Vec<TorrentStatsUpdate>,
}

/// Push-based domain events emitted by `Engine` to subscribers.
#[derive(Debug, Clone)]
pub enum EngineEvent {
    /// A torrent was registered and initialized in the engine.
    TorrentAdded(Box<TorrentHydration>),
    /// A torrent was removed or stopped unexpectedly.
    TorrentRemoved {
        /// 20-byte SHA-1 info-hash.
        info_hash: InfoHash,
    },
    /// Torrent lifecycle status transitioned (e.g. `Checking` -> `Downloading` -> `Seeding`).
    TorrentStatusChanged {
        /// 20-byte SHA-1 info-hash.
        info_hash: InfoHash,
        /// New lifecycle status.
        status: TorrentStatus,
    },
    /// A piece was verified, written to disk, and committed to state.
    PieceCommitted {
        /// 20-byte SHA-1 info-hash.
        info_hash: InfoHash,
        /// Committed piece index.
        piece_index: u32,
        /// Updated total completed pieces for this torrent.
        completed_pieces: u32,
    },
    /// A piece entered or left active in-flight download reservation.
    PieceInFlight {
        /// 20-byte SHA-1 info-hash.
        info_hash: InfoHash,
        /// Piece index.
        piece_index: u32,
        /// `true` if reserved in flight, `false` if released without commit.
        active: bool,
    },
    /// Full bitfield and in-flight state resynchronized (e.g. after disk recheck or lag recovery).
    TorrentStateSynced {
        /// 20-byte SHA-1 info-hash.
        info_hash: InfoHash,
        /// Current verified piece bitfield.
        completed: Bitfield,
        /// Currently reserved in-flight or pending-commit piece indices.
        in_flight_pieces: Vec<u32>,
        /// Updated completed piece count.
        completed_pieces: u32,
        /// Current lifecycle status.
        status: TorrentStatus,
    },
    /// Periodic aggregate throughput and per-torrent statistics sample.
    StatsTick(EngineStatsTick),
}
