use std::time::Duration;

use bytes::BytesMut;
use tokio::{
    io::{self, AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    time::timeout,
};
use tracing::trace;

use crate::{
    peer::{Handshake, Id, Message, Peer, session},
    torrent::InfoHash,
};

/// Upper bound on peer wire message length (`1 MiB`) to prevent remote OOM `DoS`.
pub const MAX_FRAME_LEN: u32 = 1024 * 1024;
const IO_TIMEOUT: Duration = Duration::from_secs(120);
const INITIAL_READ_BUF_CAP: usize = 32 * 1024;

/// Cancel-safe framed TCP connection to a single [`Peer`].
#[derive(Debug)]
pub struct Connection {
    pub(crate) peer: Peer,
    stream: TcpStream,
    read_buf: BytesMut,
}

impl Connection {
    /// Connects to `peer` over TCP.
    ///
    /// # Errors
    /// Returns [`io::Error`] if the TCP connection fails.
    pub async fn connect(peer: Peer) -> io::Result<Self> {
        let stream = TcpStream::connect(peer.socket_addr()).await?;
        let _ = stream.set_nodelay(true);

        Ok(Self {
            peer,
            stream,
            read_buf: BytesMut::with_capacity(INITIAL_READ_BUF_CAP),
        })
    }

    /// Wraps an already-accepted [`TcpStream`] (e.g. from the inbound listener).
    #[must_use]
    pub fn from_stream(peer: Peer, stream: TcpStream) -> Self {
        let _ = stream.set_nodelay(true);
        Self {
            peer,
            stream,
            read_buf: BytesMut::with_capacity(INITIAL_READ_BUF_CAP),
        }
    }

    /// Performs an outbound `BitTorrent` handshake and validates the peer's response.
    ///
    /// # Errors
    /// Returns [`io::Error`] on network failure, timeout, or handshake mismatch.
    pub async fn handshake(&mut self, handshake: Handshake) -> io::Result<()> {
        timeout(IO_TIMEOUT, self.stream.write_all(handshake.bytes()))
            .await
            .map_err(|_| {
                io::Error::new(
                    io::ErrorKind::TimedOut,
                    "handshake write timed out",
                )
            })??;

        let mut response_buffer = [0u8; 68];
        timeout(IO_TIMEOUT, self.stream.read_exact(&mut response_buffer))
            .await
            .map_err(|_| {
                io::Error::new(
                    io::ErrorKind::TimedOut,
                    "handshake read timed out",
                )
            })??;

        let remote_peer_id = handshake.validate_response(&response_buffer)?;
        self.peer.id = Some(Id::from(remote_peer_id));
        Ok(())
    }

    /// Reads an incoming 68-byte handshake from a newly accepted inbound connection.
    ///
    /// # Errors
    /// Returns [`io::Error`] on network failure, timeout, or malformed protocol header.
    pub async fn read_inbound_handshake(
        &mut self,
    ) -> io::Result<(InfoHash, [u8; 20])> {
        let mut buffer = [0u8; 68];
        timeout(Duration::from_secs(15), self.stream.read_exact(&mut buffer))
            .await
            .map_err(|_| {
                io::Error::new(
                    io::ErrorKind::TimedOut,
                    "inbound handshake timed out",
                )
            })??;
        let (info_hash, remote_id) = Handshake::parse(&buffer)?;
        self.peer.id = Some(Id::from(remote_id));
        Ok((info_hash, remote_id))
    }

    /// Sends our 68-byte handshake on an accepted inbound connection.
    ///
    /// # Errors
    /// Returns [`io::Error`] on network failure or timeout.
    pub async fn send_handshake(
        &mut self,
        handshake: &Handshake,
    ) -> io::Result<()> {
        timeout(
            Duration::from_secs(15),
            self.stream.write_all(handshake.bytes()),
        )
        .await
        .map_err(|_| {
            io::Error::new(
                io::ErrorKind::TimedOut,
                "inbound handshake write timed out",
            )
        })??;
        Ok(())
    }

    /// Reads and decodes the next peer wire message, enforcing [`MAX_FRAME_LEN`].
    ///
    /// This method is cancel-safe: partial reads remain buffered in `read_buf` if
    /// dropped inside a `tokio::select!` branch. Inactivity timeouts are enforced
    /// by the owning session loop so keepalive writes do not reset read deadlines.
    ///
    /// # Errors
    /// Returns [`io::Error`] on EOF, oversized frame, or invalid message syntax.
    pub async fn read_message(&mut self) -> io::Result<Message> {
        loop {
            if let Some(message) = self.try_decode_frame()? {
                trace!(peer = %self.peer.ip, ?message, "received peer message");
                return Ok(message);
            }

            if self.read_buf.capacity() - self.read_buf.len() < 4096 {
                self.read_buf.reserve(8192);
            }
            let n = self.stream.read_buf(&mut self.read_buf).await?;
            if n == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "peer closed connection before completing frame",
                ));
            }
        }
    }

    fn try_decode_frame(&mut self) -> io::Result<Option<Message>> {
        let Some(prefix) = self.read_buf.get(0..4) else {
            return Ok(None);
        };
        let len_arr: [u8; 4] = prefix.try_into().map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidData, "invalid frame prefix")
        })?;
        let length = u32::from_be_bytes(len_arr);

        if length == 0 {
            let _ = self.read_buf.split_to(4);
            return Ok(Some(Message::KeepAlive));
        }
        if length > MAX_FRAME_LEN {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "peer frame length {length} exceeds maximum {MAX_FRAME_LEN}"
                ),
            ));
        }

        let payload_total = usize::try_from(length).map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidData, "invalid frame length")
        })?;
        let total_frame_bytes =
            4usize.checked_add(payload_total).ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "frame length overflow",
                )
            })?;

        if self.read_buf.len() < total_frame_bytes {
            self.read_buf
                .reserve(total_frame_bytes - self.read_buf.len());
            return Ok(None);
        }

        let mut frame = self.read_buf.split_to(total_frame_bytes).freeze();
        let _ = frame.split_to(4);
        let id = *frame.first().ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidData, "missing message id")
        })?;
        let payload = frame.slice(1..);
        Message::decode(id, payload).map(Some)
    }

    /// Writes the encoded message to the TCP stream.
    ///
    /// # Errors
    /// Returns [`session::Error`] if writing or timing out fails.
    pub(crate) async fn send(
        &mut self,
        message: Message,
    ) -> session::Result<()> {
        let encoded = message.encode();
        timeout(IO_TIMEOUT, self.stream.write_all(&encoded))
            .await
            .map_err(|_| {
                io::Error::new(
                    io::ErrorKind::TimedOut,
                    "message write timed out",
                )
            })??;
        trace!(peer = %self.peer.ip, ?message, "sent peer message");
        Ok(())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]
mod tests {
    use bytes::Bytes;
    use std::net::{Ipv4Addr, Ipv6Addr};
    use tokio::net::TcpListener;

    use super::*;

    #[tokio::test]
    async fn rejects_oversized_frame_without_allocating() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let bogus_len = MAX_FRAME_LEN + 1;
            sock.write_all(&bogus_len.to_be_bytes()).await.unwrap();
        });

        let peer = Peer::new(Ipv4Addr::LOCALHOST, addr.port());
        let mut conn = Connection::connect(peer).await.unwrap();
        let err = conn.read_message().await.unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn read_message_is_cancel_safe_across_select_cancellation() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let msg = Message::Piece {
            index: 2,
            offset: 0,
            data: Bytes::from(vec![0xCD; 16_384]),
        };
        let encoded = msg.encode();
        let split_at = encoded.len() / 2;

        let (notify_tx, notify_rx) = tokio::sync::oneshot::channel::<()>();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            // Send only the first half of a large Piece frame
            sock.write_all(&encoded[..split_at]).await.unwrap();
            sock.flush().await.unwrap();
            let _ = notify_rx.await;
            // Send the remaining half after read_message was cancelled mid-frame
            sock.write_all(&encoded[split_at..]).await.unwrap();
            sock.flush().await.unwrap();
        });

        let peer = Peer::new(Ipv4Addr::LOCALHOST, addr.port());
        let mut conn = Connection::connect(peer).await.unwrap();

        // Start read_message inside select!, then cancel it after 30ms once partial bytes arrived
        let mut completed_early = false;
        tokio::select! {
            _res = conn.read_message() => {
                completed_early = true;
            }
            () = tokio::time::sleep(Duration::from_millis(30)) => {}
        }
        assert!(
            !completed_early,
            "read_message completed before second half was sent"
        );

        let _ = notify_tx.send(());
        let decoded = conn.read_message().await.unwrap();
        assert_eq!(decoded, msg);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn handshake_rejects_mismatched_info_hash_over_loopback() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let expected = InfoHash::from([0x11; 20]);
        let wrong = InfoHash::from([0x22; 20]);

        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 68];
            sock.read_exact(&mut buf).await.unwrap();
            let reply = Handshake::new(&wrong);
            sock.write_all(reply.bytes()).await.unwrap();
        });

        let peer = Peer::new(Ipv4Addr::LOCALHOST, addr.port());
        let mut conn = Connection::connect(peer).await.unwrap();
        let err = conn.handshake(Handshake::new(&expected)).await.unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn handshake_accepts_valid_peer_and_records_id() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let hash = InfoHash::from([0xAB; 20]);

        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 68];
            sock.read_exact(&mut buf).await.unwrap();
            let mut reply = *Handshake::new(&hash).bytes();
            reply[48..68].copy_from_slice(b"-PEER01-abcdefghijkl");
            sock.write_all(&reply).await.unwrap();
        });

        let peer = Peer::new(Ipv4Addr::LOCALHOST, addr.port());
        let mut conn = Connection::connect(peer).await.unwrap();
        conn.handshake(Handshake::new(&hash)).await.unwrap();
        assert_eq!(
            conn.peer.id.map(|id| *id.as_bytes()),
            Some(*b"-PEER01-abcdefghijkl")
        );
        server.await.unwrap();
    }

    #[tokio::test]
    async fn connects_and_handshakes_over_ipv6_loopback() {
        let Ok(listener) = TcpListener::bind("[::1]:0").await else {
            return;
        };
        let addr = listener.local_addr().unwrap();
        let hash = InfoHash::from([0xCD; 20]);

        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 68];
            sock.read_exact(&mut buf).await.unwrap();
            let mut reply = *Handshake::new(&hash).bytes();
            reply[48..68].copy_from_slice(b"-PEER06-abcdefghijkl");
            sock.write_all(&reply).await.unwrap();
        });

        let peer = Peer::new(Ipv6Addr::LOCALHOST, addr.port());
        let mut conn = Connection::connect(peer).await.unwrap();
        conn.handshake(Handshake::new(&hash)).await.unwrap();
        assert_eq!(
            conn.peer.id.map(|id| *id.as_bytes()),
            Some(*b"-PEER06-abcdefghijkl")
        );
        server.await.unwrap();
    }
}
