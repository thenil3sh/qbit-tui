use std::{
    collections::{HashMap, HashSet, VecDeque},
    net::SocketAddr,
    time::{Duration, Instant},
};

use crate::peer::Peer;

const MAX_BACKOFF: Duration = Duration::from_secs(300);
const MAX_PEER_RETRIES: u32 = 5;

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(super) struct QueuedPeer {
    peer: Peer,
    retries: u32,
}

#[derive(Copy, Clone, Debug)]
struct CooldownEntry {
    peer: Option<Peer>,
    until: Instant,
    retries: u32,
}

fn compute_backoff(base: Duration, retries_so_far: u32) -> Duration {
    let factor = 1u32.checked_shl(retries_so_far).unwrap_or(u32::MAX);
    base.saturating_mul(factor).min(MAX_BACKOFF)
}

/// Tracks active peer addresses, in-progress dials, candidate queue, and reconnect cooldowns.
#[derive(Default)]
pub(super) struct PeerPool {
    active_addrs: HashSet<SocketAddr>,
    outbound_active: HashMap<SocketAddr, QueuedPeer>,
    dialing_peers: HashMap<SocketAddr, QueuedPeer>,
    candidate_peers: VecDeque<QueuedPeer>,
    cooldowns: HashMap<SocketAddr, CooldownEntry>,
}

impl PeerPool {
    pub(super) fn total_slots(&self) -> usize {
        self.active_addrs.len() + self.dialing_peers.len()
    }

    pub(super) fn has_active_peers(&self) -> bool {
        !self.active_addrs.is_empty()
    }

    pub(super) fn contains_active(&self, addr: &SocketAddr) -> bool {
        self.active_addrs.contains(addr)
    }

    pub(super) fn is_known_addr(&self, addr: &SocketAddr) -> bool {
        self.active_addrs.contains(addr)
            || self.dialing_peers.contains_key(addr)
    }

    pub(super) fn enqueue_unique(&mut self, peers: Vec<Peer>) {
        let now = Instant::now();
        self.promote_matured_cooldowns(now);
        for peer in peers {
            let addr = peer.socket_addr();
            if !self.is_known_addr(&addr)
                && !self.cooldowns.contains_key(&addr)
                && !self
                    .candidate_peers
                    .iter()
                    .any(|q| q.peer.socket_addr() == addr)
            {
                self.candidate_peers
                    .push_back(QueuedPeer { peer, retries: 0 });
            }
        }
    }

    pub(super) fn pop_dialable(
        &mut self,
        max_peers: usize,
        max_dials: usize,
    ) -> Option<Peer> {
        self.pop_dialable_at(max_peers, max_dials, Instant::now())
    }

    fn pop_dialable_at(
        &mut self,
        max_peers: usize,
        max_dials: usize,
        now: Instant,
    ) -> Option<Peer> {
        self.promote_matured_cooldowns(now);

        let mut remaining = self.candidate_peers.len();
        while remaining > 0
            && self.total_slots() < max_peers
            && self.dialing_peers.len() < max_dials
        {
            remaining -= 1;
            let queued = self.candidate_peers.pop_front()?;
            let addr = queued.peer.socket_addr();
            if addr.port() == 0 || self.is_known_addr(&addr) {
                continue;
            }
            if self.cooldowns.contains_key(&addr) {
                self.candidate_peers.push_back(queued);
                continue;
            }
            self.dialing_peers.insert(addr, queued);
            return Some(queued.peer);
        }
        None
    }

    fn promote_matured_cooldowns(&mut self, now: Instant) {
        let matured: Vec<SocketAddr> = self
            .cooldowns
            .iter()
            .filter(|(_, entry)| entry.until <= now)
            .map(|(&addr, _)| addr)
            .collect();
        for addr in matured {
            if let Some(entry) = self.cooldowns.remove(&addr)
                && let Some(peer) = entry.peer
                && !self.is_known_addr(&addr)
                && !self
                    .candidate_peers
                    .iter()
                    .any(|q| q.peer.socket_addr() == addr)
            {
                self.candidate_peers.push_back(QueuedPeer {
                    peer,
                    retries: entry.retries,
                });
            }
        }
    }

    pub(super) fn mark_dial_connected(&mut self, addr: &SocketAddr) -> u32 {
        self.dialing_peers.remove(addr).map_or(0, |q| q.retries)
    }

    pub(super) fn mark_dial_failed(
        &mut self,
        addr: &SocketAddr,
        cooldown: Duration,
    ) {
        self.mark_dial_failed_at(addr, cooldown, Instant::now());
    }

    fn mark_dial_failed_at(
        &mut self,
        addr: &SocketAddr,
        cooldown: Duration,
        now: Instant,
    ) {
        if let Some(queued) = self.dialing_peers.remove(addr) {
            self.schedule_retry(queued.peer, queued.retries, cooldown, now);
        }
    }

    pub(super) fn mark_inbound_active(&mut self, addr: SocketAddr) {
        self.active_addrs.insert(addr);
    }

    pub(super) fn mark_outbound_active(&mut self, peer: Peer, retries: u32) {
        let addr = peer.socket_addr();
        self.active_addrs.insert(addr);
        self.outbound_active
            .insert(addr, QueuedPeer { peer, retries });
    }

    pub(super) fn reset_outbound_retries(&mut self, addr: &SocketAddr) {
        if let Some(queued) = self.outbound_active.get_mut(addr) {
            queued.retries = 0;
        }
    }

    pub(super) fn remove_active(
        &mut self,
        addr: &SocketAddr,
        cooldown: Option<Duration>,
    ) {
        self.remove_active_at(addr, cooldown, Instant::now());
    }

    fn remove_active_at(
        &mut self,
        addr: &SocketAddr,
        cooldown: Option<Duration>,
        now: Instant,
    ) {
        self.active_addrs.remove(addr);
        let outbound = self.outbound_active.remove(addr);
        if let (Some(dur), Some(queued)) = (cooldown, outbound) {
            self.schedule_retry(queued.peer, queued.retries, dur, now);
        }
    }

    fn schedule_retry(
        &mut self,
        peer: Peer,
        retries_so_far: u32,
        base_cooldown: Duration,
        now: Instant,
    ) {
        if retries_so_far >= MAX_PEER_RETRIES {
            return;
        }
        let backoff = compute_backoff(base_cooldown, retries_so_far);
        let until = now.checked_add(backoff).unwrap_or(now);
        let addr = peer.socket_addr();
        self.cooldowns.insert(
            addr,
            CooldownEntry {
                peer: Some(peer),
                until,
                retries: retries_so_far.saturating_add(1),
            },
        );
    }

    pub(super) fn clear_in_progress(&mut self) {
        self.dialing_peers.clear();
        self.active_addrs.clear();
        self.outbound_active.clear();
    }

    #[cfg(test)]
    pub(super) fn push_candidate_for_test(&mut self, peer: Peer) {
        self.candidate_peers
            .push_back(QueuedPeer { peer, retries: 0 });
    }

    #[cfg(test)]
    pub(super) fn insert_cooldown_for_test(
        &mut self,
        addr: SocketAddr,
        until: Instant,
    ) {
        self.cooldowns.insert(
            addr,
            CooldownEntry {
                peer: None,
                until,
                retries: 0,
            },
        );
    }

    #[cfg(test)]
    pub(super) const fn candidate_peers_for_test(
        &self,
    ) -> &VecDeque<QueuedPeer> {
        &self.candidate_peers
    }

    #[cfg(test)]
    pub(super) fn is_dialing_for_test(&self, addr: &SocketAddr) -> bool {
        self.dialing_peers.contains_key(addr)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use std::net::Ipv4Addr;

    use super::*;

    #[test]
    fn failed_dial_requeues_with_capped_exponential_backoff_and_max_retries() {
        let mut pool = PeerPool::default();
        let peer = Peer::new(Ipv4Addr::LOCALHOST, 6881);
        let addr = peer.socket_addr();
        let base = Duration::from_secs(60);
        let t0 = Instant::now();

        pool.enqueue_unique(vec![peer]);

        // Expected backoffs across 5 failures: 60s, 120s, 240s, 300s (capped), 300s (capped)
        let expected_waits = [60u64, 120, 240, 300, 300];
        let mut now = t0;

        for secs in expected_waits {
            assert_eq!(pool.pop_dialable_at(4, 4, now), Some(peer));
            pool.mark_dial_failed_at(&addr, base, now);

            // Duplicate tracker announce during cooldown must not bypass backoff.
            pool.enqueue_unique(vec![peer]);
            let before_expiry = now + Duration::from_secs(secs - 1);
            assert_eq!(pool.pop_dialable_at(4, 4, before_expiry), None);

            now += Duration::from_secs(secs);
        }

        // 6th dial attempt (final retry) fails -> dropped once MAX_PEER_RETRIES reached.
        assert_eq!(pool.pop_dialable_at(4, 4, now), Some(peer));
        pool.mark_dial_failed_at(&addr, base, now);
        assert_eq!(
            pool.pop_dialable_at(4, 4, now + Duration::from_secs(600)),
            None
        );

        // Fresh tracker announce can re-admit the peer with reset retries.
        pool.enqueue_unique(vec![peer]);
        assert_eq!(pool.pop_dialable_at(4, 4, now), Some(peer));
    }

    #[test]
    fn outbound_disconnect_requeues_while_inbound_ephemeral_is_not_redialed() {
        let mut pool = PeerPool::default();
        let outbound_peer = Peer::new(Ipv4Addr::LOCALHOST, 6881);
        let outbound_addr = outbound_peer.socket_addr();
        let inbound_addr =
            SocketAddr::new(std::net::IpAddr::V4(Ipv4Addr::LOCALHOST), 55123);
        let t0 = Instant::now();

        pool.enqueue_unique(vec![outbound_peer]);
        assert_eq!(pool.pop_dialable_at(4, 4, t0), Some(outbound_peer));
        let retries = pool.mark_dial_connected(&outbound_addr);
        pool.mark_outbound_active(outbound_peer, retries);

        pool.mark_inbound_active(inbound_addr);

        let cooldown = Duration::from_secs(15);
        pool.remove_active_at(&outbound_addr, Some(cooldown), t0);
        pool.remove_active_at(&inbound_addr, Some(cooldown), t0);

        // Before cooldown expires, neither is dialed.
        assert_eq!(
            pool.pop_dialable_at(4, 4, t0 + Duration::from_secs(14)),
            None
        );
        // After cooldown expires, only the outbound peer is re-queued.
        let later = t0 + Duration::from_secs(15);
        assert_eq!(pool.pop_dialable_at(4, 4, later), Some(outbound_peer));
        assert_eq!(pool.pop_dialable_at(4, 4, later), None);
    }

    #[test]
    fn reset_outbound_retries_restores_initial_backoff_budget() {
        let mut pool = PeerPool::default();
        let peer = Peer::new(Ipv4Addr::LOCALHOST, 6881);
        let addr = peer.socket_addr();
        let base = Duration::from_secs(15);
        let t0 = Instant::now();

        pool.enqueue_unique(vec![peer]);
        assert_eq!(pool.pop_dialable_at(4, 4, t0), Some(peer));
        pool.mark_dial_failed_at(&addr, base, t0);

        let t1 = t0 + Duration::from_secs(15);
        assert_eq!(pool.pop_dialable_at(4, 4, t1), Some(peer));
        let retries = pool.mark_dial_connected(&addr);
        assert_eq!(retries, 1);
        pool.mark_outbound_active(peer, retries);

        // Healthy session resets retries back to 0 so disconnect uses base cooldown (15s).
        pool.reset_outbound_retries(&addr);
        pool.remove_active_at(&addr, Some(base), t1);
        assert_eq!(
            pool.pop_dialable_at(4, 4, t1 + Duration::from_secs(14)),
            None
        );
        assert_eq!(
            pool.pop_dialable_at(4, 4, t1 + Duration::from_secs(15)),
            Some(peer)
        );
    }
}
