//! CLI smoke binary verifying CBOR round-trip serialization of [`qbit::torrent::State`].

use ciborium::into_writer;
use qbit::torrent::State;
use tokio::fs;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let path = std::env::temp_dir().join("qbit-cbor-smoke.cbor");
    let state = State::new();
    let mut encoded = Vec::new();
    into_writer(&state, &mut encoded)?;
    fs::write(&path, &encoded).await?;

    let raw = fs::read(&path).await?;
    let decoded = State::try_from(raw.as_slice())?;
    println!("round-tripped state with {} pieces", decoded.num_pieces());

    let _ = fs::remove_file(&path).await;
    Ok(())
}
