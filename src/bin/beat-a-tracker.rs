//! CLI harness for querying a torrent's HTTP tracker and decoding the response.

use qbit::{torrent::Metadata, tracker};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let torrent = Metadata::from_file("test/debian.torrent")?;
    let url = tracker::get_url(&torrent);
    let response = tracker::fetch_tracker_bytes(&url).await?;

    println!("{}", String::from_utf8_lossy(&response));

    let resp = tracker::Response::try_from(response.as_ref())?;
    println!("{resp:?}");
    Ok(())
}
