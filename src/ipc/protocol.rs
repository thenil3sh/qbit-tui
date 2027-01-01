//! `bincode-next` wire protocol and chunked datagram framing for `qbitd` <-> `qbit-tui`.

use std::{net::SocketAddr, path::PathBuf};

use bincode_next::{Decode, Encode, config, decode_from_slice, encode_to_vec};

use crate::{
    engine::{
        EngineHydration, EngineStatsTick, TorrentHydration, TorrentStatus,
        snapshot::PeerSnapshot,
    },
    ipc::{Error, Result},
    peer::{Bitfield, PeerWireFlags},
};

/// Soft datagram payload budget to avoid `EMSGSIZE` truncation across Unix/UDP transports.
pub const TARGET_CHUNK_BYTES: usize = 4096;

/// Hard maximum datagram payload accepted or emitted by the IPC codec.
pub const MAX_DATAGRAM_BYTES: usize = 8192;

const BITFIELD_CHUNK_BYTES: usize = 2048;
const IN_FLIGHT_CHUNK_LEN: usize = 512;
const FILES_BUDGET_BYTES: usize = 3072;
const PEERS_CHUNK_LEN: usize = 40;
const STATS_CHUNK_LEN: usize = 40;
const STATS_BUDGET_BYTES: usize = 3072;
const MAX_NAME_BYTES: usize = 256;
const MAX_STATUS_ERROR_BYTES: usize = 256;
const MAX_LOG_TARGET_BYTES: usize = 256;
const MAX_LOG_MSG_BYTES: usize = 2048;
const MAX_FEEDBACK_BYTES: usize = 1024;

/// Discriminant identifying which [`ClientCommand`] produced a [`DaemonEvent::CommandFeedback`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Encode, Decode)]
pub enum CommandKind {
    /// `ClientCommand::AddTorrent`.
    AddTorrent,
    /// `ClientCommand::Pause`.
    Pause,
    /// `ClientCommand::Resume`.
    Resume,
    /// `ClientCommand::Recheck`.
    Recheck,
    /// `ClientCommand::Shutdown`.
    Shutdown,
}

/// Commands sent from a frontend (`qbit-tui`) to `qbitd` over the daemon socket.
#[derive(Debug, Clone, PartialEq, Eq, Encode, Decode)]
pub enum ClientCommand {
    /// Announces frontend readiness on the UI socket and requests full state hydration.
    Hello,
    /// Announces clean frontend detachment so `qbitd` stops serializing and sending events.
    Bye,
    /// Requests loading and starting a `.torrent` file from disk.
    AddTorrent {
        /// Filesystem path to the `.torrent` file.
        path: PathBuf,
    },
    /// Pauses an active torrent.
    Pause {
        /// 20-byte SHA-1 info-hash.
        info_hash: [u8; 20],
    },
    /// Resumes a paused or errored torrent.
    Resume {
        /// 20-byte SHA-1 info-hash.
        info_hash: [u8; 20],
    },
    /// Triggers full disk SHA-1 verification for a torrent.
    Recheck {
        /// 20-byte SHA-1 info-hash.
        info_hash: [u8; 20],
    },
    /// Requests graceful `qbitd` shutdown.
    Shutdown,
}

/// Wire representation of [`TorrentStatus`].
#[derive(Debug, Clone, PartialEq, Eq, Encode, Decode)]
pub enum IpcTorrentStatus {
    /// Verifying pieces on disk.
    Checking,
    /// Downloading missing pieces.
    Downloading,
    /// Seeding completed pieces.
    Seeding,
    /// Paused by user.
    Paused,
    /// Completed without seeding.
    Completed,
    /// Unrecoverable error description.
    Error(String),
}

impl From<&TorrentStatus> for IpcTorrentStatus {
    fn from(status: &TorrentStatus) -> Self {
        match status {
            TorrentStatus::Checking => Self::Checking,
            TorrentStatus::Downloading => Self::Downloading,
            TorrentStatus::Seeding => Self::Seeding,
            TorrentStatus::Paused => Self::Paused,
            TorrentStatus::Completed => Self::Completed,
            TorrentStatus::Error(msg) => Self::Error(
                truncate_utf8(msg, MAX_STATUS_ERROR_BYTES).to_string(),
            ),
        }
    }
}

impl From<IpcTorrentStatus> for TorrentStatus {
    fn from(status: IpcTorrentStatus) -> Self {
        match status {
            IpcTorrentStatus::Checking => Self::Checking,
            IpcTorrentStatus::Downloading => Self::Downloading,
            IpcTorrentStatus::Seeding => Self::Seeding,
            IpcTorrentStatus::Paused => Self::Paused,
            IpcTorrentStatus::Completed => Self::Completed,
            IpcTorrentStatus::Error(msg) => Self::Error(msg),
        }
    }
}

/// Wire representation of a linearized torrent file entry.
#[derive(Debug, Clone, PartialEq, Eq, Encode, Decode)]
pub struct IpcFileEntry {
    /// Final destination path on disk.
    pub path: PathBuf,
    /// File length in bytes.
    pub length: u64,
    /// Linearized byte offset within the torrent's virtual byte space.
    pub offset: u64,
}

/// Wire representation of a connected peer telemetry row.
#[derive(Debug, Clone, PartialEq, Eq, Encode, Decode)]
pub struct IpcPeerInfo {
    /// Remote socket address.
    pub addr: SocketAddr,
    /// Printable peer client prefix.
    pub client: String,
    /// Smoothed download throughput in bytes/sec.
    pub down_rate_bps: u64,
    /// Smoothed upload throughput in bytes/sec.
    pub up_rate_bps: u64,
    /// Cumulative downloaded bytes in current session.
    pub downloaded_bytes: u64,
    /// Cumulative uploaded bytes in current session.
    pub uploaded_bytes: u64,
    /// Packed 4-bit [`PeerWireFlags`] bitmask.
    pub flags: u8,
}

impl From<&PeerSnapshot> for IpcPeerInfo {
    fn from(peer: &PeerSnapshot) -> Self {
        Self {
            addr: peer.addr,
            client: truncate_utf8(&peer.client, 32).to_string(),
            down_rate_bps: peer.down_rate_bps,
            up_rate_bps: peer.up_rate_bps,
            downloaded_bytes: peer.downloaded_bytes,
            uploaded_bytes: peer.uploaded_bytes,
            flags: peer.flags.bits(),
        }
    }
}

impl From<IpcPeerInfo> for PeerSnapshot {
    fn from(peer: IpcPeerInfo) -> Self {
        Self {
            addr: peer.addr,
            client: peer.client,
            down_rate_bps: peer.down_rate_bps,
            up_rate_bps: peer.up_rate_bps,
            downloaded_bytes: peer.downloaded_bytes,
            uploaded_bytes: peer.uploaded_bytes,
            flags: PeerWireFlags::from_bits(peer.flags),
        }
    }
}

/// Scalar metadata and counters for a single torrent.
#[derive(Debug, Clone, PartialEq, Eq, Encode, Decode)]
pub struct IpcTorrentMeta {
    /// 20-byte SHA-1 info-hash.
    pub info_hash: [u8; 20],
    /// Display name from the torrent `info` dictionary.
    pub name: String,
    /// Total payload size in bytes.
    pub total_length: u64,
    /// Nominal piece length in bytes.
    pub piece_length: u32,
    /// Total piece count.
    pub num_pieces: u32,
    /// Verified completed piece count.
    pub completed_pieces: u32,
    /// Cumulative downloaded bytes.
    pub downloaded_bytes: u64,
    /// Cumulative uploaded bytes.
    pub uploaded_bytes: u64,
    /// Aggregate download throughput in bytes/sec.
    pub down_rate_bps: u64,
    /// Aggregate upload throughput in bytes/sec.
    pub up_rate_bps: u64,
    /// Current lifecycle status.
    pub status: IpcTorrentStatus,
}

/// Periodic scalar statistics update for a single torrent.
#[derive(Debug, Clone, PartialEq, Eq, Encode, Decode)]
pub struct IpcTorrentStats {
    /// 20-byte SHA-1 info-hash.
    pub info_hash: [u8; 20],
    /// Current lifecycle status.
    pub status: IpcTorrentStatus,
    /// Verified completed piece count.
    pub completed_pieces: u32,
    /// Cumulative downloaded bytes.
    pub downloaded_bytes: u64,
    /// Cumulative uploaded bytes.
    pub uploaded_bytes: u64,
    /// Aggregate download throughput in bytes/sec.
    pub down_rate_bps: u64,
    /// Aggregate upload throughput in bytes/sec.
    pub up_rate_bps: u64,
    /// Number of currently connected peers.
    pub peer_count: u32,
}

/// Log severity levels mirrored across IPC.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Encode, Decode)]
#[repr(u8)]
pub enum IpcLogLevel {
    /// Trace severity.
    Trace = 0,
    /// Debug severity.
    Debug = 1,
    /// Informational severity.
    Info = 2,
    /// Warning severity.
    Warn = 3,
    /// Error severity.
    Error = 4,
}

/// Structured tracing log entry streamed from `qbitd` to attached frontends.
#[derive(Debug, Clone, PartialEq, Eq, Encode, Decode)]
pub struct IpcLogEntry {
    /// UTC epoch timestamp in milliseconds.
    pub timestamp_ms: i64,
    /// Severity level.
    pub level: IpcLogLevel,
    /// Tracing target/module path.
    pub target: String,
    /// Formatted log message.
    pub message: String,
}

/// Events streamed from `qbitd` to the frontend over `qbit-ui.sock`.
#[derive(Debug, Clone, PartialEq, Eq, Encode, Decode)]
pub enum DaemonEvent {
    /// Begins a full late-attach hydration snapshot for `generation`.
    HydrationBegin {
        /// Monotonically increasing hydration generation identifier.
        generation: u64,
        /// Active TCP listen port bound by `qbitd`.
        listen_port: u16,
        /// Total number of torrents included in this hydration batch.
        torrent_count: u32,
    },
    /// Registers scalar metadata for one torrent inside an active hydration batch.
    HydrationTorrent {
        /// Matching hydration generation identifier.
        generation: u64,
        /// Scalar torrent metadata and counters.
        meta: IpcTorrentMeta,
    },
    /// Completes the full hydration snapshot for `generation`.
    HydrationEnd {
        /// Matching hydration generation identifier.
        generation: u64,
    },
    /// Live notification that a new torrent was added after initial hydration.
    TorrentAdded(IpcTorrentMeta),
    /// Chunk of verified piece bitfield bytes (capped at `2048` bytes per datagram).
    TorrentBitfieldChunk {
        /// `Some(gen)` during `Hello` hydration, or `None` for steady-state updates.
        generation: Option<u64>,
        /// 20-byte SHA-1 info-hash.
        info_hash: [u8; 20],
        /// Total piece count covered by the bitfield.
        total_pieces: u32,
        /// Starting byte offset into the bitfield buffer.
        byte_offset: u32,
        /// `true` when replacing an existing bitfield (e.g. first chunk after recheck).
        reset: bool,
        /// Raw MSB-first bitfield slice.
        bytes: Vec<u8>,
    },
    /// Chunk of active in-flight piece indices.
    TorrentInFlightChunk {
        /// `Some(gen)` during `Hello` hydration, or `None` for steady-state updates.
        generation: Option<u64>,
        /// 20-byte SHA-1 info-hash.
        info_hash: [u8; 20],
        /// `true` when replacing the current in-flight set before appending.
        reset: bool,
        /// Piece indices currently in flight.
        pieces: Vec<u32>,
    },
    /// Chunk of linearized file entries (bounded below `4 KiB`).
    TorrentFilesChunk {
        /// `Some(gen)` during `Hello` hydration, or `None` for steady-state updates.
        generation: Option<u64>,
        /// 20-byte SHA-1 info-hash.
        info_hash: [u8; 20],
        /// Total file count for this torrent.
        total_files: u32,
        /// Starting index within the file list.
        start_index: u32,
        /// File entries in this chunk.
        files: Vec<IpcFileEntry>,
    },
    /// Chunk of connected peer telemetry rows.
    TorrentPeersChunk {
        /// `Some(gen)` during `Hello` hydration, or `None` for steady-state updates.
        generation: Option<u64>,
        /// 20-byte SHA-1 info-hash.
        info_hash: [u8; 20],
        /// Peer list revision number for this torrent update.
        revision: u64,
        /// Total connected peer count in this revision.
        total_peers: u32,
        /// Starting index within the peer list.
        start_index: u32,
        /// Peer rows in this chunk.
        peers: Vec<IpcPeerInfo>,
    },
    /// Notification that a torrent was removed from the daemon.
    TorrentRemoved {
        /// 20-byte SHA-1 info-hash.
        info_hash: [u8; 20],
    },
    /// Lifecycle status transition for a single torrent.
    TorrentStatusChanged {
        /// 20-byte SHA-1 info-hash.
        info_hash: [u8; 20],
        /// New lifecycle status.
        status: IpcTorrentStatus,
    },
    /// Steady-state delta for a verified, committed piece.
    PieceCommitted {
        /// 20-byte SHA-1 info-hash.
        info_hash: [u8; 20],
        /// Committed piece index.
        piece_index: u32,
        /// Updated total completed pieces.
        completed_pieces: u32,
    },
    /// Steady-state delta when a piece enters or leaves in-flight download.
    PieceInFlight {
        /// 20-byte SHA-1 info-hash.
        info_hash: [u8; 20],
        /// Piece index.
        piece_index: u32,
        /// `true` when reserved in flight, `false` when released without commit.
        active: bool,
    },
    /// Periodic aggregate throughput and per-torrent scalar stats chunk.
    StatsTick {
        /// Active TCP listen port bound by `qbitd`.
        listen_port: u16,
        /// Aggregate download throughput across all torrents in bytes/sec.
        total_down_bps: u64,
        /// Aggregate upload throughput across all torrents in bytes/sec.
        total_up_bps: u64,
        /// Starting index in the torrent list for this chunk.
        start_index: u32,
        /// Total number of active torrents in this tick.
        total_torrents: u32,
        /// Per-torrent scalar stats in this chunk.
        torrents: Vec<IpcTorrentStats>,
    },
    /// Real-time tracing log entry from `qbitd`.
    LogEntry(IpcLogEntry),
    /// Asynchronous command execution outcome returned to the frontend.
    CommandFeedback {
        /// Which command completed.
        command: CommandKind,
        /// `true` if the command succeeded.
        ok: bool,
        /// Optional diagnostic or error detail.
        message: Option<String>,
    },
    /// Periodic keepalive pulse proving `qbitd` is alive when idle.
    Heartbeat,
}

/// Serializes a [`ClientCommand`] with `bincode-next` and validates the datagram size cap.
///
/// # Errors
/// Returns [`Error::Encode`] on serialization failure or [`Error::PayloadTooLarge`] if the
/// encoded frame exceeds [`MAX_DATAGRAM_BYTES`].
pub fn encode_command(cmd: &ClientCommand) -> Result<Vec<u8>> {
    let bytes = encode_to_vec(cmd, config::standard())?;
    if bytes.len() > MAX_DATAGRAM_BYTES {
        return Err(Error::PayloadTooLarge {
            size: bytes.len(),
            max: MAX_DATAGRAM_BYTES,
        });
    }
    Ok(bytes)
}

/// Deserializes a [`ClientCommand`] from raw datagram bytes.
///
/// # Errors
/// Returns [`Error::PayloadTooLarge`] if `bytes.len() > MAX_DATAGRAM_BYTES`, or
/// [`Error::Decode`] if `bincode-next` decoding fails.
pub fn decode_command(bytes: &[u8]) -> Result<ClientCommand> {
    if bytes.len() > MAX_DATAGRAM_BYTES {
        return Err(Error::PayloadTooLarge {
            size: bytes.len(),
            max: MAX_DATAGRAM_BYTES,
        });
    }
    let (cmd, _) = decode_from_slice(bytes, config::standard())?;
    Ok(cmd)
}

/// Serializes a [`DaemonEvent`] with `bincode-next` and validates the datagram size cap.
///
/// # Errors
/// Returns [`Error::Encode`] on serialization failure or [`Error::PayloadTooLarge`] if the
/// encoded frame exceeds [`MAX_DATAGRAM_BYTES`].
pub fn encode_event(event: &DaemonEvent) -> Result<Vec<u8>> {
    let bytes = encode_to_vec(event, config::standard())?;
    if bytes.len() > MAX_DATAGRAM_BYTES {
        return Err(Error::PayloadTooLarge {
            size: bytes.len(),
            max: MAX_DATAGRAM_BYTES,
        });
    }
    Ok(bytes)
}

/// Deserializes a [`DaemonEvent`] from raw datagram bytes.
///
/// # Errors
/// Returns [`Error::PayloadTooLarge`] if `bytes.len() > MAX_DATAGRAM_BYTES`, or
/// [`Error::Decode`] if `bincode-next` decoding fails.
pub fn decode_event(bytes: &[u8]) -> Result<DaemonEvent> {
    if bytes.len() > MAX_DATAGRAM_BYTES {
        return Err(Error::PayloadTooLarge {
            size: bytes.len(),
            max: MAX_DATAGRAM_BYTES,
        });
    }
    let (event, _) = decode_from_slice(bytes, config::standard())?;
    Ok(event)
}

/// Truncates `s` to at most `max_bytes` on a valid UTF-8 character boundary.
#[must_use]
pub fn truncate_utf8(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = 0usize;
    for (idx, ch) in s.char_indices() {
        let next = idx + ch.len_utf8();
        if next > max_bytes {
            break;
        }
        end = next;
    }
    s.get(..end).unwrap_or("")
}

/// Builds a bounded [`IpcLogEntry`] whose encoded datagram comfortably fits under `4 KiB`.
#[must_use]
pub fn make_log_entry(
    timestamp_ms: i64,
    level: IpcLogLevel,
    target: &str,
    message: &str,
) -> IpcLogEntry {
    IpcLogEntry {
        timestamp_ms,
        level,
        target: truncate_utf8(target, MAX_LOG_TARGET_BYTES).to_string(),
        message: truncate_utf8(message, MAX_LOG_MSG_BYTES).to_string(),
    }
}

/// Builds a [`DaemonEvent::CommandFeedback`] with bounded diagnostic text.
#[must_use]
pub fn make_command_feedback(
    command: CommandKind,
    ok: bool,
    message: Option<&str>,
) -> DaemonEvent {
    DaemonEvent::CommandFeedback {
        command,
        ok,
        message: message
            .map(|m| truncate_utf8(m, MAX_FEEDBACK_BYTES).to_string()),
    }
}

/// Converts a full [`EngineHydration`] into chunked datagram [`DaemonEvent`]s (`<= 4-8 KiB`).
#[must_use]
pub fn build_hydration_events(
    generation: u64,
    hydration: &EngineHydration,
) -> Vec<DaemonEvent> {
    let mut events = Vec::new();
    let torrent_count = u32::try_from(hydration.torrents.len()).unwrap_or(0);
    events.push(DaemonEvent::HydrationBegin {
        generation,
        listen_port: hydration.listen_port,
        torrent_count,
    });

    for t in &hydration.torrents {
        events.push(DaemonEvent::HydrationTorrent {
            generation,
            meta: torrent_meta_from_hydration(t),
        });
        push_bitfield_chunks(
            &mut events,
            Some(generation),
            *t.info_hash,
            &t.completed,
            true,
        );
        push_in_flight_chunks(
            &mut events,
            Some(generation),
            *t.info_hash,
            &t.in_flight_pieces,
            true,
        );
        push_file_chunks(&mut events, Some(generation), t);
        push_peer_chunks(
            &mut events,
            Some(generation),
            *t.info_hash,
            generation,
            &t.peers,
        );
    }

    events.push(DaemonEvent::HydrationEnd { generation });
    events
}

/// Converts a newly added [`TorrentHydration`] into chunked [`DaemonEvent`]s.
#[must_use]
pub fn build_torrent_added_events(t: &TorrentHydration) -> Vec<DaemonEvent> {
    let mut events = Vec::new();
    events.push(DaemonEvent::TorrentAdded(torrent_meta_from_hydration(t)));
    push_bitfield_chunks(&mut events, None, *t.info_hash, &t.completed, true);
    push_in_flight_chunks(
        &mut events,
        None,
        *t.info_hash,
        &t.in_flight_pieces,
        true,
    );
    push_file_chunks(&mut events, None, t);
    events
}

/// Converts a resynchronized torrent state (e.g. post-recheck) into chunked [`DaemonEvent`]s.
#[must_use]
pub fn build_state_synced_events(
    info_hash: [u8; 20],
    completed: &Bitfield,
    in_flight_pieces: &[u32],
    status: &TorrentStatus,
) -> Vec<DaemonEvent> {
    let mut events = Vec::new();
    events.push(DaemonEvent::TorrentStatusChanged {
        info_hash,
        status: IpcTorrentStatus::from(status),
    });
    push_bitfield_chunks(&mut events, None, info_hash, completed, true);
    if in_flight_pieces.is_empty() {
        events.push(DaemonEvent::TorrentInFlightChunk {
            generation: None,
            info_hash,
            reset: true,
            pieces: Vec::new(),
        });
    } else {
        push_in_flight_chunks(
            &mut events,
            None,
            info_hash,
            in_flight_pieces,
            true,
        );
    }
    events
}

/// Converts an [`EngineStatsTick`] into chunked [`DaemonEvent::StatsTick`] and
/// [`DaemonEvent::TorrentPeersChunk`] datagrams.
#[must_use]
pub fn build_stats_events(
    tick: &EngineStatsTick,
    revision: u64,
) -> Vec<DaemonEvent> {
    let mut events = Vec::new();
    let total_torrents = u32::try_from(tick.torrents.len()).unwrap_or(0);

    if tick.torrents.is_empty() {
        events.push(DaemonEvent::StatsTick {
            listen_port: tick.listen_port,
            total_down_bps: tick.total_down_bps,
            total_up_bps: tick.total_up_bps,
            start_index: 0,
            total_torrents: 0,
            torrents: Vec::new(),
        });
        return events;
    }

    let mut batch: Vec<IpcTorrentStats> = Vec::new();
    let mut batch_bytes = 0usize;
    let mut start_index = 0u32;

    for (idx, t) in tick.torrents.iter().enumerate() {
        let status = IpcTorrentStatus::from(&t.status);
        let status_bytes = match &status {
            IpcTorrentStatus::Error(msg) => msg.len().saturating_add(4),
            _ => 1,
        };
        let entry_est = status_bytes.saturating_add(72);

        if !batch.is_empty()
            && (batch.len() >= STATS_CHUNK_LEN
                || batch_bytes.saturating_add(entry_est) > STATS_BUDGET_BYTES)
        {
            events.push(DaemonEvent::StatsTick {
                listen_port: tick.listen_port,
                total_down_bps: tick.total_down_bps,
                total_up_bps: tick.total_up_bps,
                start_index,
                total_torrents,
                torrents: std::mem::take(&mut batch),
            });
            start_index = u32::try_from(idx).unwrap_or(total_torrents);
            batch_bytes = 0;
        }

        batch.push(IpcTorrentStats {
            info_hash: *t.info_hash,
            status,
            completed_pieces: t.completed_pieces,
            downloaded_bytes: t.downloaded_bytes,
            uploaded_bytes: t.uploaded_bytes,
            down_rate_bps: t.down_rate_bps,
            up_rate_bps: t.up_rate_bps,
            peer_count: u32::try_from(t.peers.len()).unwrap_or(0),
        });
        batch_bytes = batch_bytes.saturating_add(entry_est);
    }

    if !batch.is_empty() {
        events.push(DaemonEvent::StatsTick {
            listen_port: tick.listen_port,
            total_down_bps: tick.total_down_bps,
            total_up_bps: tick.total_up_bps,
            start_index,
            total_torrents,
            torrents: batch,
        });
    }

    for t in &tick.torrents {
        if !t.peers.is_empty() {
            push_peer_chunks(
                &mut events,
                None,
                *t.info_hash,
                revision,
                &t.peers,
            );
        }
    }

    events
}

fn torrent_meta_from_hydration(t: &TorrentHydration) -> IpcTorrentMeta {
    IpcTorrentMeta {
        info_hash: *t.info_hash,
        name: truncate_utf8(&t.name, MAX_NAME_BYTES).to_string(),
        total_length: t.total_length,
        piece_length: t.piece_length,
        num_pieces: t.num_pieces,
        completed_pieces: t.completed_pieces,
        downloaded_bytes: t.downloaded_bytes,
        uploaded_bytes: t.uploaded_bytes,
        down_rate_bps: t.down_rate_bps,
        up_rate_bps: t.up_rate_bps,
        status: IpcTorrentStatus::from(&t.status),
    }
}

fn push_bitfield_chunks(
    events: &mut Vec<DaemonEvent>,
    generation: Option<u64>,
    info_hash: [u8; 20],
    bitfield: &Bitfield,
    reset_first: bool,
) {
    let total_pieces = u32::try_from(bitfield.len()).unwrap_or(0);
    let raw = bitfield.as_bytes();
    if raw.is_empty() {
        events.push(DaemonEvent::TorrentBitfieldChunk {
            generation,
            info_hash,
            total_pieces,
            byte_offset: 0,
            reset: reset_first,
            bytes: Vec::new(),
        });
        return;
    }

    for (idx, chunk) in raw.chunks(BITFIELD_CHUNK_BYTES).enumerate() {
        let byte_offset =
            u32::try_from(idx.saturating_mul(BITFIELD_CHUNK_BYTES))
                .unwrap_or(0);
        events.push(DaemonEvent::TorrentBitfieldChunk {
            generation,
            info_hash,
            total_pieces,
            byte_offset,
            reset: reset_first && idx == 0,
            bytes: chunk.to_vec(),
        });
    }
}

fn push_in_flight_chunks(
    events: &mut Vec<DaemonEvent>,
    generation: Option<u64>,
    info_hash: [u8; 20],
    pieces: &[u32],
    reset_first: bool,
) {
    for (idx, chunk) in pieces.chunks(IN_FLIGHT_CHUNK_LEN).enumerate() {
        events.push(DaemonEvent::TorrentInFlightChunk {
            generation,
            info_hash,
            reset: reset_first && idx == 0,
            pieces: chunk.to_vec(),
        });
    }
}

fn push_file_chunks(
    events: &mut Vec<DaemonEvent>,
    generation: Option<u64>,
    t: &TorrentHydration,
) {
    let total_files = u32::try_from(t.files.len()).unwrap_or(0);
    if t.files.is_empty() {
        return;
    }

    let mut batch: Vec<IpcFileEntry> = Vec::new();
    let mut batch_bytes = 0usize;
    let mut start_index = 0u32;

    for (idx, f) in t.files.iter().enumerate() {
        let entry_est = f.path.as_os_str().len().saturating_add(24);
        if !batch.is_empty()
            && batch_bytes.saturating_add(entry_est) > FILES_BUDGET_BYTES
        {
            events.push(DaemonEvent::TorrentFilesChunk {
                generation,
                info_hash: *t.info_hash,
                total_files,
                start_index,
                files: std::mem::take(&mut batch),
            });
            start_index = u32::try_from(idx).unwrap_or(total_files);
            batch_bytes = 0;
        }
        batch.push(IpcFileEntry {
            path: f.path.clone(),
            length: f.length,
            offset: f.offset,
        });
        batch_bytes = batch_bytes.saturating_add(entry_est);
    }

    if !batch.is_empty() {
        events.push(DaemonEvent::TorrentFilesChunk {
            generation,
            info_hash: *t.info_hash,
            total_files,
            start_index,
            files: batch,
        });
    }
}

fn push_peer_chunks(
    events: &mut Vec<DaemonEvent>,
    generation: Option<u64>,
    info_hash: [u8; 20],
    revision: u64,
    peers: &[PeerSnapshot],
) {
    let total_peers = u32::try_from(peers.len()).unwrap_or(0);
    for (idx, chunk) in peers.chunks(PEERS_CHUNK_LEN).enumerate() {
        let start_index =
            u32::try_from(idx.saturating_mul(PEERS_CHUNK_LEN)).unwrap_or(0);
        events.push(DaemonEvent::TorrentPeersChunk {
            generation,
            info_hash,
            revision,
            total_peers,
            start_index,
            peers: chunk.iter().map(IpcPeerInfo::from).collect(),
        });
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]
mod tests {
    use std::{
        net::{IpAddr, Ipv4Addr},
        sync::Arc,
    };

    use super::*;
    use crate::{engine::HydrationFile, torrent::InfoHash};

    #[test]
    fn chunked_hydration_keeps_every_datagram_under_target_budget() {
        let num_pieces = 60_000usize;
        let mut bitfield = Bitfield::new(num_pieces);
        for i in (0..num_pieces).step_by(3) {
            bitfield.update(u32::try_from(i).unwrap()).unwrap();
        }
        let files: Arc<[HydrationFile]> = (0..200)
            .map(|i| HydrationFile {
                path: PathBuf::from(format!(
                    "/downloads/distro-pack/subdir-{i}/archive-part-{i:04}.tar.zst"
                )),
                length: 1_048_576,
                offset: u64::try_from(i).unwrap() * 1_048_576,
            })
            .collect::<Vec<_>>()
            .into();
        let peers: Vec<PeerSnapshot> = (0..90u16)
            .map(|i| PeerSnapshot {
                addr: SocketAddr::new(
                    IpAddr::V4(Ipv4Addr::LOCALHOST),
                    10_000 + i,
                ),
                client: "-qB5000-".to_string(),
                down_rate_bps: u64::from(i) * 1024,
                up_rate_bps: u64::from(i) * 256,
                downloaded_bytes: 100_000,
                uploaded_bytes: 20_000,
                flags: PeerWireFlags::INITIAL,
            })
            .collect();

        let hydration = EngineHydration {
            listen_port: 6881,
            torrents: vec![TorrentHydration {
                info_hash: InfoHash::from([0xAB; 20]),
                name: "huge-linux-bundle".to_string(),
                total_length: 200 * 1_048_576,
                piece_length: 262_144,
                num_pieces: u32::try_from(num_pieces).unwrap(),
                completed_pieces: u32::try_from(bitfield.count_ones()).unwrap(),
                downloaded_bytes: 1_000_000,
                uploaded_bytes: 500_000,
                down_rate_bps: 10_000,
                up_rate_bps: 2_000,
                status: TorrentStatus::Downloading,
                completed: bitfield,
                in_flight_pieces: (0..1200u32).collect(),
                files,
                peers,
            }],
        };

        let events = build_hydration_events(7, &hydration);
        assert!(events.len() > 8);
        for ev in &events {
            let encoded = encode_event(ev).unwrap();
            assert!(
                encoded.len() <= TARGET_CHUNK_BYTES,
                "datagram exceeded target budget: {} bytes for {ev:?}",
                encoded.len()
            );
            let decoded = decode_event(&encoded).unwrap();
            assert_eq!(&decoded, ev);
        }
    }

    #[test]
    fn command_round_trip_and_utf8_truncation() {
        let cmds = [
            ClientCommand::Hello,
            ClientCommand::Bye,
            ClientCommand::AddTorrent {
                path: PathBuf::from("/tmp/debian.torrent"),
            },
            ClientCommand::Pause {
                info_hash: [0x11; 20],
            },
            ClientCommand::Resume {
                info_hash: [0x22; 20],
            },
            ClientCommand::Recheck {
                info_hash: [0x33; 20],
            },
            ClientCommand::Shutdown,
        ];
        for cmd in &cmds {
            let bytes = encode_command(cmd).unwrap();
            assert_eq!(&decode_command(&bytes).unwrap(), cmd);
        }

        let emoji = "🦀🦀🦀🦀";
        assert_eq!(truncate_utf8(emoji, 6), "🦀");
    }

    #[test]
    fn stats_tick_with_many_errored_torrents_stays_under_budget() {
        use crate::engine::TorrentStatsUpdate;

        let long_err = "E".repeat(2048);
        let torrents = (0..50u8)
            .map(|i| TorrentStatsUpdate {
                info_hash: InfoHash::from([i; 20]),
                status: TorrentStatus::Error(long_err.clone()),
                completed_pieces: 0,
                downloaded_bytes: 0,
                uploaded_bytes: 0,
                down_rate_bps: 0,
                up_rate_bps: 0,
                peers: Vec::new(),
            })
            .collect();

        let tick = EngineStatsTick {
            listen_port: 6881,
            total_down_bps: 0,
            total_up_bps: 0,
            torrents,
        };
        let events = build_stats_events(&tick, 1);
        assert!(events.len() > 2);
        for ev in &events {
            let bytes = encode_event(ev).unwrap();
            assert!(bytes.len() <= TARGET_CHUNK_BYTES);
            assert_eq!(&decode_event(&bytes).unwrap(), ev);
        }
    }
}
