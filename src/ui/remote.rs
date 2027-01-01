use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
    time::Instant,
};

use qbit::{
    engine::{
        ClientSnapshot, FileSnapshot, PeerSnapshot, PieceVisualState,
        TorrentSnapshot, TorrentStatus,
    },
    ipc::{
        CommandKind, DaemonEvent, IpcFileEntry, IpcLogEntry, IpcLogLevel,
        IpcPeerInfo, IpcTorrentMeta, IpcTorrentStats,
    },
    peer::Bitfield,
    torrent::InfoHash,
};
use tracing::Level;

use crate::ui::log_layer::{LogBuffer, LogEntry};

#[derive(Debug, Clone)]
pub struct RemoteTorrent {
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
    pub completed: Bitfield,
    pub in_flight: HashSet<u32>,
    pub files: Vec<FileSnapshot>,
    pub peers: Vec<PeerSnapshot>,
    pub peer_revision: u64,
}

impl RemoteTorrent {
    fn from_meta(meta: IpcTorrentMeta) -> Self {
        let len = usize::try_from(meta.num_pieces).unwrap_or(0);
        Self {
            info_hash: InfoHash::from(meta.info_hash),
            name: meta.name,
            total_length: meta.total_length,
            num_pieces: meta.num_pieces,
            completed_pieces: meta.completed_pieces,
            downloaded_bytes: meta.downloaded_bytes,
            uploaded_bytes: meta.uploaded_bytes,
            down_rate_bps: meta.down_rate_bps,
            up_rate_bps: meta.up_rate_bps,
            status: TorrentStatus::from(meta.status),
            completed: Bitfield::new(len),
            in_flight: HashSet::new(),
            files: Vec::new(),
            peers: Vec::new(),
            peer_revision: 0,
        }
    }

    fn apply_stats(&mut self, stats: IpcTorrentStats) {
        self.status = TorrentStatus::from(stats.status);
        self.completed_pieces = stats.completed_pieces;
        self.downloaded_bytes = stats.downloaded_bytes;
        self.uploaded_bytes = stats.uploaded_bytes;
        self.down_rate_bps = stats.down_rate_bps;
        self.up_rate_bps = stats.up_rate_bps;
        if stats.peer_count == 0 {
            self.peers.clear();
        }
    }

    fn to_snapshot(&self) -> TorrentSnapshot {
        let cap = usize::try_from(self.num_pieces).unwrap_or(0);
        let mut piece_states = Vec::with_capacity(cap);
        for idx in 0..self.num_pieces {
            let visual = if usize::try_from(idx)
                .ok()
                .and_then(|i| self.completed.has(i).ok())
                .unwrap_or(false)
            {
                PieceVisualState::Complete
            } else if self.in_flight.contains(&idx) {
                PieceVisualState::InFlight
            } else {
                PieceVisualState::Missing
            };
            piece_states.push(visual);
        }

        TorrentSnapshot {
            info_hash: self.info_hash,
            name: self.name.clone(),
            total_length: self.total_length,
            num_pieces: self.num_pieces,
            completed_pieces: self.completed_pieces,
            downloaded_bytes: self.downloaded_bytes,
            uploaded_bytes: self.uploaded_bytes,
            down_rate_bps: self.down_rate_bps,
            up_rate_bps: self.up_rate_bps,
            status: self.status.clone(),
            piece_states,
            files: Arc::from(self.files.clone()),
            peers: self.peers.clone(),
        }
    }
}

struct PendingHydration {
    generation: u64,
    listen_port: u16,
    order: Vec<InfoHash>,
    torrents: HashMap<InfoHash, RemoteTorrent>,
}

#[derive(Debug, Default)]
pub struct RemoteOutcome {
    pub snapshot_changed: bool,
    pub feedback: Option<(CommandKind, bool, Option<String>)>,
}

/// Frontend-side mirror reconstructed incrementally from `qbitd` [`DaemonEvent`] datagrams.
///
/// All UI presentation math (e.g. converting [`Bitfield`] + `in_flight` into
/// [`PieceVisualState`]) happens here in the frontend rather than in `qbitd`.
#[derive(Default)]
pub struct RemoteState {
    listen_port: u16,
    total_down_bps: u64,
    total_up_bps: u64,
    order: Vec<InfoHash>,
    torrents: HashMap<InfoHash, RemoteTorrent>,
    pending_hydration: Option<PendingHydration>,
    pub last_seen: Option<Instant>,
    pub daemon_online: bool,
}

impl RemoteState {
    #[must_use]
    pub fn to_client_snapshot(&self) -> ClientSnapshot {
        let torrents = self
            .order
            .iter()
            .filter_map(|hash| {
                self.torrents.get(hash).map(RemoteTorrent::to_snapshot)
            })
            .collect();
        ClientSnapshot {
            listen_port: self.listen_port,
            torrents,
            total_down_bps: self.total_down_bps,
            total_up_bps: self.total_up_bps,
        }
    }

    pub fn apply_event(
        &mut self,
        event: DaemonEvent,
        logs: &LogBuffer,
    ) -> RemoteOutcome {
        self.last_seen = Some(Instant::now());
        self.daemon_online = true;

        let mut outcome = RemoteOutcome::default();
        match event {
            DaemonEvent::HydrationBegin {
                generation,
                listen_port,
                ..
            } => self.begin_hydration(generation, listen_port),
            DaemonEvent::HydrationTorrent { generation, meta } => {
                self.add_hydration_torrent(generation, meta);
            }
            DaemonEvent::HydrationEnd { generation } => {
                outcome.snapshot_changed = self.finish_hydration(generation);
            }
            DaemonEvent::TorrentAdded(meta) => {
                self.insert_torrent(meta);
                outcome.snapshot_changed = true;
            }
            DaemonEvent::TorrentRemoved { info_hash } => {
                self.remove_torrent(info_hash);
                outcome.snapshot_changed = true;
            }
            DaemonEvent::TorrentStatusChanged { info_hash, status } => {
                if let Some(t) =
                    self.torrents.get_mut(&InfoHash::from(info_hash))
                {
                    t.status = TorrentStatus::from(status);
                    outcome.snapshot_changed = true;
                }
            }
            DaemonEvent::PieceCommitted {
                info_hash,
                piece_index,
                completed_pieces,
            } => {
                outcome.snapshot_changed = self.apply_piece_committed(
                    info_hash,
                    piece_index,
                    completed_pieces,
                );
            }
            DaemonEvent::PieceInFlight {
                info_hash,
                piece_index,
                active,
            } => {
                outcome.snapshot_changed =
                    self.apply_piece_in_flight(info_hash, piece_index, active);
            }
            DaemonEvent::StatsTick {
                listen_port,
                total_down_bps,
                total_up_bps,
                torrents,
                ..
            } => {
                self.apply_stats_tick(
                    listen_port,
                    total_down_bps,
                    total_up_bps,
                    torrents,
                );
                outcome.snapshot_changed = true;
            }
            DaemonEvent::LogEntry(entry) => push_log(logs, entry),
            DaemonEvent::CommandFeedback {
                command,
                ok,
                message,
            } => outcome.feedback = Some((command, ok, message)),
            DaemonEvent::Heartbeat => {}
            chunk => outcome.snapshot_changed = self.apply_chunk_event(chunk),
        }
        outcome
    }

    fn apply_chunk_event(&mut self, event: DaemonEvent) -> bool {
        match event {
            DaemonEvent::TorrentBitfieldChunk {
                generation,
                info_hash,
                total_pieces,
                byte_offset,
                reset,
                bytes,
            } => self.apply_bitfield_chunk(
                generation,
                info_hash,
                total_pieces,
                byte_offset,
                reset,
                &bytes,
            ),
            DaemonEvent::TorrentInFlightChunk {
                generation,
                info_hash,
                reset,
                pieces,
            } => {
                self.apply_in_flight_chunk(generation, info_hash, reset, pieces)
            }
            DaemonEvent::TorrentFilesChunk {
                generation,
                info_hash,
                start_index,
                files,
                ..
            } => self.apply_files_chunk(
                generation,
                info_hash,
                start_index,
                files,
            ),
            DaemonEvent::TorrentPeersChunk {
                generation,
                info_hash,
                revision,
                start_index,
                peers,
                ..
            } => self.apply_peers_chunk(
                generation,
                info_hash,
                revision,
                start_index,
                peers,
            ),
            _ => false,
        }
    }

    fn begin_hydration(&mut self, generation: u64, listen_port: u16) {
        self.pending_hydration = Some(PendingHydration {
            generation,
            listen_port,
            order: Vec::new(),
            torrents: HashMap::new(),
        });
    }

    fn add_hydration_torrent(&mut self, generation: u64, meta: IpcTorrentMeta) {
        let Some(pending) = self.pending_hydration.as_mut() else {
            return;
        };
        if pending.generation != generation {
            return;
        }
        let hash = InfoHash::from(meta.info_hash);
        if !pending.torrents.contains_key(&hash) {
            pending.order.push(hash);
        }
        pending
            .torrents
            .insert(hash, RemoteTorrent::from_meta(meta));
    }

    fn finish_hydration(&mut self, generation: u64) -> bool {
        let Some(pending) = self
            .pending_hydration
            .take_if(|p| p.generation == generation)
        else {
            return false;
        };
        self.listen_port = pending.listen_port;
        self.order = pending.order;
        self.torrents = pending.torrents;
        self.recompute_totals();
        true
    }

    fn insert_torrent(&mut self, meta: IpcTorrentMeta) {
        let hash = InfoHash::from(meta.info_hash);
        if !self.torrents.contains_key(&hash) {
            self.order.push(hash);
        }
        self.torrents.insert(hash, RemoteTorrent::from_meta(meta));
        self.recompute_totals();
    }

    fn remove_torrent(&mut self, info_hash: [u8; 20]) {
        let hash = InfoHash::from(info_hash);
        self.torrents.remove(&hash);
        self.order.retain(|h| *h != hash);
        self.recompute_totals();
    }

    fn apply_bitfield_chunk(
        &mut self,
        generation: Option<u64>,
        info_hash: [u8; 20],
        total_pieces: u32,
        byte_offset: u32,
        reset: bool,
        bytes: &[u8],
    ) -> bool {
        let Some(torrent) = self.target_torrent_mut(generation, info_hash)
        else {
            return false;
        };
        let len = usize::try_from(total_pieces).unwrap_or(0);
        if reset || torrent.completed.len() != len {
            torrent.completed = Bitfield::new(len);
        }
        if let Ok(offset) = usize::try_from(byte_offset) {
            let _ = torrent.completed.patch_bytes(offset, bytes);
        }
        torrent.completed_pieces =
            u32::try_from(torrent.completed.count_ones())
                .unwrap_or(torrent.num_pieces);
        generation.is_none()
    }

    fn apply_in_flight_chunk(
        &mut self,
        generation: Option<u64>,
        info_hash: [u8; 20],
        reset: bool,
        pieces: Vec<u32>,
    ) -> bool {
        let Some(torrent) = self.target_torrent_mut(generation, info_hash)
        else {
            return false;
        };
        if reset {
            torrent.in_flight.clear();
        }
        torrent.in_flight.extend(pieces);
        generation.is_none()
    }

    fn apply_files_chunk(
        &mut self,
        generation: Option<u64>,
        info_hash: [u8; 20],
        start_index: u32,
        files: Vec<IpcFileEntry>,
    ) -> bool {
        let Some(torrent) = self.target_torrent_mut(generation, info_hash)
        else {
            return false;
        };
        if start_index == 0 {
            torrent.files.clear();
        }
        torrent
            .files
            .extend(files.into_iter().map(|f| FileSnapshot {
                path: f.path,
                length: f.length,
            }));
        generation.is_none()
    }

    fn apply_peers_chunk(
        &mut self,
        generation: Option<u64>,
        info_hash: [u8; 20],
        revision: u64,
        start_index: u32,
        peers: Vec<IpcPeerInfo>,
    ) -> bool {
        let Some(torrent) = self.target_torrent_mut(generation, info_hash)
        else {
            return false;
        };
        if revision > torrent.peer_revision || start_index == 0 {
            torrent.peer_revision = revision;
            torrent.peers.clear();
        }
        if revision == torrent.peer_revision {
            torrent
                .peers
                .extend(peers.into_iter().map(PeerSnapshot::from));
        }
        generation.is_none()
    }

    fn apply_piece_committed(
        &mut self,
        info_hash: [u8; 20],
        piece_index: u32,
        completed_pieces: u32,
    ) -> bool {
        let Some(t) = self.torrents.get_mut(&InfoHash::from(info_hash)) else {
            return false;
        };
        let _ = t.completed.update(piece_index);
        t.in_flight.remove(&piece_index);
        t.completed_pieces = completed_pieces;
        true
    }

    fn apply_piece_in_flight(
        &mut self,
        info_hash: [u8; 20],
        piece_index: u32,
        active: bool,
    ) -> bool {
        let Some(t) = self.torrents.get_mut(&InfoHash::from(info_hash)) else {
            return false;
        };
        if active {
            t.in_flight.insert(piece_index);
        } else {
            t.in_flight.remove(&piece_index);
        }
        true
    }

    fn apply_stats_tick(
        &mut self,
        listen_port: u16,
        total_down_bps: u64,
        total_up_bps: u64,
        torrents: Vec<IpcTorrentStats>,
    ) {
        self.listen_port = listen_port;
        self.total_down_bps = total_down_bps;
        self.total_up_bps = total_up_bps;
        for stats in torrents {
            if let Some(t) =
                self.torrents.get_mut(&InfoHash::from(stats.info_hash))
            {
                t.apply_stats(stats);
            }
        }
    }

    fn target_torrent_mut(
        &mut self,
        generation: Option<u64>,
        info_hash: [u8; 20],
    ) -> Option<&mut RemoteTorrent> {
        let hash = InfoHash::from(info_hash);
        if let Some(target_gen) = generation {
            let pending = self.pending_hydration.as_mut()?;
            if pending.generation != target_gen {
                return None;
            }
            pending.torrents.get_mut(&hash)
        } else {
            self.torrents.get_mut(&hash)
        }
    }

    fn recompute_totals(&mut self) {
        let (down, up) =
            self.torrents.values().fold((0u64, 0u64), |(d, u), t| {
                (
                    d.saturating_add(t.down_rate_bps),
                    u.saturating_add(t.up_rate_bps),
                )
            });
        self.total_down_bps = down;
        self.total_up_bps = up;
    }
}

fn push_log(logs: &LogBuffer, entry: IpcLogEntry) {
    let level = match entry.level {
        IpcLogLevel::Trace => Level::TRACE,
        IpcLogLevel::Debug => Level::DEBUG,
        IpcLogLevel::Info => Level::INFO,
        IpcLogLevel::Warn => Level::WARN,
        IpcLogLevel::Error => Level::ERROR,
    };
    logs.push(LogEntry {
        level,
        target: entry.target,
        message: entry.message,
    });
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]
mod tests {
    use std::path::PathBuf;

    use qbit::{
        engine::{EngineHydration, HydrationFile, TorrentHydration},
        ipc::build_hydration_events,
    };

    use super::*;

    #[test]
    fn reassembles_chunked_hydration_and_applies_steady_state_deltas() {
        let mut bitfield = Bitfield::new(20_000);
        bitfield.update(0).unwrap();
        bitfield.update(19_999).unwrap();

        let hash = InfoHash::from([0x42; 20]);
        let hydration = EngineHydration {
            listen_port: 51413,
            torrents: vec![TorrentHydration {
                info_hash: hash,
                name: "arch.iso".to_string(),
                total_length: 20_000 * 16_384,
                piece_length: 16_384,
                num_pieces: 20_000,
                completed_pieces: 2,
                downloaded_bytes: 32_768,
                uploaded_bytes: 0,
                down_rate_bps: 1024,
                up_rate_bps: 0,
                status: TorrentStatus::Downloading,
                completed: bitfield,
                in_flight_pieces: vec![5],
                files: vec![HydrationFile {
                    path: PathBuf::from("/dl/arch.iso"),
                    length: 20_000 * 16_384,
                    offset: 0,
                }]
                .into(),
                peers: Vec::new(),
            }],
        };

        let mut remote = RemoteState::default();
        let logs = LogBuffer::new();

        for ev in build_hydration_events(1, &hydration) {
            remote.apply_event(ev, &logs);
        }

        let snap = remote.to_client_snapshot();
        assert_eq!(snap.listen_port, 51413);
        assert_eq!(snap.torrents.len(), 1);
        assert_eq!(snap.torrents[0].completed_pieces, 2);
        assert_eq!(
            snap.torrents[0].piece_states[0],
            PieceVisualState::Complete
        );
        assert_eq!(
            snap.torrents[0].piece_states[5],
            PieceVisualState::InFlight
        );
        assert_eq!(
            snap.torrents[0].piece_states[19_999],
            PieceVisualState::Complete
        );

        // Apply steady-state PieceInFlight + PieceCommitted deltas
        remote.apply_event(
            DaemonEvent::PieceInFlight {
                info_hash: *hash,
                piece_index: 7,
                active: true,
            },
            &logs,
        );
        remote.apply_event(
            DaemonEvent::PieceCommitted {
                info_hash: *hash,
                piece_index: 5,
                completed_pieces: 3,
            },
            &logs,
        );
        let updated = remote.to_client_snapshot();
        assert_eq!(
            updated.torrents[0].piece_states[5],
            PieceVisualState::Complete
        );
        assert_eq!(
            updated.torrents[0].piece_states[7],
            PieceVisualState::InFlight
        );
        assert_eq!(updated.torrents[0].completed_pieces, 3);
    }
}
