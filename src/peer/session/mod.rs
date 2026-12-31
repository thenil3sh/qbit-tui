mod core;
mod error;
mod event;
pub(crate) mod interest;
mod piece;
mod protocol;
mod runtime;

pub use core::{ChokingMode, CoordinatorHandles, Session, SessionContext};
pub use error::{Error, Result};
pub(crate) use event::Event;
pub(crate) use piece::Piece;

#[cfg(test)]
mod tests {
    use std::{
        env,
        net::Ipv4Addr,
        sync::{Arc, Mutex},
        time::Duration,
    };

    use serde_bytes::ByteBuf;
    use serial_test::serial;
    use sha1::{Digest, Sha1};
    use tempfile::TempDir;
    use tokio::{fs, net::TcpListener, time::timeout};

    use super::Session;
    use crate::{
        peer::{Connection, Handshake, Peer},
        torrent::{
            Committer, FileLayout, Info, InfoHash, State,
            info::{FileMode, InfoFile, NormalisedInfo},
        },
    };

    #[tokio::test]
    #[serial]
    async fn two_peer_loopback_multi_file_download_and_seed() {
        let state_temp = TempDir::new().unwrap();
        let seeder_dir = TempDir::new().unwrap();
        let leecher_dir = TempDir::new().unwrap();

        let old_state = env::var_os("XDG_STATE_HOME");
        unsafe {
            env::set_var("XDG_STATE_HOME", state_temp.path());
        }

        // 2 files spanning 3 pieces (piece_length = 20_000, > 16384 so multi-block pieces too!)
        let file1_data: Vec<u8> =
            (0..25_000u32).map(|i| (i % 251) as u8).collect();
        let file2_data: Vec<u8> =
            (0..22_000u32).map(|i| ((i * 7) % 241) as u8).collect();
        let mut full_data = Vec::new();
        full_data.extend_from_slice(&file1_data);
        full_data.extend_from_slice(&file2_data);

        let piece_len = 20_000u32;
        let mut pieces = Vec::new();
        for chunk in full_data.chunks(piece_len as usize) {
            pieces.extend_from_slice(&Sha1::digest(chunk));
        }

        let raw_info = Info {
            name: "swarm_fixture".to_string(),
            piece_length: piece_len,
            pieces: ByteBuf::from(pieces),
            file_mode: FileMode::Multiple {
                files: vec![
                    InfoFile {
                        length: file1_data.len() as u64,
                        path: vec!["sub".to_string(), "one.bin".to_string()],
                    },
                    InfoFile {
                        length: file2_data.len() as u64,
                        path: vec!["two.bin".to_string()],
                    },
                ],
            },
        };

        let seeder_hash = InfoHash::from([0x55; 20]);
        let seeder_info = NormalisedInfo::try_new(&raw_info, seeder_hash)
            .unwrap()
            .atomic();
        let seeder_layout = FileLayout::build(seeder_dir.path(), &seeder_info)
            .unwrap()
            .atomic();

        // Populate seeder's finalized files & state
        for (entry, data) in
            seeder_layout.files().iter().zip([&file1_data, &file2_data])
        {
            fs::create_dir_all(entry.final_path.parent().unwrap())
                .await
                .unwrap();
            fs::write(&entry.final_path, data).await.unwrap();
        }
        let mut seeder_state = State::try_from(seeder_info.as_ref()).unwrap();
        for idx in 0..seeder_info.num_pieces() {
            seeder_state.mark_piece_complete(idx).unwrap();
        }
        assert!(seeder_state.is_complete());
        let seeder_state = Arc::new(Mutex::new(seeder_state));
        let (_seeder_committer, seeder_committer_handle) = Committer::new(
            seeder_state.clone(),
            seeder_hash,
            seeder_info.clone(),
            seeder_layout.clone(),
        );

        // Setup leecher with a distinct state hash or clean state
        let leecher_info = NormalisedInfo::try_new(&raw_info, seeder_hash)
            .unwrap()
            .atomic();
        let leecher_layout =
            FileLayout::build(leecher_dir.path(), &leecher_info)
                .unwrap()
                .atomic();
        let leecher_state = Arc::new(Mutex::new(
            State::try_from(leecher_info.as_ref()).unwrap(),
        ));
        let (mut leecher_committer, leecher_committer_handle) = Committer::new(
            leecher_state.clone(),
            seeder_hash,
            leecher_info.clone(),
            leecher_layout.clone(),
        );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let seeder_task = tokio::spawn({
            let seeder_rx = seeder_committer_handle.subscribe();
            let seeder_tx = seeder_committer_handle.sender();
            async move {
                let (sock, peer_addr) = listener.accept().await.unwrap();
                let mut conn = Connection::from_stream(
                    Peer::new(Ipv4Addr::LOCALHOST, peer_addr.port()),
                    sock,
                );
                let (hash, _) = conn.read_inbound_handshake().await.unwrap();
                assert_eq!(hash, seeder_hash);
                conn.send_handshake(&Handshake::new(&seeder_hash))
                    .await
                    .unwrap();

                let mut session = Session::new(
                    conn,
                    seeder_info,
                    seeder_layout,
                    seeder_state,
                    seeder_tx,
                    seeder_rx,
                );
                let _ = session.run().await;
            }
        });

        let leecher_rx = leecher_committer_handle.subscribe();
        let leecher_tx = leecher_committer_handle.sender();
        drop(leecher_committer_handle);
        let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
        let committer_handle = tokio::spawn(async move {
            leecher_committer
                .run_with_shutdown(shutdown_rx)
                .await
                .unwrap();
        });

        let mut leecher_conn =
            Connection::connect(Peer::new(Ipv4Addr::LOCALHOST, addr.port()))
                .await
                .unwrap();
        leecher_conn
            .handshake(Handshake::new(&seeder_hash))
            .await
            .unwrap();

        let mut leecher_session = Session::new(
            leecher_conn,
            leecher_info.clone(),
            leecher_layout.clone(),
            leecher_state.clone(),
            leecher_tx,
            leecher_rx,
        );

        let leecher_task = tokio::spawn(async move {
            let _ = leecher_session.run().await;
        });

        // Wait until leecher finishes all pieces and committer finalizes files
        timeout(Duration::from_secs(5), async {
            loop {
                if leecher_state.lock().unwrap().is_complete()
                    && leecher_layout
                        .files()
                        .iter()
                        .all(|f| f.final_path.exists())
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("leecher did not complete download within timeout");

        // Signal committer shutdown and wait for clean exit
        let _ = shutdown_tx.send(true);
        leecher_task.abort();
        seeder_task.abort();
        committer_handle.await.unwrap();

        let got_file1 = fs::read(&leecher_layout.files()[0].final_path)
            .await
            .unwrap();
        let got_file2 = fs::read(&leecher_layout.files()[1].final_path)
            .await
            .unwrap();
        assert_eq!(got_file1, file1_data);
        assert_eq!(got_file2, file2_data);

        unsafe {
            match old_state {
                Some(v) => env::set_var("XDG_STATE_HOME", v),
                None => env::remove_var("XDG_STATE_HOME"),
            }
        }
    }
}
