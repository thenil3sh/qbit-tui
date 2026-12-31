//! CLI harness for parsing and pretty-printing a `.torrent` file.

use qbit::torrent::Metadata;

fn main() -> anyhow::Result<()> {
    let torrent = Metadata::from_file("test/debian.torrent")?;
    println!("{torrent:#?}");
    Ok(())
}
