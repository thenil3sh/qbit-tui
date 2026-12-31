pub mod bitfield;
pub mod choking;
mod connection;
mod handshake;
pub mod id;
mod message;
pub mod session;

use std::net::{Ipv4Addr, SocketAddr};

pub use bitfield::Bitfield;
pub use choking::PeerWireFlags;
pub use connection::Connection;
pub use handshake::Handshake;
pub use id::PEER_ID as ID;
pub use message::*;
use serde::Deserialize;
pub(crate) use session::Error as SessionError;
pub(crate) use session::Piece;
pub use session::{CoordinatorHandles, Session as PeerSession, SessionContext};

use crate::peer::id::Id;

#[derive(Copy, Clone, Deserialize, Debug, PartialEq, Eq, Hash)]
pub struct Peer {
    pub ip: Ipv4Addr,
    pub port: u16,

    #[serde(default)]
    pub id: Option<Id>,
}

impl Peer {
    #[must_use]
    pub const fn new(ip: Ipv4Addr, port: u16) -> Self {
        Self { ip, port, id: None }
    }

    #[must_use]
    pub const fn socket_addr(&self) -> SocketAddr {
        SocketAddr::new(std::net::IpAddr::V4(self.ip), self.port)
    }

    /// Connects to this peer over TCP.
    ///
    /// # Errors
    /// Returns [`std::io::Error`] if the TCP connection fails.
    pub async fn connect(&self) -> Result<Connection, std::io::Error> {
        Connection::connect(*self).await
    }
}
