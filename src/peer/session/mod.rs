mod core;
mod error;
pub(crate) mod interest;
mod piece;
mod protocol;
mod runtime;

pub use core::{ChokingMode, CoordinatorHandles, Session, SessionContext};
pub use error::{Error, Result};
pub(crate) use piece::Piece;

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]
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
    use tokio::{
        fs,
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
        time::timeout,
    };

    use super::{CoordinatorHandles, Session, SessionContext};
    use crate::{
        peer::{
            Connection, Handshake, Message, Peer, SessionError,
            choking::ChokeCoordinator,
        },
        torrent::{
            CommitEvent, Committer, FileLayout, Info, InfoHash, PiecePicker,
            State,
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
        let file1_data: Vec<u8> = (0..25_000u32)
            .map(|i| u8::try_from(i % 251).unwrap())
            .collect();
        let file2_data: Vec<u8> = (0..22_000u32)
            .map(|i| u8::try_from((i * 7) % 241).unwrap())
            .collect();
        let mut full_data = Vec::new();
        full_data.extend_from_slice(&file1_data);
        full_data.extend_from_slice(&file2_data);

        let piece_len = 20_000u32;
        let mut pieces = Vec::new();
        for chunk in full_data.chunks(usize::try_from(piece_len).unwrap()) {
            pieces.extend_from_slice(&Sha1::digest(chunk));
        }

        let raw_info = Info {
            name: "swarm_fixture".to_string(),
            piece_length: piece_len,
            pieces: ByteBuf::from(pieces),
            file_mode: FileMode::Multiple {
                files: vec![
                    InfoFile {
                        length: u64::try_from(file1_data.len()).unwrap(),
                        path: vec!["sub".to_string(), "one.bin".to_string()],
                    },
                    InfoFile {
                        length: u64::try_from(file2_data.len()).unwrap(),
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

    #[tokio::test]
    async fn session_inactivity_deadline_expires_despite_keepalive_ticks() {
        let out_dir = TempDir::new().unwrap();
        let raw_info = Info {
            name: "idle.bin".to_string(),
            piece_length: 16_384,
            pieces: ByteBuf::from(vec![0u8; 20]),
            file_mode: FileMode::Single { length: 16_384 },
        };
        let hash = InfoHash::from([0x31; 20]);
        let info = NormalisedInfo::try_new(&raw_info, hash).unwrap().atomic();
        let layout = FileLayout::build(out_dir.path(), &info).unwrap().atomic();
        let state =
            Arc::new(Mutex::new(State::try_from(info.as_ref()).unwrap()));
        let (commit_tx, _) = tokio::sync::mpsc::channel(4);
        let (_btx, commit_rx) = tokio::sync::broadcast::channel(4);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 512];
            // Read client handshake/bitfield/choke/keepalives without ever replying.
            while sock.read(&mut buf).await.unwrap_or(0) > 0 {}
        });

        let conn =
            Connection::connect(Peer::new(Ipv4Addr::LOCALHOST, addr.port()))
                .await
                .unwrap();
        let mut session =
            Session::new(conn, info, layout, state, commit_tx, commit_rx);

        let err = session
            .run_with_timeouts(
                Duration::from_millis(25),
                Duration::from_millis(80),
                Duration::from_secs(5),
            )
            .await
            .unwrap_err();
        assert!(matches!(err, SessionError::TimeOut));
        server.abort();
    }

    #[tokio::test]
    async fn session_snub_timeout_cancels_and_releases_in_flight_piece() {
        let out_dir = TempDir::new().unwrap();
        let raw_info = Info {
            name: "snub.bin".to_string(),
            piece_length: 16_384,
            pieces: ByteBuf::from(vec![0u8; 20]),
            file_mode: FileMode::Single { length: 16_384 },
        };
        let hash = InfoHash::from([0x32; 20]);
        let info = NormalisedInfo::try_new(&raw_info, hash).unwrap().atomic();
        let layout = FileLayout::build(out_dir.path(), &info).unwrap().atomic();
        let state =
            Arc::new(Mutex::new(State::try_from(info.as_ref()).unwrap()));
        let (commit_tx, _) = tokio::sync::mpsc::channel(4);
        let (_btx, commit_rx) = tokio::sync::broadcast::channel(4);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            // Send Bitfield([0x80]) + Unchoke, then stay silent on Request.
            sock.write_all(&Message::Bitfield(vec![0x80].into()).encode())
                .await
                .unwrap();
            sock.write_all(&Message::Unchoke.encode()).await.unwrap();
            let mut buf = [0u8; 512];
            while sock.read(&mut buf).await.unwrap_or(0) > 0 {}
        });

        let conn =
            Connection::connect(Peer::new(Ipv4Addr::LOCALHOST, addr.port()))
                .await
                .unwrap();
        let mut session = Session::new(
            conn,
            info,
            layout,
            state.clone(),
            commit_tx,
            commit_rx,
        );

        let err = session
            .run_with_timeouts(
                Duration::from_secs(5),
                Duration::from_secs(5),
                Duration::from_millis(60),
            )
            .await
            .unwrap_err();
        assert!(matches!(err, SessionError::TimeOut));
        assert!(!state.lock().unwrap().is_in_flight(0));
        server.abort();
    }

    #[tokio::test]
    async fn session_reconciles_current_piece_after_broadcast_lag() {
        let out_dir = TempDir::new().unwrap();
        let raw_info = Info {
            name: "lag.bin".to_string(),
            piece_length: 16_384,
            pieces: ByteBuf::from(vec![0u8; 40]),
            file_mode: FileMode::Single { length: 32_768 },
        };
        let hash = InfoHash::from([0x33; 20]);
        let info = NormalisedInfo::try_new(&raw_info, hash).unwrap().atomic();
        let layout = FileLayout::build(out_dir.path(), &info).unwrap().atomic();
        let state =
            Arc::new(Mutex::new(State::try_from(info.as_ref()).unwrap()));
        let (commit_tx, _) = tokio::sync::mpsc::channel(4);
        // Tiny capacity = 1 so sending 3 events guarantees RecvError::Lagged
        let (btx, commit_rx) = tokio::sync::broadcast::channel(1);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 512];
            while sock.read(&mut buf).await.unwrap_or(0) > 0 {}
        });

        let conn =
            Connection::connect(Peer::new(Ipv4Addr::LOCALHOST, addr.port()))
                .await
                .unwrap();
        let mut session = Session::new(
            conn,
            info,
            layout,
            state.clone(),
            commit_tx,
            commit_rx,
        );
        session.current_piece = Some(crate::peer::Piece::new(0, 16_384));
        state.lock().unwrap().mark_piece_complete(0).unwrap();

        let _ = btx.send(CommitEvent::PieceCommit(0));
        let _ = btx.send(CommitEvent::PieceCommit(1));
        assert!(matches!(
            session.commit_rx.recv().await,
            Err(tokio::sync::broadcast::error::RecvError::Lagged(_))
        ));

        session.reconcile_lagged_commits().await.unwrap();
        assert!(session.current_piece.is_none());
        server.abort();
    }

    struct TestSwarmFixture {
        info: Arc<NormalisedInfo>,
        layout: Arc<FileLayout>,
        state: Arc<Mutex<State>>,
        picker: Arc<Mutex<PiecePicker>>,
        commit_tx: tokio::sync::mpsc::Sender<crate::torrent::CommitJob>,
        btx: tokio::sync::broadcast::Sender<CommitEvent>,
        piece_released_tx: tokio::sync::watch::Sender<()>,
        choker: ChokeCoordinator,
    }

    impl TestSwarmFixture {
        fn new(out_dir: &std::path::Path, hash_byte: u8) -> Self {
            let raw_info = Info {
                name: "wakeup.bin".to_string(),
                piece_length: 16_384,
                pieces: ByteBuf::from(vec![0u8; 20]),
                file_mode: FileMode::Single { length: 16_384 },
            };
            let hash = InfoHash::from([hash_byte; 20]);
            let info =
                NormalisedInfo::try_new(&raw_info, hash).unwrap().atomic();
            let layout = FileLayout::build(out_dir, &info).unwrap().atomic();
            let state =
                Arc::new(Mutex::new(State::try_from(info.as_ref()).unwrap()));
            let picker =
                Arc::new(Mutex::new(PiecePicker::new(info.num_pieces())));
            let (commit_tx, _) = tokio::sync::mpsc::channel(4);
            let (btx, _) = tokio::sync::broadcast::channel(4);
            let (piece_released_tx, _) = tokio::sync::watch::channel(());
            Self {
                info,
                layout,
                state,
                picker,
                commit_tx,
                btx,
                piece_released_tx,
                choker: ChokeCoordinator::new(2),
            }
        }

        fn make_session(&mut self, conn: Connection) -> Session {
            let addr = conn.peer.socket_addr();
            let (_, metrics, cmd_rx) = self.choker.register(addr, None);
            Session::with_coordinator(
                conn,
                SessionContext {
                    torrent_info: self.info.clone(),
                    file_layout: self.layout.clone(),
                    state: self.state.clone(),
                    commit_tx: self.commit_tx.clone(),
                    commit_rx: self.btx.subscribe(),
                },
                CoordinatorHandles {
                    picker: self.picker.clone(),
                    metrics,
                    cmd_rx,
                    piece_released_tx: self.piece_released_tx.clone(),
                    in_flight_tx: None,
                },
            )
        }
    }

    #[tokio::test]
    async fn idle_unchoked_session_wakes_immediately_when_in_flight_released() {
        let out_dir = TempDir::new().unwrap();
        let mut fx = TestSwarmFixture::new(out_dir.path(), 0x34);

        // Prevent idle session from reserving piece 0 initially so it rests idle in select!.
        fx.state.lock().unwrap().mark_pending_commit(0);

        let listener_b = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr_b = listener_b.local_addr().unwrap();
        let (req_tx, req_rx) = tokio::sync::oneshot::channel::<Message>();
        let server_b = tokio::spawn(async move {
            let (mut sock, _) = listener_b.accept().await.unwrap();
            sock.write_all(&Message::Bitfield(vec![0x80].into()).encode())
                .await
                .unwrap();
            sock.write_all(&Message::Unchoke.encode()).await.unwrap();
            let mut peer_conn = Connection::from_stream(
                Peer::new(Ipv4Addr::LOCALHOST, addr_b.port()),
                sock,
            );
            loop {
                let msg = peer_conn.read_message().await.unwrap();
                if matches!(msg, Message::Request { .. }) {
                    let _ = req_tx.send(msg);
                    break;
                }
            }
        });

        let conn_b =
            Connection::connect(Peer::new(Ipv4Addr::LOCALHOST, addr_b.port()))
                .await
                .unwrap();
        let mut session_b = fx.make_session(conn_b);
        let task_b = tokio::spawn(async move {
            let _ = session_b
                .run_with_timeouts(
                    Duration::from_secs(60),
                    Duration::from_secs(60),
                    Duration::from_secs(60),
                )
                .await;
        });

        // Give session_b a moment to process Bitfield+Unchoke and settle in select! idle.
        tokio::time::sleep(Duration::from_millis(40)).await;

        // Session A holds piece 0 in_flight and then disconnects without committing.
        let listener_a = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr_a = listener_a.local_addr().unwrap();
        let server_a = tokio::spawn(async move {
            let (sock, _) = listener_a.accept().await.unwrap();
            drop(sock);
        });
        let conn_a =
            Connection::connect(Peer::new(Ipv4Addr::LOCALHOST, addr_a.port()))
                .await
                .unwrap();
        let mut session_a = fx.make_session(conn_a);
        {
            let mut st = fx.state.lock().unwrap();
            st.clear_pending_commit(0);
            st.add_in_flight(0);
        }
        session_a.current_piece = Some(crate::peer::Piece::new(0, 16_384));
        let _ = session_a
            .run_with_timeouts(
                Duration::from_secs(60),
                Duration::from_secs(60),
                Duration::from_secs(60),
            )
            .await;

        // Session B must wake immediately (well under 60s keepalive) and request piece 0.
        let req_msg = timeout(Duration::from_secs(1), req_rx)
            .await
            .expect("idle session did not wake up on piece release")
            .unwrap();
        assert_eq!(
            req_msg,
            Message::Request {
                index: 0,
                offset: 0,
                length: 16_384,
            }
        );

        task_b.abort();
        server_a.abort();
        server_b.abort();
    }
}
