use std::{
    collections::{HashMap, HashSet},
    net::SocketAddr,
    sync::{
        Arc,
        atomic::{AtomicU8, AtomicU64, Ordering},
    },
    time::Duration,
};

use tokio::sync::mpsc;

use crate::peer::id::Id;

/// Commands dispatched from the torrent coordinator / choker to an active `PeerSession`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionCommand {
    /// Update whether we are choking the remote peer (`true` = choke).
    SetChoking(bool),
    /// Cancel any in-flight requests for the given piece index.
    CancelPiece(u32),
    /// Request graceful session loop termination.
    Shutdown,
}

/// Compact 4-bit peer wire choking and interest state (`Copy`, `u8`-backed).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PeerWireFlags(u8);

impl Default for PeerWireFlags {
    fn default() -> Self {
        Self::INITIAL
    }
}

impl PeerWireFlags {
    const IS_CHOKING: u8 = 1 << 0;
    const IS_INTERESTED: u8 = 1 << 1;
    const AM_CHOKING: u8 = 1 << 2;
    const AM_INTERESTED: u8 = 1 << 3;
    const ALL_MASK: u8 = Self::IS_CHOKING
        | Self::IS_INTERESTED
        | Self::AM_CHOKING
        | Self::AM_INTERESTED;

    /// Default BEP-3 initial connection state: both sides choking, neither interested.
    pub const INITIAL: Self = Self(Self::IS_CHOKING | Self::AM_CHOKING);

    /// Constructs flags from the lower 4 bits of `bits`.
    #[must_use]
    pub const fn from_bits(bits: u8) -> Self {
        Self(bits & Self::ALL_MASK)
    }

    /// Returns the underlying packed 4-bit mask.
    #[must_use]
    pub const fn bits(self) -> u8 {
        self.0
    }

    /// Returns `true` if the remote peer is choking us.
    #[must_use]
    pub const fn is_choking(self) -> bool {
        (self.0 & Self::IS_CHOKING) != 0
    }

    /// Returns `true` if the remote peer is interested in our pieces.
    #[must_use]
    pub const fn is_interested(self) -> bool {
        (self.0 & Self::IS_INTERESTED) != 0
    }

    /// Returns `true` if we are choking the remote peer.
    #[must_use]
    pub const fn am_choking(self) -> bool {
        (self.0 & Self::AM_CHOKING) != 0
    }

    /// Returns `true` if we are interested in the remote peer's pieces.
    #[must_use]
    pub const fn am_interested(self) -> bool {
        (self.0 & Self::AM_INTERESTED) != 0
    }

    /// Sets whether the remote peer is choking us.
    pub const fn set_is_choking(&mut self, value: bool) {
        self.set_bit(Self::IS_CHOKING, value);
    }

    /// Sets whether the remote peer is interested in our pieces.
    pub const fn set_is_interested(&mut self, value: bool) {
        self.set_bit(Self::IS_INTERESTED, value);
    }

    /// Sets whether we are choking the remote peer.
    pub const fn set_am_choking(&mut self, value: bool) {
        self.set_bit(Self::AM_CHOKING, value);
    }

    /// Sets whether we are interested in the remote peer's pieces.
    pub const fn set_am_interested(&mut self, value: bool) {
        self.set_bit(Self::AM_INTERESTED, value);
    }

    const fn set_bit(&mut self, mask: u8, value: bool) {
        if value {
            self.0 |= mask;
        } else {
            self.0 &= !mask;
        }
    }
}

/// Lock-free per-peer counters and wire state flags shared between `PeerSession`
/// and the choking coordinator / TUI snapshot loop.
#[derive(Debug)]
pub struct PeerMetrics {
    /// Remote peer socket address.
    pub addr: SocketAddr,
    /// Optional 20-byte peer ID.
    pub peer_id: Option<Id>,
    downloaded_bytes: AtomicU64,
    uploaded_bytes: AtomicU64,
    prev_downloaded: AtomicU64,
    prev_uploaded: AtomicU64,
    down_rate_bps: AtomicU64,
    up_rate_bps: AtomicU64,
    flags: AtomicU8,
}

impl PeerMetrics {
    /// Creates zeroed metrics initialized to [`PeerWireFlags::INITIAL`].
    #[must_use]
    pub const fn new(addr: SocketAddr, peer_id: Option<Id>) -> Self {
        Self {
            addr,
            peer_id,
            downloaded_bytes: AtomicU64::new(0),
            uploaded_bytes: AtomicU64::new(0),
            prev_downloaded: AtomicU64::new(0),
            prev_uploaded: AtomicU64::new(0),
            down_rate_bps: AtomicU64::new(0),
            up_rate_bps: AtomicU64::new(0),
            flags: AtomicU8::new(PeerWireFlags::INITIAL.bits()),
        }
    }

    /// Adds `bytes` to the cumulative downloaded counter.
    pub fn add_downloaded(&self, bytes: u64) {
        self.downloaded_bytes.fetch_add(bytes, Ordering::Relaxed);
    }

    /// Adds `bytes` to the cumulative uploaded counter.
    pub fn add_uploaded(&self, bytes: u64) {
        self.uploaded_bytes.fetch_add(bytes, Ordering::Relaxed);
    }

    /// Stores the peer's current [`PeerWireFlags`] atomically.
    pub fn set_flags(&self, flags: PeerWireFlags) {
        self.flags.store(flags.bits(), Ordering::Relaxed);
    }

    /// Loads the peer's current [`PeerWireFlags`] atomically.
    #[must_use]
    pub fn flags(&self) -> PeerWireFlags {
        PeerWireFlags::from_bits(self.flags.load(Ordering::Relaxed))
    }

    /// Returns total downloaded bytes recorded for this peer.
    #[must_use]
    pub fn downloaded_bytes(&self) -> u64 {
        self.downloaded_bytes.load(Ordering::Relaxed)
    }

    /// Returns total uploaded bytes recorded for this peer.
    #[must_use]
    pub fn uploaded_bytes(&self) -> u64 {
        self.uploaded_bytes.load(Ordering::Relaxed)
    }

    /// Returns smoothed download rate in bytes/sec.
    #[must_use]
    pub fn down_rate_bps(&self) -> u64 {
        self.down_rate_bps.load(Ordering::Relaxed)
    }

    /// Returns smoothed upload rate in bytes/sec.
    #[must_use]
    pub fn up_rate_bps(&self) -> u64 {
        self.up_rate_bps.load(Ordering::Relaxed)
    }

    /// Returns `true` if the remote peer is choking us.
    #[must_use]
    pub fn is_choking(&self) -> bool {
        self.flags().is_choking()
    }

    /// Returns `true` if the remote peer is interested in our pieces.
    #[must_use]
    pub fn is_interested(&self) -> bool {
        self.flags().is_interested()
    }

    /// Returns `true` if we are choking the remote peer.
    #[must_use]
    pub fn am_choking(&self) -> bool {
        self.flags().am_choking()
    }

    /// Returns `true` if we are interested in the remote peer's pieces.
    #[must_use]
    pub fn am_interested(&self) -> bool {
        self.flags().am_interested()
    }

    /// Updates rolling throughput estimates over `elapsed`.
    pub fn sample_rates(&self, elapsed: Duration) {
        let elapsed_ms = u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX);
        if elapsed_ms == 0 {
            return;
        }
        let cur_rx = self.downloaded_bytes.load(Ordering::Relaxed);
        let prev_rx = self.prev_downloaded.swap(cur_rx, Ordering::Relaxed);
        let delta_rx = cur_rx.saturating_sub(prev_rx);

        let cur_tx = self.uploaded_bytes.load(Ordering::Relaxed);
        let prev_tx = self.prev_uploaded.swap(cur_tx, Ordering::Relaxed);
        let delta_tx = cur_tx.saturating_sub(prev_tx);

        let rx_bps = delta_rx.saturating_mul(1000) / elapsed_ms;
        let tx_bps = delta_tx.saturating_mul(1000) / elapsed_ms;

        // Smooth with simple EWMA (50% previous, 50% new sample) to avoid jittery spikes.
        let prev_down_rate = self.down_rate_bps.load(Ordering::Relaxed);
        let prev_up_rate = self.up_rate_bps.load(Ordering::Relaxed);
        let smooth_down = if prev_down_rate == 0 {
            rx_bps
        } else {
            prev_down_rate.midpoint(rx_bps)
        };
        let smooth_up = if prev_up_rate == 0 {
            tx_bps
        } else {
            prev_up_rate.midpoint(tx_bps)
        };

        self.down_rate_bps.store(smooth_down, Ordering::Relaxed);
        self.up_rate_bps.store(smooth_up, Ordering::Relaxed);
    }
}

struct RegisteredPeer {
    metrics: Arc<PeerMetrics>,
    tx: mpsc::Sender<SessionCommand>,
}

/// `BitTorrent` BEP-3 tit-for-tat choking coordinator.
///
/// Designed to evaluate unchoke slots every 10 seconds and rotate one
/// optimistic unchoke slot every 30 seconds (every 3rd scheduled evaluation).
pub struct ChokeCoordinator {
    peers: HashMap<u64, RegisteredPeer>,
    next_id: u64,
    max_unchoked: usize,
    optimistic_peer: Option<u64>,
    optimistic_cursor: usize,
    eval_round: u64,
}

impl Default for ChokeCoordinator {
    fn default() -> Self {
        Self::new(4)
    }
}

impl ChokeCoordinator {
    /// Creates a coordinator allowing up to `max_unchoked` regular unchoke slots (minimum 1).
    #[must_use]
    pub fn new(max_unchoked: usize) -> Self {
        Self {
            peers: HashMap::new(),
            next_id: 1,
            max_unchoked: max_unchoked.max(1),
            optimistic_peer: None,
            optimistic_cursor: 0,
            eval_round: 0,
        }
    }

    /// Registers a peer session and returns `(session_id, metrics, command_rx)`.
    pub fn register(
        &mut self,
        addr: SocketAddr,
        peer_id: Option<Id>,
    ) -> (u64, Arc<PeerMetrics>, mpsc::Receiver<SessionCommand>) {
        let id = self.next_id;
        self.next_id = self.next_id.saturating_add(1);
        let metrics = Arc::new(PeerMetrics::new(addr, peer_id));
        let (tx, rx) = mpsc::channel(16);
        self.peers.insert(
            id,
            RegisteredPeer {
                metrics: metrics.clone(),
                tx,
            },
        );
        (id, metrics, rx)
    }

    /// Unregisters peer `id` and returns its [`PeerMetrics`] if it was registered.
    pub fn unregister(&mut self, id: u64) -> Option<Arc<PeerMetrics>> {
        if self.optimistic_peer == Some(id) {
            self.optimistic_peer = None;
        }
        self.peers.remove(&id).map(|p| p.metrics)
    }

    /// Returns the number of currently registered peer sessions.
    #[must_use]
    pub fn active_count(&self) -> usize {
        self.peers.len()
    }

    /// Returns cloned handles to every registered peer's [`PeerMetrics`].
    #[must_use]
    pub fn metrics_snapshot(&self) -> Vec<Arc<PeerMetrics>> {
        self.peers.values().map(|p| p.metrics.clone()).collect()
    }

    /// Returns `true` if any active session is registered with `peer_id`.
    #[must_use]
    pub fn has_peer_id(&self, peer_id: Id) -> bool {
        self.peers
            .values()
            .any(|p| p.metrics.peer_id == Some(peer_id))
    }

    /// Sums cumulative `(downloaded_bytes, uploaded_bytes)` across all active sessions
    /// without allocating a snapshot vector.
    #[must_use]
    pub fn total_active_bytes(&self) -> (u64, u64) {
        self.peers.values().fold((0u64, 0u64), |(down, up), peer| {
            (
                down.saturating_add(peer.metrics.downloaded_bytes()),
                up.saturating_add(peer.metrics.uploaded_bytes()),
            )
        })
    }

    /// Recomputes smoothed throughput rates for all registered peers over `elapsed`.
    pub fn sample_rates(&self, elapsed: Duration) {
        for peer in self.peers.values() {
            peer.metrics.sample_rates(elapsed);
        }
    }

    /// Broadcasts a non-blocking `CancelPiece` command to all registered sessions.
    pub fn broadcast_cancel(&self, piece_index: u32) {
        for peer in self.peers.values() {
            let _ = peer.tx.try_send(SessionCommand::CancelPiece(piece_index));
        }
    }

    /// Sends `SessionCommand::Shutdown` to all registered sessions.
    pub async fn shutdown_all(&self) {
        for peer in self.peers.values() {
            let _ = peer.tx.send(SessionCommand::Shutdown).await;
        }
    }

    /// Returns `true` if at least one interested peer is currently choked while
    /// fewer than `max_unchoked` peers are unchoked.
    #[must_use]
    pub fn has_idle_interested_slots(&self) -> bool {
        let mut unchoked = 0usize;
        let mut choked_interested = false;
        for peer in self.peers.values() {
            if !peer.metrics.am_choking() {
                unchoked += 1;
            } else if peer.metrics.is_interested() {
                choked_interested = true;
            }
        }
        choked_interested && unchoked < self.max_unchoked
    }

    /// Evaluates which interested peers should be unchoked (top `max_unchoked` + 1 optimistic).
    ///
    /// When `advance_round` is `true` (every 10 seconds), rotates the optimistic slot every
    /// 3rd call (30 seconds). When `advance_round` is `false` (idle-slot fill), preserves the
    /// current optimistic timer cadence unless the optimistic slot became empty/uninterested.
    pub fn evaluate(&mut self, is_seeding: bool, advance_round: bool) {
        let interested = self.interested_peers_by_rate(is_seeding);
        let mut unchoked_set: HashSet<u64> = interested
            .iter()
            .take(self.max_unchoked)
            .map(|(id, _)| *id)
            .collect();

        self.update_optimistic_peer(&interested, &unchoked_set, advance_round);
        if let Some(opt_id) = self.optimistic_peer {
            unchoked_set.insert(opt_id);
        }

        self.apply_choking_decisions(&unchoked_set);
    }

    fn interested_peers_by_rate(&self, is_seeding: bool) -> Vec<(u64, u64)> {
        let mut interested: Vec<(u64, u64)> = self
            .peers
            .iter()
            .filter(|(_, p)| p.metrics.is_interested())
            .map(|(&id, p)| {
                let rate = if is_seeding {
                    p.metrics.up_rate_bps()
                } else {
                    p.metrics.down_rate_bps()
                };
                (id, rate)
            })
            .collect();

        // Sort descending by throughput, breaking ties deterministically by session id.
        interested.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        interested
    }

    fn update_optimistic_peer(
        &mut self,
        interested: &[(u64, u64)],
        regular_unchoked: &HashSet<u64>,
        advance_round: bool,
    ) {
        let optimistic_invalid = self.optimistic_peer.is_none_or(|opt_id| {
            !self
                .peers
                .get(&opt_id)
                .is_some_and(|p| p.metrics.is_interested())
        });

        let rotate_optimistic = if advance_round {
            let due = self.eval_round.is_multiple_of(3);
            self.eval_round = self.eval_round.saturating_add(1);
            due || optimistic_invalid
        } else {
            optimistic_invalid
        };

        if !rotate_optimistic {
            return;
        }

        let remaining: Vec<u64> = interested
            .iter()
            .map(|(id, _)| *id)
            .filter(|id| !regular_unchoked.contains(id))
            .collect();
        if remaining.is_empty() {
            self.optimistic_peer = None;
        } else if let Some(&chosen) =
            remaining.get(self.optimistic_cursor % remaining.len())
        {
            self.optimistic_cursor = self.optimistic_cursor.wrapping_add(1);
            self.optimistic_peer = Some(chosen);
        }
    }

    fn apply_choking_decisions(&self, unchoked_set: &HashSet<u64>) {
        for (&id, peer) in &self.peers {
            let should_unchoke =
                unchoked_set.contains(&id) && peer.metrics.is_interested();
            let should_choke = !should_unchoke;
            if peer.metrics.am_choking() != should_choke {
                let _ =
                    peer.tx.try_send(SessionCommand::SetChoking(should_choke));
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]
mod tests {
    use std::net::{IpAddr, Ipv4Addr};

    use super::*;

    fn addr(port: u16) -> SocketAddr {
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port)
    }

    #[test]
    fn unchokes_top_peers_and_rotates_optimistic_slot() {
        let mut coord = ChokeCoordinator::new(2);

        let (id1, m1, mut rx1) = coord.register(addr(1001), None);
        let (id2, m2, mut rx2) = coord.register(addr(1002), None);
        let (id3, m3, mut rx3) = coord.register(addr(1003), None);
        let (id4, m4, mut rx4) = coord.register(addr(1004), None);

        let mut initial_flags = PeerWireFlags::INITIAL;
        initial_flags.set_is_choking(false);
        initial_flags.set_is_interested(true);
        initial_flags.set_am_interested(true);
        for m in [&m1, &m2, &m3, &m4] {
            m.set_flags(initial_flags);
        }
        m1.add_downloaded(10_000);
        m2.add_downloaded(5_000);
        m3.add_downloaded(1_000);
        m4.add_downloaded(100);
        coord.sample_rates(Duration::from_secs(1));

        // Round 0: unchokes top 2 (id1, id2) + 1 optimistic (id3)
        coord.evaluate(false, true);
        assert_eq!(rx1.try_recv(), Ok(SessionCommand::SetChoking(false)));
        assert_eq!(rx2.try_recv(), Ok(SessionCommand::SetChoking(false)));
        assert_eq!(rx3.try_recv(), Ok(SessionCommand::SetChoking(false)));
        assert!(rx4.try_recv().is_err()); // stays choked

        // Simulate applied state
        let mut unchoked_flags = initial_flags;
        unchoked_flags.set_am_choking(false);
        m1.set_flags(unchoked_flags);
        m2.set_flags(unchoked_flags);
        m3.set_flags(unchoked_flags);
        m4.set_flags(initial_flags);

        // Rounds 1 & 2 keep optimistic slot (id3)
        coord.evaluate(false, true);
        coord.evaluate(false, true);
        assert!(rx3.try_recv().is_err());
        assert!(rx4.try_recv().is_err());

        // Round 3 (30s): rotates optimistic slot from id3 to id4
        coord.evaluate(false, true);
        assert_eq!(rx3.try_recv(), Ok(SessionCommand::SetChoking(true)));
        assert_eq!(rx4.try_recv(), Ok(SessionCommand::SetChoking(false)));
        assert!(coord.unregister(id1).is_some());
        let _ = (id2, id3, id4);
    }
}
