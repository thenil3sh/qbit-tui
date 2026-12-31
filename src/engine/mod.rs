use std::{
    collections::HashMap, net::SocketAddr, path::Path, sync::Arc,
    time::Duration,
};

use tokio::{
    net::TcpListener,
    sync::{mpsc, oneshot, watch},
    task::JoinHandle,
    time::{MissedTickBehavior, timeout},
};
use tracing::{debug, info, warn};

mod actor;
/// Engine runtime configuration.
pub mod config;
/// Engine-level error types.
pub mod error;
/// Live telemetry snapshot models.
pub mod snapshot;

pub use config::EngineConfig;
pub use error::{Error, Result};
pub use snapshot::{
    ClientSnapshot, FileSnapshot, PeerSnapshot, PieceVisualState,
    TorrentSnapshot, TorrentStatus,
};

use crate::{
    engine::actor::{ActorCommand, TorrentActor, TorrentActorArgs},
    peer::{Connection, Handshake, Peer, id::Id as PeerId},
    torrent::{FileLayout, InfoHash, Metadata, State, info::NormalisedInfo},
};

enum EngineCommand {
    AddTorrent {
        metadata: Box<Metadata>,
        reply: oneshot::Sender<Result<InfoHash>>,
    },
    Pause {
        info_hash: InfoHash,
        reply: oneshot::Sender<Result<()>>,
    },
    Resume {
        info_hash: InfoHash,
        reply: oneshot::Sender<Result<()>>,
    },
    Recheck {
        info_hash: InfoHash,
        reply: oneshot::Sender<Result<()>>,
    },
    Shutdown {
        reply: oneshot::Sender<()>,
    },
}

struct ManagedTorrent {
    cmd_tx: mpsc::Sender<ActorCommand>,
    snap_rx: watch::Receiver<TorrentSnapshot>,
    handle: JoinHandle<()>,
}

/// Asynchronous handle for controlling the `BitTorrent` [`Engine`] and subscribing to telemetry.
#[derive(Clone)]
pub struct EngineHandle {
    cmd_tx: mpsc::Sender<EngineCommand>,
    snapshot_rx: watch::Receiver<ClientSnapshot>,
    listen_port: u16,
}

impl EngineHandle {
    /// Returns the TCP listen port bound by the engine.
    #[must_use]
    pub const fn listen_port(&self) -> u16 {
        self.listen_port
    }

    /// Subscribes to live [`ClientSnapshot`] updates via a `watch` channel.
    #[must_use]
    pub fn subscribe(&self) -> watch::Receiver<ClientSnapshot> {
        self.snapshot_rx.clone()
    }

    /// Returns a cloned copy of the most recent [`ClientSnapshot`].
    #[must_use]
    pub fn snapshot(&self) -> ClientSnapshot {
        self.snapshot_rx.borrow().clone()
    }

    /// Loads a `.torrent` file from `path` and registers it with the engine.
    ///
    /// # Errors
    /// Returns [`Error`] if parsing the `.torrent` fails or the engine has shut down.
    pub async fn add_torrent_file(
        &self,
        path: impl AsRef<Path>,
    ) -> Result<InfoHash> {
        let metadata = Metadata::from_file_async(path.as_ref()).await?;
        self.add_metadata(metadata).await
    }

    /// Registers parsed [`Metadata`] with the engine.
    ///
    /// # Errors
    /// Returns [`Error`] if torrent invariants fail, the torrent already exists, or the engine stopped.
    pub async fn add_metadata(&self, metadata: Metadata) -> Result<InfoHash> {
        let (reply, rx) = oneshot::channel();
        self.cmd_tx
            .send(EngineCommand::AddTorrent {
                metadata: Box::new(metadata),
                reply,
            })
            .await
            .map_err(|_| Error::Closed)?;
        rx.await.map_err(|_| Error::Closed)?
    }

    /// Pauses an active torrent.
    ///
    /// # Errors
    /// Returns [`Error::NotFound`] if the torrent is unknown or [`Error::Closed`] if stopped.
    pub async fn pause(&self, info_hash: InfoHash) -> Result<()> {
        let (reply, rx) = oneshot::channel();
        self.cmd_tx
            .send(EngineCommand::Pause { info_hash, reply })
            .await
            .map_err(|_| Error::Closed)?;
        rx.await.map_err(|_| Error::Closed)?
    }

    /// Resumes a paused torrent.
    ///
    /// # Errors
    /// Returns [`Error::NotFound`] if the torrent is unknown or [`Error::Closed`] if stopped.
    pub async fn resume(&self, info_hash: InfoHash) -> Result<()> {
        let (reply, rx) = oneshot::channel();
        self.cmd_tx
            .send(EngineCommand::Resume { info_hash, reply })
            .await
            .map_err(|_| Error::Closed)?;
        rx.await.map_err(|_| Error::Closed)?
    }

    /// Triggers a full disk SHA-1 recheck for a torrent.
    ///
    /// # Errors
    /// Returns [`Error::NotFound`] if the torrent is unknown or [`Error::Closed`] if stopped.
    pub async fn recheck(&self, info_hash: InfoHash) -> Result<()> {
        let (reply, rx) = oneshot::channel();
        self.cmd_tx
            .send(EngineCommand::Recheck { info_hash, reply })
            .await
            .map_err(|_| Error::Closed)?;
        rx.await.map_err(|_| Error::Closed)?
    }

    /// Gracefully shuts down all torrents, sends `stopped` tracker announcements,
    /// flushes `state.cbor`, and stops the listener.
    pub async fn shutdown(&self) {
        let (reply, rx) = oneshot::channel();
        if self
            .cmd_tx
            .send(EngineCommand::Shutdown { reply })
            .await
            .is_ok()
        {
            let _ = rx.await;
        }
    }
}

/// Top-level `BitTorrent` multi-torrent engine entrypoint.
pub struct Engine;

impl Engine {
    /// Starts the `BitTorrent` engine, binding the inbound TCP peer listener and returning
    /// an [`EngineHandle`] for torrent control and live telemetry.
    ///
    /// # Errors
    /// Returns [`Error::Io`] if binding both the configured port and ephemeral fallback port fails.
    pub async fn start(config: EngineConfig) -> Result<EngineHandle> {
        let listener = match TcpListener::bind(("0.0.0.0", config.listen_port))
            .await
        {
            Ok(l) => l,
            Err(err) if config.listen_port != 0 => {
                warn!(
                    port = config.listen_port,
                    error = %err,
                    "requested listen port unavailable; falling back to ephemeral port"
                );
                TcpListener::bind(("0.0.0.0", 0)).await?
            }
            Err(err) => return Err(err.into()),
        };

        let listen_port = listener.local_addr()?.port();
        info!(listen_port, output_dir = %config.output_dir.display(), "qbit engine listening");

        let (cmd_tx, cmd_rx) = mpsc::channel(32);
        let (snapshot_tx, snapshot_rx) = watch::channel(ClientSnapshot {
            listen_port,
            torrents: Vec::new(),
            total_down_bps: 0,
            total_up_bps: 0,
        });

        let runtime = EngineRuntime {
            config,
            peer_id: PeerId::generate(),
            listen_port,
            listener,
            cmd_rx,
            snapshot_tx,
            torrents: HashMap::new(),
            order: Vec::new(),
        };
        tokio::spawn(runtime.run());

        Ok(EngineHandle {
            cmd_tx,
            snapshot_rx,
            listen_port,
        })
    }
}

struct EngineRuntime {
    config: EngineConfig,
    peer_id: PeerId,
    listen_port: u16,
    listener: TcpListener,
    cmd_rx: mpsc::Receiver<EngineCommand>,
    snapshot_tx: watch::Sender<ClientSnapshot>,
    torrents: HashMap<InfoHash, ManagedTorrent>,
    order: Vec<InfoHash>,
}

impl EngineRuntime {
    async fn run(mut self) {
        let (inbound_tx, mut inbound_rx) =
            mpsc::channel::<(InfoHash, Connection)>(32);
        let mut snap_tick = tokio::time::interval(Duration::from_millis(250));
        snap_tick.set_missed_tick_behavior(MissedTickBehavior::Skip);

        loop {
            tokio::select! {
                cmd = self.cmd_rx.recv() => {
                    match cmd {
                        Some(EngineCommand::AddTorrent { metadata, reply }) => {
                            let res = self.add_torrent(*metadata).await;
                            self.publish_snapshot(res.is_ok());
                            let _ = reply.send(res);
                        }
                        Some(EngineCommand::Pause { info_hash, reply }) => {
                            let res = self.send_actor(&info_hash, ActorCommand::Pause).await;
                            let _ = reply.send(res);
                        }
                        Some(EngineCommand::Resume { info_hash, reply }) => {
                            let res = self.send_actor(&info_hash, ActorCommand::Resume).await;
                            let _ = reply.send(res);
                        }
                        Some(EngineCommand::Recheck { info_hash, reply }) => {
                            let res = self.send_actor(&info_hash, ActorCommand::Recheck).await;
                            let _ = reply.send(res);
                        }
                        Some(EngineCommand::Shutdown { reply }) => {
                            self.shutdown_all().await;
                            let _ = reply.send(());
                            break;
                        }
                        None => {
                            self.shutdown_all().await;
                            break;
                        }
                    }
                }
                accept_res = self.listener.accept() => {
                    if let Ok((sock, addr)) = accept_res {
                        let tx = inbound_tx.clone();
                        tokio::spawn(async move {
                            Self::handle_inbound(sock, addr, tx).await;
                        });
                    }
                }
                Some((info_hash, mut conn)) = inbound_rx.recv() => {
                    if let Some(entry) = self.torrents.get(&info_hash) {
                        let actor_tx = entry.cmd_tx.clone();
                        let engine_peer_id = self.peer_id;
                        let addr = conn.peer.socket_addr();
                        let peer_id = conn.peer.id;
                        tokio::spawn(async move {
                            let (reply, rx) = oneshot::channel();
                            if actor_tx
                                .send(ActorCommand::CanAcceptInbound {
                                    addr,
                                    peer_id,
                                    reply,
                                })
                                .await
                                .is_ok()
                                && matches!(
                                    timeout(Duration::from_secs(2), rx).await,
                                    Ok(Ok(true))
                                )
                                && conn
                                    .send_handshake(&Handshake::with_peer_id(
                                        &info_hash,
                                        engine_peer_id,
                                    ))
                                    .await
                                    .is_ok()
                            {
                                let _ = actor_tx
                                    .send(ActorCommand::InboundPeer(conn))
                                    .await;
                            }
                        });
                    }
                }
                _ = snap_tick.tick() => {
                    self.publish_snapshot(false);
                }
            }
        }
    }

    async fn handle_inbound(
        sock: tokio::net::TcpStream,
        addr: SocketAddr,
        tx: mpsc::Sender<(InfoHash, Connection)>,
    ) {
        let ipv4 = match addr.ip() {
            std::net::IpAddr::V4(v4) => v4,
            std::net::IpAddr::V6(_) => return,
        };
        let mut conn =
            Connection::from_stream(Peer::new(ipv4, addr.port()), sock);
        match conn.read_inbound_handshake().await {
            Ok((info_hash, _)) => {
                let _ = tx.send((info_hash, conn)).await;
            }
            Err(err) => {
                debug!(peer = %addr, error = %err, "inbound handshake failed");
            }
        }
    }

    async fn add_torrent(&mut self, metadata: Metadata) -> Result<InfoHash> {
        let info = NormalisedInfo::try_from(&metadata)?.atomic();
        let info_hash = info.info_hash;
        if self.torrents.contains_key(&info_hash) {
            return Err(Error::AlreadyExists(info_hash));
        }
        let layout =
            FileLayout::build(&self.config.output_dir, &info)?.atomic();
        let (state, loaded_from_disk) =
            State::load_status_for_info(&info).await?;

        let (cmd_tx, snap_rx, handle) = TorrentActor::spawn(TorrentActorArgs {
            metadata: Arc::new(metadata),
            info,
            layout,
            initial_state: state,
            loaded_from_disk,
            config: self.config.clone(),
            peer_id: self.peer_id,
            listen_port: self.listen_port,
        });

        self.torrents.insert(
            info_hash,
            ManagedTorrent {
                cmd_tx,
                snap_rx,
                handle,
            },
        );
        self.order.push(info_hash);
        info!(%info_hash, "torrent added to engine");
        Ok(info_hash)
    }

    async fn send_actor(
        &self,
        info_hash: &InfoHash,
        cmd: ActorCommand,
    ) -> Result<()> {
        let entry = self
            .torrents
            .get(info_hash)
            .ok_or(Error::NotFound(*info_hash))?;
        entry.cmd_tx.send(cmd).await.map_err(|_| Error::Closed)
    }

    async fn shutdown_all(&mut self) {
        for hash in &self.order {
            if let Some(entry) = self.torrents.get(hash) {
                let _ = entry.cmd_tx.send(ActorCommand::Stop).await;
            }
        }
        for (_, entry) in self.torrents.drain() {
            let _ = entry.handle.await;
        }
        self.order.clear();
        info!("qbit engine shut down cleanly");
    }

    fn publish_snapshot(&mut self, force: bool) {
        let mut exited = Vec::new();
        for (hash, entry) in &self.torrents {
            if entry.handle.is_finished() {
                warn!(%hash, "torrent actor exited unexpectedly; removing");
                exited.push(*hash);
            }
        }
        let had_exits = !exited.is_empty();
        for hash in exited {
            self.torrents.remove(&hash);
            self.order.retain(|h| h != &hash);
        }

        let mut any_changed = force || had_exits;
        for entry in self.torrents.values() {
            if entry.snap_rx.has_changed().unwrap_or(false) {
                any_changed = true;
                break;
            }
        }
        if !any_changed {
            return;
        }

        let mut torrents = Vec::with_capacity(self.order.len());
        let mut total_down_bps = 0u64;
        let mut total_up_bps = 0u64;

        for hash in &self.order {
            if let Some(entry) = self.torrents.get_mut(hash) {
                let snap = entry.snap_rx.borrow_and_update().clone();
                total_down_bps =
                    total_down_bps.saturating_add(snap.down_rate_bps);
                total_up_bps = total_up_bps.saturating_add(snap.up_rate_bps);
                torrents.push(snap);
            }
        }

        let _ = self.snapshot_tx.send(ClientSnapshot {
            listen_port: self.listen_port,
            torrents,
            total_down_bps,
            total_up_bps,
        });
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]
mod tests {
    use std::{env, time::Duration};

    use serial_test::serial;
    use sha1::{Digest, Sha1};
    use tempfile::TempDir;
    use tokio::{
        fs,
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
        time::timeout,
    };

    use super::*;

    fn build_single_torrent_bytes(
        announce: &str,
        name: &str,
        piece_len: u32,
        data: &[u8],
    ) -> Vec<u8> {
        let mut pieces = Vec::new();
        let chunk_size = usize::try_from(piece_len).unwrap();
        for chunk in data.chunks(chunk_size) {
            pieces.extend_from_slice(&Sha1::digest(chunk));
        }

        // Manually construct valid sorted bencode for Metadata::from_bytes
        let mut info = Vec::new();
        info.push(b'd');
        info.extend_from_slice(format!("6:lengthi{}e", data.len()).as_bytes());
        info.extend_from_slice(
            format!("4:name{}:{}", name.len(), name).as_bytes(),
        );
        info.extend_from_slice(
            format!("12:piece lengthi{piece_len}e").as_bytes(),
        );
        info.extend_from_slice(format!("6:pieces{}:", pieces.len()).as_bytes());
        info.extend_from_slice(&pieces);
        info.push(b'e');

        let mut root = Vec::new();
        root.push(b'd');
        root.extend_from_slice(
            format!("8:announce{}:{}", announce.len(), announce).as_bytes(),
        );
        root.extend_from_slice(b"4:info");
        root.extend_from_slice(&info);
        root.push(b'e');
        root
    }

    #[tokio::test]
    #[serial]
    async fn engine_end_to_end_seeder_to_leecher_via_local_tracker() {
        let seeder_state_dir = TempDir::new().unwrap();
        let leecher_state_dir = TempDir::new().unwrap();
        let seeder_out = TempDir::new().unwrap();
        let leecher_out = TempDir::new().unwrap();

        let payload: Vec<u8> = (0..40_000u32)
            .map(|i| u8::try_from((i * 13) % 251).unwrap())
            .collect();
        let filename = "engine_test.bin";

        // Write file onto seeder's output_dir before starting seeder engine
        fs::write(seeder_out.path().join(filename), &payload)
            .await
            .unwrap();

        let old_state = env::var_os("XDG_STATE_HOME");
        unsafe {
            env::set_var("XDG_STATE_HOME", seeder_state_dir.path());
        }

        // Start seeder engine on ephemeral port with dummy tracker
        let dummy_torrent = build_single_torrent_bytes(
            "http://127.0.0.1:9/announce",
            filename,
            16_384,
            &payload,
        );
        let seeder_meta = Metadata::from_bytes(&dummy_torrent).unwrap();
        let seeder_engine = Engine::start(EngineConfig {
            output_dir: seeder_out.path().to_path_buf(),
            listen_port: 0,
            max_peers: 10,
            max_unchoked: 4,
            seed_ratio: None,
            no_seed: false,
            recheck_on_start: true,
        })
        .await
        .unwrap();

        let info_hash = seeder_engine.add_metadata(seeder_meta).await.unwrap();
        let seeder_port = seeder_engine.listen_port();

        // Wait for seeder engine to verify disk and transition to Seeding
        let mut seeder_sub = seeder_engine.subscribe();
        timeout(Duration::from_secs(5), async {
            loop {
                let snap = seeder_sub.borrow_and_update().clone();
                if snap
                    .torrents
                    .first()
                    .is_some_and(|t| t.status == TorrentStatus::Seeding)
                {
                    break;
                }
                let _ = seeder_sub.changed().await;
            }
        })
        .await
        .expect("seeder did not enter Seeding state");

        // Local HTTP tracker serving compact peer pointing to seeder_engine's listener
        let tracker_events =
            Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let tracker_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let tracker_port = tracker_listener.local_addr().unwrap().port();
        let tracker_task = tokio::spawn({
            let tracker_events = tracker_events.clone();
            async move {
                let mut compact = Vec::with_capacity(6);
                compact.extend_from_slice(&[127, 0, 0, 1]);
                compact.extend_from_slice(&seeder_port.to_be_bytes());
                let mut body = b"d8:intervali60e5:peers6:".to_vec();
                body.extend_from_slice(&compact);
                body.push(b'e');

                loop {
                    let Ok((mut sock, _)) = tracker_listener.accept().await
                    else {
                        break;
                    };
                    let body_clone = body.clone();
                    let events_clone = tracker_events.clone();
                    tokio::spawn(async move {
                        let mut req_buf = [0u8; 2048];
                        let n = sock.read(&mut req_buf).await.unwrap_or(0);
                        let req =
                            String::from_utf8_lossy(&req_buf[..n]).into_owned();
                        if let Some(first_line) = req.lines().next() {
                            events_clone
                                .lock()
                                .unwrap()
                                .push(first_line.to_string());
                        }
                        let header = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body_clone.len()
                        );
                        let _ = sock.write_all(header.as_bytes()).await;
                        let _ = sock.write_all(&body_clone).await;
                    });
                }
            }
        });

        unsafe {
            env::set_var("XDG_STATE_HOME", leecher_state_dir.path());
        }

        let leecher_torrent = build_single_torrent_bytes(
            &format!("http://127.0.0.1:{tracker_port}/announce"),
            filename,
            16_384,
            &payload,
        );
        let leecher_meta = Metadata::from_bytes(&leecher_torrent).unwrap();
        assert_eq!(leecher_meta.info_hash, info_hash);

        let leecher_engine = Engine::start(EngineConfig {
            output_dir: leecher_out.path().to_path_buf(),
            listen_port: 0,
            max_peers: 10,
            max_unchoked: 4,
            seed_ratio: None,
            no_seed: true,
            recheck_on_start: false,
        })
        .await
        .unwrap();

        leecher_engine.add_metadata(leecher_meta).await.unwrap();

        // Verify pause/resume API works cleanly
        leecher_engine.pause(info_hash).await.unwrap();
        leecher_engine.resume(info_hash).await.unwrap();

        let mut leecher_sub = leecher_engine.subscribe();
        timeout(Duration::from_secs(10), async {
            loop {
                let snap = leecher_sub.borrow_and_update().clone();
                if snap
                    .torrents
                    .first()
                    .is_some_and(|t| t.status == TorrentStatus::Completed)
                {
                    break;
                }
                let _ = leecher_sub.changed().await;
            }
        })
        .await
        .expect("leecher engine did not complete download");

        let downloaded =
            fs::read(leecher_out.path().join(filename)).await.unwrap();
        assert_eq!(downloaded, payload);

        leecher_engine.shutdown().await;
        seeder_engine.shutdown().await;
        tracker_task.abort();

        let recorded = tracker_events.lock().unwrap().clone();
        assert!(
            recorded.iter().any(|l| l.contains("event=started")),
            "expected started announce in {recorded:?}"
        );
        assert!(
            recorded.iter().any(|l| l.contains("event=completed")),
            "expected completed announce in {recorded:?}"
        );
        assert!(
            recorded.iter().any(|l| l.contains("event=stopped")),
            "expected stopped announce in {recorded:?}"
        );

        unsafe {
            match old_state {
                Some(v) => env::set_var("XDG_STATE_HOME", v),
                None => env::remove_var("XDG_STATE_HOME"),
            }
        }
    }

    #[tokio::test]
    #[serial]
    async fn engine_recovers_dial_capacity_after_failed_peers_and_rejects_unknown_inbound()
     {
        let seeder_state_dir = TempDir::new().unwrap();
        let leecher_state_dir = TempDir::new().unwrap();
        let seeder_out = TempDir::new().unwrap();
        let leecher_out = TempDir::new().unwrap();

        let payload: Vec<u8> = (0..16_384u32)
            .map(|i| u8::try_from((i * 3) % 251).unwrap())
            .collect();
        let filename = "dial_recovery.bin";
        fs::write(seeder_out.path().join(filename), &payload)
            .await
            .unwrap();

        let old_state = env::var_os("XDG_STATE_HOME");
        unsafe {
            env::set_var("XDG_STATE_HOME", seeder_state_dir.path());
        }

        let dummy_torrent = build_single_torrent_bytes(
            "http://127.0.0.1:9/announce",
            filename,
            16_384,
            &payload,
        );
        let seeder_meta = Metadata::from_bytes(&dummy_torrent).unwrap();
        let seeder_engine = Engine::start(EngineConfig {
            output_dir: seeder_out.path().to_path_buf(),
            listen_port: 0,
            max_peers: 4,
            max_unchoked: 2,
            seed_ratio: None,
            no_seed: false,
            recheck_on_start: true,
        })
        .await
        .unwrap();

        let info_hash = seeder_engine.add_metadata(seeder_meta).await.unwrap();
        let seeder_port = seeder_engine.listen_port();

        // Unknown info_hash sent to seeder's inbound port must NOT receive a handshake reply.
        let mut stray_sock =
            tokio::net::TcpStream::connect(("127.0.0.1", seeder_port))
                .await
                .unwrap();
        let unknown_hs = Handshake::new(&InfoHash::from([0x99; 20]));
        stray_sock.write_all(unknown_hs.bytes()).await.unwrap();
        let mut reply_buf = [0u8; 68];
        let read_res = stray_sock.read_exact(&mut reply_buf).await;
        assert!(read_res.is_err());

        // Allocate two guaranteed-closed ephemeral ports.
        let dead1 = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let dead_port_1 = dead1.local_addr().unwrap().port();
        drop(dead1);
        let dead2 = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let dead_port_2 = dead2.local_addr().unwrap().port();
        drop(dead2);

        // Local tracker returns 2 dead peers BEFORE the real seeder, while leecher has max_peers = 2!
        let tracker_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let tracker_port = tracker_listener.local_addr().unwrap().port();
        let tracker_task = tokio::spawn(async move {
            let mut compact = Vec::with_capacity(18);
            for p in [dead_port_1, dead_port_2, seeder_port] {
                compact.extend_from_slice(&[127, 0, 0, 1]);
                compact.extend_from_slice(&p.to_be_bytes());
            }
            let mut body = b"d8:intervali60e5:peers18:".to_vec();
            body.extend_from_slice(&compact);
            body.push(b'e');

            loop {
                let Ok((mut sock, _)) = tracker_listener.accept().await else {
                    break;
                };
                let body_clone = body.clone();
                tokio::spawn(async move {
                    let mut req_buf = [0u8; 2048];
                    let _ = sock.read(&mut req_buf).await;
                    let header = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body_clone.len()
                    );
                    let _ = sock.write_all(header.as_bytes()).await;
                    let _ = sock.write_all(&body_clone).await;
                });
            }
        });

        unsafe {
            env::set_var("XDG_STATE_HOME", leecher_state_dir.path());
        }

        let leecher_torrent = build_single_torrent_bytes(
            &format!("http://127.0.0.1:{tracker_port}/announce"),
            filename,
            16_384,
            &payload,
        );
        let leecher_meta = Metadata::from_bytes(&leecher_torrent).unwrap();
        assert_eq!(leecher_meta.info_hash, info_hash);

        let leecher_engine = Engine::start(EngineConfig {
            output_dir: leecher_out.path().to_path_buf(),
            listen_port: 0,
            max_peers: 2,
            max_unchoked: 2,
            seed_ratio: None,
            no_seed: true,
            recheck_on_start: false,
        })
        .await
        .unwrap();

        leecher_engine.add_metadata(leecher_meta).await.unwrap();

        let mut leecher_sub = leecher_engine.subscribe();
        timeout(Duration::from_secs(10), async {
            loop {
                let snap = leecher_sub.borrow_and_update().clone();
                if snap
                    .torrents
                    .first()
                    .is_some_and(|t| t.status == TorrentStatus::Completed)
                {
                    break;
                }
                let _ = leecher_sub.changed().await;
            }
        })
        .await
        .expect("leecher did not recover dial slots after dead peers");

        let downloaded =
            fs::read(leecher_out.path().join(filename)).await.unwrap();
        assert_eq!(downloaded, payload);

        leecher_engine.shutdown().await;
        seeder_engine.shutdown().await;
        tracker_task.abort();

        unsafe {
            match old_state {
                Some(v) => env::set_var("XDG_STATE_HOME", v),
                None => env::remove_var("XDG_STATE_HOME"),
            }
        }
    }
}
