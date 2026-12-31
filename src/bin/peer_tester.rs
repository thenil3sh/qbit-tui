//! Standalone integration harness for testing `PeerSession` + `Committer` against live peers.

use std::{
    env,
    sync::{
        Arc, Mutex as StdMutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use qbit::{
    peer::{Handshake, PeerSession},
    torrent::{Committer, FileLayout, Metadata, State, info::NormalisedInfo},
    tracker,
};
use tokio::{sync::Mutex, task::JoinSet, time::timeout};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let torrent = Arc::new(Metadata::from_file("test/debian.torrent")?);
    let info = NormalisedInfo::try_from(torrent.as_ref())?.atomic();
    let state: Arc<StdMutex<State>> =
        Arc::new(StdMutex::new(State::load_or_new_for_info(&info).await?));
    let out_dir = env::current_dir()?;
    let file_layout = Arc::new(FileLayout::build(&out_dir, &info)?);
    let peers: tracker::Response =
        tracker::load_cache_or_fetch_tracker(&torrent).await?;

    let connection_list = Arc::new(Mutex::new(Vec::new()));
    let mut join_set = JoinSet::new();
    let (mut committer, committer_handle) = Committer::new(
        state.clone(),
        torrent.info_hash,
        info.clone(),
        file_layout.clone(),
    );

    for (index, &peer) in peers.peers.iter().enumerate() {
        let handshake = Handshake::new(&torrent.info_hash);
        let timeout_session = timeout(Duration::from_secs(10), {
            let connection_list = connection_list.clone();
            async move {
                if let Ok(mut connection) = peer.connect().await
                    && connection.handshake(handshake).await.is_ok()
                {
                    eprintln!("Peer {index:2} handshake success!!");
                    let mut connection_list = connection_list.lock().await;
                    connection_list.push(connection);
                }
            }
        });
        join_set.spawn(async move {
            if timeout_session.await.is_err() {
                println!("Peer {index} : Timed out");
            }
        });
    }
    join_set.join_all().await;

    let connection_list = {
        let mut guard = connection_list.lock().await;
        std::mem::take(&mut *guard)
    };
    println!(
        "\x1b[32m{} peers responded, in total\x1b[0m",
        connection_list.len()
    );

    let mut join_set = JoinSet::new();
    let count = Arc::new(AtomicUsize::new(0));
    for conn in connection_list {
        join_set.spawn({
            let state = state.clone();
            let info = info.clone();
            let file_layout = file_layout.clone();
            let count = count.clone();
            let receiver = committer_handle.subscribe();
            let sender = committer_handle.sender();
            async move {
                let mut session = PeerSession::new(
                    conn,
                    info,
                    file_layout,
                    state,
                    sender,
                    receiver,
                );
                if let Err(x) = session.run().await {
                    eprintln!("\x1b[033mSession Error {x:?}\x1b[0m");
                }
                count.fetch_add(1, Ordering::Relaxed);
            }
        });
    }
    drop(committer_handle);

    join_set.spawn(async move {
        if let Err(err) = committer.run().await {
            eprintln!("Committer error: {err}");
        }
    });

    join_set.join_all().await;
    eprintln!(
        "All connections closed, {} failed",
        count.load(Ordering::Relaxed)
    );
    Ok(())
}
