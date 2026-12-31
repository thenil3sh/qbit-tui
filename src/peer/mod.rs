//! BEP-3 peer wire protocol, bitfields, choking coordination, and sessions.

/// Compact MSB-first piece availability bitfields.
pub mod bitfield;
/// Tit-for-tat choking coordinator and lock-free peer metrics.
pub mod choking;
mod connection;
mod handshake;
/// Peer ID generation and formatting.
pub mod id;
mod message;
/// Peer wire session state machine and event loop.
pub mod session;

use std::net::{IpAddr, SocketAddr};

pub use bitfield::Bitfield;
pub use choking::PeerWireFlags;
pub use connection::{Connection, MAX_FRAME_LEN};
pub use handshake::Handshake;
pub use id::PEER_ID as ID;
pub use message::*;
use serde::Deserialize;
pub(crate) use session::Error as SessionError;
pub(crate) use session::Piece;
pub use session::{CoordinatorHandles, Session as PeerSession, SessionContext};

use crate::peer::id::Id;

/// Remote `BitTorrent` peer endpoint and optional 20-byte peer ID.
#[derive(Copy, Clone, Deserialize, Debug, PartialEq, Eq, Hash)]
pub struct Peer {
    /// IPv4 or IPv6 address of the peer.
    pub ip: IpAddr,
    /// TCP port of the peer.
    pub port: u16,

    /// Optional 20-byte peer ID learned from tracker or handshake.
    #[serde(default)]
    pub id: Option<Id>,
}

impl Peer {
    /// Creates a new [`Peer`] from an IPv4 or IPv6 address without a known peer ID.
    #[must_use]
    pub fn new(ip: impl Into<IpAddr>, port: u16) -> Self {
        Self {
            ip: ip.into(),
            port,
            id: None,
        }
    }

    /// Creates a new [`Peer`] from a [`SocketAddr`] without a known peer ID.
    #[must_use]
    pub const fn from_socket_addr(addr: SocketAddr) -> Self {
        Self {
            ip: addr.ip(),
            port: addr.port(),
            id: None,
        }
    }

    /// Returns the peer's [`SocketAddr`].
    #[must_use]
    pub const fn socket_addr(&self) -> SocketAddr {
        SocketAddr::new(self.ip, self.port)
    }

    /// Connects to this peer over TCP.
    ///
    /// # Errors
    /// Returns [`std::io::Error`] if the TCP connection fails.
    pub async fn connect(&self) -> Result<Connection, std::io::Error> {
        Connection::connect(*self).await
    }
}
