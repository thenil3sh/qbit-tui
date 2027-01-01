#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]
use std::{env, net::SocketAddr, path::Path, sync::Arc, time::Duration};

use serial_test::serial;
use sha1::{Digest, Sha1};
use tempfile::TempDir;
use tokio::{fs, sync::watch, time::timeout};
#[cfg(unix)]
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};

use super::*;
use crate::engine::{Engine, EngineConfig};
#[cfg(unix)]
use crate::torrent::Metadata;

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

    let mut info = Vec::new();
    info.push(b'd');
    info.extend_from_slice(format!("6:lengthi{}e", data.len()).as_bytes());
    info.extend_from_slice(format!("4:name{}:{}", name.len(), name).as_bytes());
    info.extend_from_slice(format!("12:piece lengthi{piece_len}e").as_bytes());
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

async fn recv_until_hydration_end(client: &mut IpcClient) -> Vec<DaemonEvent> {
    let mut collected = Vec::new();
    timeout(Duration::from_secs(5), async {
        loop {
            let ev = client.recv_event().await.unwrap();
            let done = matches!(ev, DaemonEvent::HydrationEnd { .. });
            collected.push(ev);
            if done {
                break;
            }
        }
    })
    .await
    .expect("timed out waiting for HydrationEnd");
    collected
}

async fn recv_until<F>(client: &mut IpcClient, mut pred: F) -> DaemonEvent
where
    F: FnMut(&DaemonEvent) -> bool,
{
    timeout(Duration::from_secs(5), async {
        loop {
            let ev = client.recv_event().await.unwrap();
            if pred(&ev) {
                return ev;
            }
        }
    })
    .await
    .expect("timed out waiting for matching DaemonEvent")
}

#[cfg(unix)]
#[tokio::test]
async fn broadcaster_skips_when_detached_and_auto_detaches_on_enoent_and_econnrefused()
 {
    let dir = TempDir::new().unwrap();
    let missing_sock = IpcEndpoint::Unix(dir.path().join("missing.sock"));
    let mut broadcaster = Broadcaster::new(&missing_sock).await.unwrap();

    // Initially detached: skips both serialization and socket send.
    assert!(!broadcaster.is_attached());
    assert!(
        !broadcaster
            .send_event(&DaemonEvent::Heartbeat)
            .await
            .unwrap()
    );
    assert_eq!(broadcaster.encode_count(), 0);
    assert_eq!(broadcaster.send_count(), 0);

    // ENOENT flips ui_attached back to false.
    broadcaster.set_attached(true);
    assert!(
        !broadcaster
            .send_event(&DaemonEvent::Heartbeat)
            .await
            .unwrap()
    );
    assert!(!broadcaster.is_attached());
    assert_eq!(broadcaster.encode_count(), 1);
    assert_eq!(broadcaster.send_count(), 1);

    // Stale socket file without active listener (ECONNREFUSED) also detaches.
    let stale_path = dir.path().join("stale.sock");
    let raw = std::os::unix::net::UnixDatagram::bind(&stale_path).unwrap();
    drop(raw);
    assert!(stale_path.exists());

    let stale_ep = IpcEndpoint::Unix(stale_path);
    let mut stale_b = Broadcaster::new(&stale_ep).await.unwrap();
    stale_b.set_attached(true);
    assert!(!stale_b.send_event(&DaemonEvent::Heartbeat).await.unwrap());
    assert!(!stale_b.is_attached());
}

#[tokio::test]
async fn broadcaster_udp_transport_delivers_and_detects_disconnect() {
    let listener = DatagramListener::bind(&IpcEndpoint::Udp(SocketAddr::from(
        ([127, 0, 0, 1], 0),
    )))
    .await
    .unwrap();
    let ep = listener.local_endpoint().unwrap();
    let mut broadcaster = Broadcaster::new(&ep).await.unwrap();
    broadcaster.set_attached(true);

    assert!(
        broadcaster
            .send_event(&DaemonEvent::Heartbeat)
            .await
            .unwrap()
    );
    let mut buf = [0u8; MAX_DATAGRAM_BYTES];
    let n = listener.recv(&mut buf).await.unwrap();
    assert_eq!(decode_event(&buf[..n]).unwrap(), DaemonEvent::Heartbeat);

    // Close listener; UDP loopback reports ECONNREFUSED after ICMP unreachable.
    drop(listener);
    let mut detached = false;
    for _ in 0..5 {
        if !broadcaster
            .send_event(&DaemonEvent::Heartbeat)
            .await
            .unwrap()
        {
            detached = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(detached);
    assert!(!broadcaster.is_attached());
}

async fn verify_two_way_commands(
    client: &mut IpcClient,
    hash_a: [u8; 20],
    path_b: std::path::PathBuf,
) {
    client
        .send_command(&ClientCommand::AddTorrent {
            path: Path::new("/nonexistent/missing.torrent").to_path_buf(),
        })
        .await
        .unwrap();
    let fail_fb = recv_until(client, |e| {
        matches!(
            e,
            DaemonEvent::CommandFeedback {
                command: CommandKind::AddTorrent,
                ok: false,
                ..
            }
        )
    })
    .await;
    assert!(matches!(
        fail_fb,
        DaemonEvent::CommandFeedback {
            message: Some(_),
            ..
        }
    ));

    client
        .send_command(&ClientCommand::AddTorrent { path: path_b })
        .await
        .unwrap();
    let _ok_fb = recv_until(client, |e| {
        matches!(
            e,
            DaemonEvent::CommandFeedback {
                command: CommandKind::AddTorrent,
                ok: true,
                ..
            }
        )
    })
    .await;
    let _added = recv_until(client, |e| {
        matches!(e, DaemonEvent::TorrentAdded(meta) if meta.name == "beta.bin")
    })
    .await;

    for (cmd, expected_kind) in [
        (
            ClientCommand::Pause { info_hash: hash_a },
            CommandKind::Pause,
        ),
        (
            ClientCommand::Resume { info_hash: hash_a },
            CommandKind::Resume,
        ),
        (
            ClientCommand::Recheck { info_hash: hash_a },
            CommandKind::Recheck,
        ),
    ] {
        client.send_command(&cmd).await.unwrap();
        let _fb = recv_until(client, |e| {
            matches!(
                e,
                DaemonEvent::CommandFeedback {
                    command,
                    ok: true,
                    ..
                } if *command == expected_kind
            )
        })
        .await;
    }
}

async fn write_test_torrent(
    dir: &Path,
    torrent_name: &str,
    payload_name: &str,
    payload: &[u8],
) -> std::path::PathBuf {
    let path = dir.join(torrent_name);
    fs::write(
        &path,
        build_single_torrent_bytes(
            "http://127.0.0.1:9/announce",
            payload_name,
            16_384,
            payload,
        ),
    )
    .await
    .unwrap();
    path
}

async fn verify_late_attach_hydration(
    client: &mut IpcClient,
    hash_a: [u8; 20],
) {
    client.send_command(&ClientCommand::Hello).await.unwrap();
    let hydration_events = recv_until_hydration_end(client).await;
    assert!(hydration_events.iter().any(|e| matches!(
        e,
        DaemonEvent::HydrationTorrent { meta, .. } if meta.info_hash == hash_a
    )));
    assert!(hydration_events.iter().any(|e| matches!(
        e,
        DaemonEvent::TorrentFilesChunk { info_hash, .. } if *info_hash == hash_a
    )));
    let _log = recv_until(client, |e| {
        matches!(
            e,
            DaemonEvent::LogEntry(entry) if entry.message.contains("daemon started before UI")
        )
    })
    .await;
}

async fn run_late_attach_and_commands_scenario(
    ipc_config: IpcConfig,
    pre_bind_client: Option<IpcClient>,
) {
    let state_dir = TempDir::new().unwrap();
    let out_dir = TempDir::new().unwrap();
    let torrent_dir = TempDir::new().unwrap();

    let old_state = env::var_os("XDG_STATE_HOME");
    unsafe {
        env::set_var("XDG_STATE_HOME", state_dir.path());
    }

    let path_a = write_test_torrent(
        torrent_dir.path(),
        "alpha.torrent",
        "alpha.bin",
        &vec![0xAA; 32_768],
    )
    .await;
    let path_b = write_test_torrent(
        torrent_dir.path(),
        "beta.torrent",
        "beta.bin",
        &vec![0xBB; 16_384],
    )
    .await;

    let engine = Engine::start(EngineConfig {
        output_dir: out_dir.path().to_path_buf(),
        listen_port: 0,
        max_peers: 4,
        max_unchoked: 2,
        seed_ratio: None,
        no_seed: true,
        recheck_on_start: false,
    })
    .await
    .unwrap();

    let attached_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (log_sink, log_rx) = DaemonLogSink::new(attached_flag.clone());
    log_sink.record(make_log_entry(
        1_700_000_000_000,
        IpcLogLevel::Info,
        "qbitd::test",
        "daemon started before UI",
    ));

    let mut daemon = IpcDaemon::bind_with_logs(
        engine.clone(),
        &ipc_config,
        attached_flag,
        log_sink,
        log_rx,
    )
    .await
    .unwrap();

    let hash_a = engine.add_torrent_file(&path_a).await.unwrap();
    let (_shutdown_tx, shutdown_rx) = watch::channel(false);
    let daemon_task = tokio::spawn(async move {
        daemon.run(shutdown_rx).await.unwrap();
        daemon
    });

    tokio::time::sleep(Duration::from_millis(350)).await;

    let mut client = match pre_bind_client {
        Some(c) => c,
        None => IpcClient::bind(&ipc_config).await.unwrap(),
    };

    verify_late_attach_hydration(&mut client, *hash_a).await;

    verify_two_way_commands(&mut client, *hash_a, path_b).await;

    client.send_command(&ClientCommand::Bye).await.unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    client.send_command(&ClientCommand::Hello).await.unwrap();
    let second_hydration = recv_until_hydration_end(&mut client).await;
    assert!(second_hydration.iter().any(|e| matches!(
        e,
        DaemonEvent::HydrationBegin {
            torrent_count: 2,
            ..
        }
    )));

    client.send_command(&ClientCommand::Shutdown).await.unwrap();
    let daemon = timeout(Duration::from_secs(5), daemon_task)
        .await
        .unwrap()
        .unwrap();
    assert!(daemon.encode_count() > 0);
    assert_eq!(daemon.encode_count(), daemon.send_count());

    engine.shutdown().await;

    unsafe {
        match old_state {
            Some(v) => env::set_var("XDG_STATE_HOME", v),
            None => env::remove_var("XDG_STATE_HOME"),
        }
    }
}

#[cfg(unix)]
#[tokio::test]
#[serial]
async fn unix_two_socket_late_attach_and_commands_work_end_to_end() {
    let sock_dir = TempDir::new().unwrap();
    let cfg = IpcConfig::from_unix_dir(sock_dir.path());
    run_late_attach_and_commands_scenario(cfg, None).await;
}

#[tokio::test]
#[serial]
async fn udp_two_socket_late_attach_and_commands_work_end_to_end() {
    // Allocate free loopback UDP ports for daemon and UI sockets.
    let probe_daemon = DatagramListener::bind(&IpcEndpoint::Udp(
        SocketAddr::from(([127, 0, 0, 1], 0)),
    ))
    .await
    .unwrap();
    let daemon_ep = probe_daemon.local_endpoint().unwrap();
    drop(probe_daemon);

    let ui_probe = DatagramListener::bind(&IpcEndpoint::Udp(SocketAddr::from(
        ([127, 0, 0, 1], 0),
    )))
    .await
    .unwrap();
    let ui_ep = ui_probe.local_endpoint().unwrap();
    drop(ui_probe);

    let cfg = IpcConfig::new(daemon_ep, ui_ep);
    let client = IpcClient::bind(&cfg).await.unwrap();
    run_late_attach_and_commands_scenario(cfg, Some(client)).await;
}

#[cfg(unix)]
#[tokio::test]
#[serial]
async fn daemon_skips_serialization_completely_while_detached_during_download()
{
    let sock_dir = TempDir::new().unwrap();
    let seeder_state = TempDir::new().unwrap();
    let leecher_state = TempDir::new().unwrap();
    let seeder_out = TempDir::new().unwrap();
    let leecher_out = TempDir::new().unwrap();

    let old_state = env::var_os("XDG_STATE_HOME");
    unsafe {
        env::set_var("XDG_STATE_HOME", seeder_state.path());
    }

    let payload: Vec<u8> = (0..32_768u32)
        .map(|i| u8::try_from((i * 7) % 251).unwrap())
        .collect();
    let filename = "ipc_dl.bin";
    fs::write(seeder_out.path().join(filename), &payload)
        .await
        .unwrap();

    let seeder_meta = Metadata::from_bytes(&build_single_torrent_bytes(
        "http://127.0.0.1:9/announce",
        filename,
        16_384,
        &payload,
    ))
    .unwrap();
    let seeder = Engine::start(EngineConfig {
        output_dir: seeder_out.path().to_path_buf(),
        listen_port: 0,
        max_peers: 8,
        max_unchoked: 2,
        seed_ratio: None,
        no_seed: false,
        recheck_on_start: true,
    })
    .await
    .unwrap();
    seeder.add_metadata(seeder_meta).await.unwrap();
    let seeder_port = seeder.listen_port();

    let mut seeder_sub = seeder.subscribe();
    timeout(Duration::from_secs(5), async {
        loop {
            if seeder_sub.borrow_and_update().torrents.first().is_some_and(
                |t| t.status == crate::engine::TorrentStatus::Seeding,
            ) {
                break;
            }
            let _ = seeder_sub.changed().await;
        }
    })
    .await
    .unwrap();

    let tracker_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let tracker_port = tracker_listener.local_addr().unwrap().port();
    let tracker_task = tokio::spawn(async move {
        let mut compact = Vec::with_capacity(6);
        compact.extend_from_slice(&[127, 0, 0, 1]);
        compact.extend_from_slice(&seeder_port.to_be_bytes());
        let mut body = b"d8:intervali60e5:peers6:".to_vec();
        body.extend_from_slice(&compact);
        body.push(b'e');
        loop {
            let Ok((mut sock, _)) = tracker_listener.accept().await else {
                break;
            };
            let body_clone = body.clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 1024];
                let _ = sock.read(&mut buf).await;
                let hdr = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body_clone.len()
                );
                let _ = sock.write_all(hdr.as_bytes()).await;
                let _ = sock.write_all(&body_clone).await;
            });
        }
    });

    unsafe {
        env::set_var("XDG_STATE_HOME", leecher_state.path());
    }

    let leecher = Engine::start(EngineConfig {
        output_dir: leecher_out.path().to_path_buf(),
        listen_port: 0,
        max_peers: 8,
        max_unchoked: 2,
        seed_ratio: None,
        no_seed: true,
        recheck_on_start: false,
    })
    .await
    .unwrap();

    let cfg = IpcConfig::from_unix_dir(sock_dir.path());
    let mut daemon = IpcDaemon::bind(leecher.clone(), &cfg).await.unwrap();
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let daemon_task = tokio::spawn(async move {
        daemon.run(shutdown_rx).await.unwrap();
        daemon
    });

    let leecher_meta = Metadata::from_bytes(&build_single_torrent_bytes(
        &format!("http://127.0.0.1:{tracker_port}/announce"),
        filename,
        16_384,
        &payload,
    ))
    .unwrap();
    leecher.add_metadata(leecher_meta).await.unwrap();

    let mut leecher_sub = leecher.subscribe();
    timeout(Duration::from_secs(10), async {
        loop {
            if leecher_sub
                .borrow_and_update()
                .torrents
                .first()
                .is_some_and(|t| {
                    t.status == crate::engine::TorrentStatus::Completed
                })
            {
                break;
            }
            let _ = leecher_sub.changed().await;
        }
    })
    .await
    .unwrap();

    let _ = shutdown_tx.send(true);
    let daemon = daemon_task.await.unwrap();
    // Entire download happened with zero bincode-next encodes or socket sends!
    assert_eq!(daemon.encode_count(), 0);
    assert_eq!(daemon.send_count(), 0);

    // Late attach still hydrates 100% completed bitfield.
    let mut daemon2 = IpcDaemon::bind(leecher.clone(), &cfg).await.unwrap();
    let (shutdown_tx2, shutdown_rx2) = watch::channel(false);
    let daemon_task2 = tokio::spawn(async move {
        daemon2.run(shutdown_rx2).await.unwrap();
    });
    let mut client = IpcClient::bind(&cfg).await.unwrap();
    client.send_command(&ClientCommand::Hello).await.unwrap();
    let events = recv_until_hydration_end(&mut client).await;
    assert!(events.iter().any(|e| matches!(
        e,
        DaemonEvent::HydrationTorrent { meta, .. } if meta.completed_pieces == 2
    )));

    let _ = shutdown_tx2.send(true);
    let _ = daemon_task2.await;
    leecher.shutdown().await;
    seeder.shutdown().await;
    tracker_task.abort();

    unsafe {
        match old_state {
            Some(v) => env::set_var("XDG_STATE_HOME", v),
            None => env::remove_var("XDG_STATE_HOME"),
        }
    }
}

#[cfg(unix)]
async fn start_local_compact_tracker(
    peer_port: u16,
) -> (u16, tokio::task::JoinHandle<()>) {
    let tracker_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let tracker_port = tracker_listener.local_addr().unwrap().port();
    let task = tokio::spawn(async move {
        let mut compact = Vec::with_capacity(6);
        compact.extend_from_slice(&[127, 0, 0, 1]);
        compact.extend_from_slice(&peer_port.to_be_bytes());
        let mut body = b"d8:intervali60e5:peers6:".to_vec();
        body.extend_from_slice(&compact);
        body.push(b'e');
        loop {
            let Ok((mut sock, _)) = tracker_listener.accept().await else {
                break;
            };
            let body_clone = body.clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 1024];
                let _ = sock.read(&mut buf).await;
                let hdr = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body_clone.len()
                );
                let _ = sock.write_all(hdr.as_bytes()).await;
                let _ = sock.write_all(&body_clone).await;
            });
        }
    });
    (tracker_port, task)
}

#[cfg(unix)]
#[tokio::test]
#[serial]
async fn attached_download_streams_piece_deltas_and_stats_tick() {
    let sock_dir = TempDir::new().unwrap();
    let seeder_state = TempDir::new().unwrap();
    let leecher_state = TempDir::new().unwrap();
    let seeder_out = TempDir::new().unwrap();
    let leecher_out = TempDir::new().unwrap();

    let old_state = env::var_os("XDG_STATE_HOME");
    unsafe {
        env::set_var("XDG_STATE_HOME", seeder_state.path());
    }

    let payload: Vec<u8> = (0..32_768u32)
        .map(|i| u8::try_from((i * 5) % 251).unwrap())
        .collect();
    let filename = "live_deltas.bin";
    fs::write(seeder_out.path().join(filename), &payload)
        .await
        .unwrap();

    let seeder_meta = Metadata::from_bytes(&build_single_torrent_bytes(
        "http://127.0.0.1:9/announce",
        filename,
        16_384,
        &payload,
    ))
    .unwrap();
    let seeder = Engine::start(EngineConfig {
        output_dir: seeder_out.path().to_path_buf(),
        listen_port: 0,
        max_peers: 8,
        max_unchoked: 2,
        seed_ratio: None,
        no_seed: false,
        recheck_on_start: true,
    })
    .await
    .unwrap();
    seeder.add_metadata(seeder_meta).await.unwrap();
    let mut seeder_sub = seeder.subscribe();
    timeout(Duration::from_secs(5), async {
        loop {
            if seeder_sub.borrow_and_update().torrents.first().is_some_and(
                |t| t.status == crate::engine::TorrentStatus::Seeding,
            ) {
                break;
            }
            let _ = seeder_sub.changed().await;
        }
    })
    .await
    .unwrap();

    let (tracker_port, tracker_task) =
        start_local_compact_tracker(seeder.listen_port()).await;

    unsafe {
        env::set_var("XDG_STATE_HOME", leecher_state.path());
    }
    let leecher = Engine::start(EngineConfig {
        output_dir: leecher_out.path().to_path_buf(),
        listen_port: 0,
        max_peers: 8,
        max_unchoked: 2,
        seed_ratio: None,
        no_seed: true,
        recheck_on_start: false,
    })
    .await
    .unwrap();

    let cfg = IpcConfig::from_unix_dir(sock_dir.path());
    let mut daemon = IpcDaemon::bind(leecher.clone(), &cfg).await.unwrap();
    let (_shutdown_tx, shutdown_rx) = watch::channel(false);
    let daemon_task = tokio::spawn(async move {
        let _ = daemon.run(shutdown_rx).await;
    });

    let mut client = IpcClient::bind(&cfg).await.unwrap();
    client.send_command(&ClientCommand::Hello).await.unwrap();
    let _ = recv_until_hydration_end(&mut client).await;

    let leecher_meta = Metadata::from_bytes(&build_single_torrent_bytes(
        &format!("http://127.0.0.1:{tracker_port}/announce"),
        filename,
        16_384,
        &payload,
    ))
    .unwrap();
    leecher.add_metadata(leecher_meta).await.unwrap();

    let mut saw_in_flight = false;
    let mut saw_committed = 0usize;
    let mut saw_stats = false;
    let mut saw_completed = false;
    timeout(Duration::from_secs(10), async {
        while !(saw_in_flight
            && saw_committed == 2
            && saw_stats
            && saw_completed)
        {
            match client.recv_event().await.unwrap() {
                DaemonEvent::PieceInFlight { active: true, .. } => {
                    saw_in_flight = true;
                }
                DaemonEvent::PieceCommitted { .. } => {
                    saw_committed += 1;
                }
                DaemonEvent::StatsTick { .. } => {
                    saw_stats = true;
                }
                DaemonEvent::TorrentStatusChanged {
                    status: IpcTorrentStatus::Completed,
                    ..
                } => {
                    saw_completed = true;
                }
                _ => {}
            }
        }
    })
    .await
    .expect("did not observe full live delta stream over IPC");

    client.send_command(&ClientCommand::Shutdown).await.unwrap();
    let _ = timeout(Duration::from_secs(5), daemon_task).await;
    leecher.shutdown().await;
    seeder.shutdown().await;
    tracker_task.abort();

    unsafe {
        match old_state {
            Some(v) => env::set_var("XDG_STATE_HOME", v),
            None => env::remove_var("XDG_STATE_HOME"),
        }
    }
}

async fn assert_large_hydration_burst_over_config(
    cfg: IpcConfig,
    pre_bound: Option<IpcClient>,
) {
    use crate::{
        engine::{EngineHydration, HydrationFile, TorrentHydration},
        peer::{Bitfield, PeerWireFlags},
    };

    let num_pieces = 60_000usize;
    let mut bitfield = Bitfield::new(num_pieces);
    for i in (0..num_pieces).step_by(3) {
        bitfield.update(u32::try_from(i).unwrap()).unwrap();
    }
    let files: Arc<[HydrationFile]> = (0..200)
        .map(|i| HydrationFile {
            path: Path::new("/downloads")
                .join(format!("dir-{i}/part-{i:04}.bin")),
            length: 1_048_576,
            offset: u64::try_from(i).unwrap() * 1_048_576,
        })
        .collect::<Vec<_>>()
        .into();
    let peers: Vec<crate::engine::PeerSnapshot> = (0..90u16)
        .map(|i| crate::engine::PeerSnapshot {
            addr: SocketAddr::from(([127, 0, 0, 1], 10_000 + i)),
            client: "-qB5000-".to_string(),
            down_rate_bps: u64::from(i) * 512,
            up_rate_bps: 0,
            downloaded_bytes: 1024,
            uploaded_bytes: 0,
            flags: PeerWireFlags::INITIAL,
        })
        .collect();

    let hydration = EngineHydration {
        listen_port: 6881,
        torrents: vec![TorrentHydration {
            info_hash: crate::torrent::InfoHash::from([0xCC; 20]),
            name: "burst-test".to_string(),
            total_length: 200 * 1_048_576,
            piece_length: 262_144,
            num_pieces: u32::try_from(num_pieces).unwrap(),
            completed_pieces: u32::try_from(bitfield.count_ones()).unwrap(),
            downloaded_bytes: 1_000_000,
            uploaded_bytes: 0,
            down_rate_bps: 1_000,
            up_rate_bps: 0,
            status: crate::engine::TorrentStatus::Downloading,
            completed: bitfield,
            in_flight_pieces: (0..800u32).collect(),
            files,
            peers,
        }],
    };

    let mut client = match pre_bound {
        Some(c) => c,
        None => IpcClient::bind(&cfg).await.unwrap(),
    };
    let mut broadcaster = Broadcaster::new(&cfg.ui).await.unwrap();
    broadcaster.set_attached(true);

    let mut events = build_hydration_events(1, &hydration);
    let expected_total = events.len() + 150;
    for i in 0..150 {
        events.push(DaemonEvent::LogEntry(make_log_entry(
            1_700_000_000_000 + i,
            IpcLogLevel::Info,
            "qbitd::burst",
            &format!("startup log line {i}"),
        )));
    }

    let send_task =
        tokio::spawn(async move { broadcaster.send_events(&events).await });

    let mut received = 0usize;
    let mut saw_end = false;
    timeout(Duration::from_secs(5), async {
        while received < expected_total {
            let ev = client.recv_event().await.unwrap();
            if matches!(ev, DaemonEvent::HydrationEnd { generation: 1 }) {
                saw_end = true;
            }
            received += 1;
        }
    })
    .await
    .expect("did not receive full burst hydration");

    assert!(saw_end);
    let sent = send_task.await.unwrap().unwrap();
    assert_eq!(sent, expected_total);
}

#[cfg(unix)]
#[tokio::test]
async fn large_hydration_burst_delivers_all_chunks_over_unix() {
    let dir = TempDir::new().unwrap();
    let cfg = IpcConfig::from_unix_dir(dir.path());
    assert_large_hydration_burst_over_config(cfg, None).await;
}

#[tokio::test]
async fn large_hydration_burst_delivers_all_chunks_over_udp() {
    let ui_probe = DatagramListener::bind(&IpcEndpoint::Udp(SocketAddr::from(
        ([127, 0, 0, 1], 0),
    )))
    .await
    .unwrap();
    let ui_ep = ui_probe.local_endpoint().unwrap();
    drop(ui_probe);

    let cfg = IpcConfig::new(
        IpcEndpoint::Udp(SocketAddr::from(([127, 0, 0, 1], 24_799))),
        ui_ep,
    );
    let client = IpcClient::bind(&cfg).await.unwrap();
    assert_large_hydration_burst_over_config(cfg, Some(client)).await;
}

#[cfg(unix)]
#[tokio::test]
#[serial]
async fn daemon_survives_invalid_command_datagrams_and_recovers() {
    let sock_dir = TempDir::new().unwrap();
    let state_dir = TempDir::new().unwrap();
    let out_dir = TempDir::new().unwrap();

    let old_state = env::var_os("XDG_STATE_HOME");
    unsafe {
        env::set_var("XDG_STATE_HOME", state_dir.path());
    }

    let engine = Engine::start(EngineConfig {
        output_dir: out_dir.path().to_path_buf(),
        listen_port: 0,
        max_peers: 2,
        max_unchoked: 2,
        seed_ratio: None,
        no_seed: true,
        recheck_on_start: false,
    })
    .await
    .unwrap();

    let cfg = IpcConfig::from_unix_dir(sock_dir.path());
    let mut daemon = IpcDaemon::bind(engine.clone(), &cfg).await.unwrap();
    let (_tx, rx) = watch::channel(false);
    let daemon_task = tokio::spawn(async move { daemon.run(rx).await });

    // Send malformed datagram directly to daemon socket.
    let raw_sender = DatagramSender::unbound_for(&cfg.daemon).await.unwrap();
    let _ = raw_sender.send(&[0xFF, 0x00, 0xFE, 0x01]).await.unwrap();

    // Daemon must remain alive and respond to Hello + Shutdown.
    let mut client = IpcClient::bind(&cfg).await.unwrap();
    client.send_command(&ClientCommand::Hello).await.unwrap();
    let events = recv_until_hydration_end(&mut client).await;
    assert!(matches!(
        events.last(),
        Some(DaemonEvent::HydrationEnd { .. })
    ));

    client.send_command(&ClientCommand::Shutdown).await.unwrap();
    timeout(Duration::from_secs(5), daemon_task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    engine.shutdown().await;

    unsafe {
        match old_state {
            Some(v) => env::set_var("XDG_STATE_HOME", v),
            None => env::remove_var("XDG_STATE_HOME"),
        }
    }
}
