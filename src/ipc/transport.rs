//! Cross-platform datagram socket abstractions (`UnixDatagram` on Unix, `UdpSocket` fallback).

use std::{
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
};

#[cfg(unix)]
use std::path::PathBuf;

use tokio::net::UdpSocket;
#[cfg(unix)]
use tokio::net::UnixDatagram;

use crate::ipc::{IpcEndpoint, Result};

/// Result of attempting to transmit a datagram to the peer endpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SendOutcome {
    /// Datagram was handed to the kernel socket buffer (`usize` bytes sent).
    Sent(usize),
    /// Peer socket is not bound or closed (`ENOENT`, `ECONNREFUSED`, `ECONNRESET`).
    Disconnected,
    /// Socket send buffer is temporarily full (`EAGAIN` / `EWOULDBLOCK`).
    WouldBlock,
}

enum ListenerInner {
    #[cfg(unix)]
    Unix {
        socket: UnixDatagram,
        path: PathBuf,
    },
    Udp(UdpSocket),
}

#[cfg(unix)]
impl Drop for ListenerInner {
    fn drop(&mut self) {
        if let Self::Unix { path, .. } = self {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// Bound datagram socket receiving commands (in `qbitd`) or events (in `qbit-tui`).
///
/// Automatically cleans up the bound Unix socket file on drop when using `UnixDatagram`.
pub struct DatagramListener {
    inner: ListenerInner,
}

impl DatagramListener {
    /// Binds a datagram listener at `endpoint`, creating parent directories and
    /// removing any stale socket file on Unix.
    ///
    /// # Errors
    /// Returns [`crate::ipc::Error::Io`] if directory creation or socket binding fails.
    pub async fn bind(endpoint: &IpcEndpoint) -> Result<Self> {
        match endpoint {
            #[cfg(unix)]
            IpcEndpoint::Unix(path) => {
                if let Some(parent) = path.parent()
                    && !parent.as_os_str().is_empty()
                {
                    tokio::fs::create_dir_all(parent).await?;
                }
                let _ = tokio::fs::remove_file(path).await;
                let socket = UnixDatagram::bind(path)?;
                Ok(Self {
                    inner: ListenerInner::Unix {
                        socket,
                        path: path.clone(),
                    },
                })
            }
            IpcEndpoint::Udp(addr) => {
                let socket = UdpSocket::bind(addr).await?;
                Ok(Self {
                    inner: ListenerInner::Udp(socket),
                })
            }
        }
    }

    /// Returns the actual bound [`IpcEndpoint`] (resolving ephemeral `:0` UDP ports).
    ///
    /// # Errors
    /// Returns [`crate::ipc::Error::Io`] if querying `local_addr` fails.
    pub fn local_endpoint(&self) -> Result<IpcEndpoint> {
        match &self.inner {
            #[cfg(unix)]
            ListenerInner::Unix { path, .. } => {
                Ok(IpcEndpoint::Unix(path.clone()))
            }
            ListenerInner::Udp(sock) => {
                Ok(IpcEndpoint::Udp(sock.local_addr()?))
            }
        }
    }

    /// Receives a single datagram into `buf`, returning the number of bytes read.
    ///
    /// # Errors
    /// Returns [`crate::ipc::Error::Io`] if reading from the socket fails.
    pub async fn recv(&self, buf: &mut [u8]) -> Result<usize> {
        let n = match &self.inner {
            #[cfg(unix)]
            ListenerInner::Unix { socket, .. } => socket.recv(buf).await?,
            ListenerInner::Udp(socket) => socket.recv(buf).await?,
        };
        Ok(n)
    }
}

enum SenderInner {
    #[cfg(unix)]
    Unix {
        socket: UnixDatagram,
        target: PathBuf,
    },
    Udp(UdpSocket),
}

/// Unbound datagram sender targeting a remote [`IpcEndpoint`].
pub struct DatagramSender {
    inner: SenderInner,
    target: IpcEndpoint,
}

impl DatagramSender {
    /// Creates an unbound datagram sender targeting `target`.
    ///
    /// # Errors
    /// Returns [`crate::ipc::Error::Io`] if creating or binding the local unbound socket fails.
    pub async fn unbound_for(target: &IpcEndpoint) -> Result<Self> {
        let inner = match target {
            #[cfg(unix)]
            IpcEndpoint::Unix(path) => SenderInner::Unix {
                socket: UnixDatagram::unbound()?,
                target: path.clone(),
            },
            IpcEndpoint::Udp(addr) => {
                let bind_ip: IpAddr =
                    match (addr.is_ipv6(), addr.ip().is_loopback()) {
                        (true, true) => IpAddr::V6(Ipv6Addr::LOCALHOST),
                        (true, false) => IpAddr::V6(Ipv6Addr::UNSPECIFIED),
                        (false, true) => IpAddr::V4(Ipv4Addr::LOCALHOST),
                        (false, false) => IpAddr::V4(Ipv4Addr::UNSPECIFIED),
                    };
                let socket =
                    UdpSocket::bind(SocketAddr::new(bind_ip, 0)).await?;
                socket.connect(*addr).await?;
                SenderInner::Udp(socket)
            }
        };
        Ok(Self {
            inner,
            target: target.clone(),
        })
    }

    /// Returns the configured destination [`IpcEndpoint`].
    #[must_use]
    pub const fn target(&self) -> &IpcEndpoint {
        &self.target
    }

    /// Drains queued asynchronous UDP ICMP errors so a newly re-attached peer
    /// is not detached by stale errors from an earlier socket instance.
    pub async fn clear_pending_errors(&self) {
        if let SenderInner::Udp(socket) = &self.inner {
            for _ in 0..8 {
                if !probe_udp_disconnect(socket).await {
                    break;
                }
            }
        }
    }

    /// Sends `bytes` to the configured target endpoint, classifying disconnected-peer
    /// errors (`ENOENT`, `ECONNREFUSED`, `ECONNRESET`) into [`SendOutcome::Disconnected`].
    ///
    /// # Errors
    /// Returns [`crate::ipc::Error::Io`] on unexpected OS socket errors (e.g. `EMSGSIZE`).
    pub async fn send(&self, bytes: &[u8]) -> Result<SendOutcome> {
        let io_res = match &self.inner {
            #[cfg(unix)]
            SenderInner::Unix { socket, target } => {
                socket.send_to(bytes, target).await
            }
            SenderInner::Udp(socket) => {
                // On Winsock2, UDP ICMP Port Unreachable surfaces as WSAECONNRESET
                // on `recv` rather than `send`; poll non-blockingly before sending.
                if probe_udp_disconnect(socket).await {
                    return Ok(SendOutcome::Disconnected);
                }
                socket.send(bytes).await
            }
        };

        match io_res {
            Ok(n) => Ok(SendOutcome::Sent(n)),
            Err(err) if is_disconnected_kind(err.kind()) => {
                Ok(SendOutcome::Disconnected)
            }
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                Ok(SendOutcome::WouldBlock)
            }
            Err(err) => Err(err.into()),
        }
    }
}

async fn probe_udp_disconnect(socket: &UdpSocket) -> bool {
    let mut scratch = [0u8; 1];
    let mut recv_fut = std::pin::pin!(socket.recv(&mut scratch));
    std::future::poll_fn(|cx| {
        match std::future::Future::poll(recv_fut.as_mut(), cx) {
            std::task::Poll::Ready(Err(err)) => {
                std::task::Poll::Ready(is_disconnected_kind(err.kind()))
            }
            std::task::Poll::Ready(Ok(_)) | std::task::Poll::Pending => {
                std::task::Poll::Ready(false)
            }
        }
    })
    .await
}

const fn is_disconnected_kind(kind: io::ErrorKind) -> bool {
    matches!(
        kind,
        io::ErrorKind::NotFound
            | io::ErrorKind::ConnectionRefused
            | io::ErrorKind::ConnectionReset
    )
}
