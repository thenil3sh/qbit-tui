use std::{
    collections::{HashMap, HashSet, VecDeque},
    net::SocketAddr,
    time::{Duration, Instant},
};

use crate::peer::Peer;

/// Tracks active peer addresses, in-progress dials, candidate queue, and reconnect cooldowns.
#[derive(Default)]
pub(super) struct PeerPool {
    active_addrs: HashSet<SocketAddr>,
    dialing_addrs: HashSet<SocketAddr>,
    candidate_peers: VecDeque<Peer>,
    cooldowns: HashMap<SocketAddr, Instant>,
}

impl PeerPool {
    pub(super) fn total_slots(&self) -> usize {
        self.active_addrs.len() + self.dialing_addrs.len()
    }

    pub(super) fn has_active_peers(&self) -> bool {
        !self.active_addrs.is_empty()
    }

    pub(super) fn contains_active(&self, addr: &SocketAddr) -> bool {
        self.active_addrs.contains(addr)
    }

    pub(super) fn is_known_addr(&self, addr: &SocketAddr) -> bool {
        self.active_addrs.contains(addr) || self.dialing_addrs.contains(addr)
    }

    pub(super) fn enqueue_unique(&mut self, peers: Vec<Peer>) {
        for peer in peers {
            let addr = peer.socket_addr();
            if !self.is_known_addr(&addr)
                && !self.candidate_peers.iter().any(|p| p.socket_addr() == addr)
            {
                self.candidate_peers.push_back(peer);
            }
        }
    }

    pub(super) fn pop_dialable(
        &mut self,
        max_peers: usize,
        max_dials: usize,
    ) -> Option<Peer> {
        let now = Instant::now();
        self.cooldowns.retain(|_, until| *until > now);

        let mut remaining = self.candidate_peers.len();
        while remaining > 0
            && self.total_slots() < max_peers
            && self.dialing_addrs.len() < max_dials
        {
            remaining -= 1;
            let peer = self.candidate_peers.pop_front()?;
            let addr = peer.socket_addr();
            if addr.port() == 0 || self.is_known_addr(&addr) {
                continue;
            }
            if self.cooldowns.contains_key(&addr) {
                self.candidate_peers.push_back(peer);
                continue;
            }
            self.dialing_addrs.insert(addr);
            return Some(peer);
        }
        None
    }

    pub(super) fn mark_dial_connected(&mut self, addr: &SocketAddr) {
        self.dialing_addrs.remove(addr);
    }

    pub(super) fn mark_dial_failed(
        &mut self,
        addr: &SocketAddr,
        cooldown: Duration,
    ) {
        self.dialing_addrs.remove(addr);
        self.cooldowns.insert(*addr, Instant::now() + cooldown);
    }

    pub(super) fn mark_inbound_active(&mut self, addr: SocketAddr) {
        self.active_addrs.insert(addr);
    }

    pub(super) fn remove_active(
        &mut self,
        addr: &SocketAddr,
        cooldown: Option<Duration>,
    ) {
        self.active_addrs.remove(addr);
        if let Some(dur) = cooldown {
            self.cooldowns.insert(*addr, Instant::now() + dur);
        }
    }

    pub(super) fn clear_in_progress(&mut self) {
        self.dialing_addrs.clear();
        self.active_addrs.clear();
    }

    #[cfg(test)]
    pub(super) fn push_candidate_for_test(&mut self, peer: Peer) {
        self.candidate_peers.push_back(peer);
    }

    #[cfg(test)]
    pub(super) fn insert_cooldown_for_test(
        &mut self,
        addr: SocketAddr,
        until: Instant,
    ) {
        self.cooldowns.insert(addr, until);
    }

    #[cfg(test)]
    pub(super) const fn candidate_peers_for_test(&self) -> &VecDeque<Peer> {
        &self.candidate_peers
    }

    #[cfg(test)]
    pub(super) fn is_dialing_for_test(&self, addr: &SocketAddr) -> bool {
        self.dialing_addrs.contains(addr)
    }
}
