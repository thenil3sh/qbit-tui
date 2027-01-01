//! End-to-end process tests for the `qbitd` binary over two-datagram-socket IPC.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

use std::{
    net::SocketAddr,
    path::Path,
    process::{Child, Command, Stdio},
    time::Duration,
};

use qbit::ipc::{
    ClientCommand, CommandKind, DaemonEvent, DatagramListener, IpcClient,
    IpcConfig, IpcEndpoint,
};
use sha1::{Digest, Sha1};
use tempfile::TempDir;
use tokio::{fs, time::timeout};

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
    .expect("timed out waiting for DaemonEvent from qbitd")
}

fn spawn_qbitd(out_dir: &Path, state_dir: &Path, cfg: &IpcConfig) -> Child {
    Command::new(env!("CARGO_BIN_EXE_qbitd"))
        .arg("--port")
        .arg("0")
        .arg("--output")
        .arg(out_dir)
        .arg("--daemon-socket")
        .arg(cfg.daemon.to_string())
        .arg("--ui-socket")
        .arg(cfg.ui.to_string())
        .env("XDG_STATE_HOME", state_dir)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("failed to spawn qbitd binary")
}

async fn exercise_qbitd_lifecycle(cfg: &IpcConfig) {
    let state_dir = TempDir::new().unwrap();
    let out_dir = TempDir::new().unwrap();
    let torrent_dir = TempDir::new().unwrap();

    let torrent_path = torrent_dir.path().join("sample.torrent");
    fs::write(
        &torrent_path,
        build_single_torrent_bytes(
            "http://127.0.0.1:9/announce",
            "sample.bin",
            16_384,
            &vec![0x5A; 16_384],
        ),
    )
    .await
    .unwrap();

    let mut child = spawn_qbitd(out_dir.path(), state_dir.path(), cfg);
    let mut client = IpcClient::bind(cfg).await.unwrap();

    // Retry Hello until qbitd binds daemon socket and replies with HydrationEnd.
    timeout(Duration::from_secs(5), async {
        let mut ticker = tokio::time::interval(Duration::from_millis(50));
        loop {
            tokio::select! {
                _ = ticker.tick() => {
                    let _ = client.send_command(&ClientCommand::Hello).await;
                }
                ev = client.recv_event() => {
                    if matches!(ev, Ok(DaemonEvent::HydrationEnd { .. })) {
                        break;
                    }
                }
            }
        }
    })
    .await
    .expect("qbitd did not reply with HydrationEnd in time");

    // Invalid torrent yields CommandFeedback { ok: false }.
    client
        .send_command(&ClientCommand::AddTorrent {
            path: Path::new("/nonexistent/does-not-exist.torrent")
                .to_path_buf(),
        })
        .await
        .unwrap();
    let _ = recv_until(&mut client, |e| {
        matches!(
            e,
            DaemonEvent::CommandFeedback {
                command: CommandKind::AddTorrent,
                ok: false,
                message: Some(_),
            }
        )
    })
    .await;

    // Valid torrent yields CommandFeedback { ok: true } and TorrentAdded.
    client
        .send_command(&ClientCommand::AddTorrent { path: torrent_path })
        .await
        .unwrap();
    let _ = recv_until(&mut client, |e| {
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
    let _ = recv_until(&mut client, |e| {
        matches!(e, DaemonEvent::TorrentAdded(meta) if meta.name == "sample.bin")
    })
    .await;

    // Shutdown command cleanly terminates qbitd.
    client.send_command(&ClientCommand::Shutdown).await.unwrap();
    let status = timeout(Duration::from_secs(5), async {
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                return status;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("qbitd did not shut down in time");
    assert!(status.success());
}

#[cfg(unix)]
#[tokio::test]
async fn qbitd_binary_unix_lifecycle_and_socket_cleanup() {
    let sock_dir = TempDir::new().unwrap();
    let cfg = IpcConfig::from_unix_dir(sock_dir.path());
    exercise_qbitd_lifecycle(&cfg).await;
    assert!(
        !cfg.daemon.unix_path().unwrap().exists(),
        "qbitd.sock should be removed on shutdown"
    );
}

#[tokio::test]
async fn qbitd_binary_udp_lifecycle() {
    let d_probe = DatagramListener::bind(&IpcEndpoint::Udp(SocketAddr::from(
        ([127, 0, 0, 1], 0),
    )))
    .await
    .unwrap();
    let daemon_ep = d_probe.local_endpoint().unwrap();
    drop(d_probe);

    let u_probe = DatagramListener::bind(&IpcEndpoint::Udp(SocketAddr::from(
        ([127, 0, 0, 1], 0),
    )))
    .await
    .unwrap();
    let ui_ep = u_probe.local_endpoint().unwrap();
    drop(u_probe);

    let cfg = IpcConfig::new(daemon_ep, ui_ep);
    exercise_qbitd_lifecycle(&cfg).await;
}
