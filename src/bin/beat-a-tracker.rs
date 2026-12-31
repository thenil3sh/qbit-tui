use qbit::{torrent::Metadata, tracker};

#[tokio::main]
async fn main() {
    let torrent = Metadata::from_file("test/debian.torrent").unwrap();

    let url = tracker::get_url(&torrent);

    let response = reqwest::get(url)
        .await
        .expect("Failed to send request")
        .bytes()
        .await
        .expect("Failed to get message body");

    println!("{}", String::from_utf8_lossy(&response));

    let resp = tracker::Response::try_from(response.as_ref()).unwrap();
    println!("{resp:?}");
}
