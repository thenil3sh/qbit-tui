//! CLI harness exercising cached tracker fetches and broadcast channels.

use std::time::Duration;

use qbit::{torrent::Metadata, tracker::load_cache_or_fetch_tracker};
use tokio::task::JoinSet;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let torrent = Metadata::from_file("test/debian.torrent")?;
    let response = load_cache_or_fetch_tracker(&torrent).await?;

    println!("{response:?}");

    let (sender, _) = tokio::sync::broadcast::channel::<u64>(4);
    let mut joinset = JoinSet::new();

    joinset.spawn({
        let mut receiver = sender.subscribe();
        async move {
            if let Ok(x) = receiver.recv().await {
                eprintln!("Received {x}");
            }
        }
    });

    joinset.spawn({
        let mut receiver = sender.subscribe();
        async move {
            if let Ok(x) = receiver.recv().await {
                eprintln!("Received two {x}");
            }
        }
    });

    joinset.spawn(async move {
        tokio::time::sleep(Duration::from_secs(1)).await;
        let _ = sender.send(69);
        eprintln!("Sent 69");

        tokio::time::sleep(Duration::from_secs(1)).await;
        let _ = sender.send(69);
        eprintln!("Sent 69");
    });

    joinset.join_all().await;
    Ok(())
}
