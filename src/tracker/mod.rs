use std::time::Duration;

use bytes::Bytes;
use tokio::sync::OnceCell;
use tracing::{debug, warn};

use crate::{
    cache::{Cache, CacheType},
    peer::{self, id::Id},
    torrent::{InfoHash, Metadata as Torrent},
};

static HTTP_CLIENT: OnceCell<reqwest::Client> = OnceCell::const_new();

async fn shared_http_client() -> Result<&'static reqwest::Client> {
    HTTP_CLIENT
        .get_or_try_init(|| async {
            reqwest::Client::builder()
                .timeout(Duration::from_secs(15))
                .build()
                .map_err(Error::from)
        })
        .await
}

/// Tracker error types.
pub mod error;
/// Bencoded tracker response decoding (BEP-3 / BEP-7 / BEP-23).
pub mod response;
/// BEP-15 UDP tracker announce client.
pub mod udp;

pub use error::{Error, Result};
pub use response::Response;

/// Lifecycle event reported to a tracker during an announce.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrackerEvent {
    /// Initial announce when starting a download/seed session.
    Started,
    /// Download transitioned to 100% completion.
    Completed,
    /// Graceful shutdown or pause announcement.
    Stopped,
}

impl TrackerEvent {
    /// Returns the wire query string representation of this event.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Started => "started",
            Self::Completed => "completed",
            Self::Stopped => "stopped",
        }
    }
}

/// Parameters sent in HTTP/HTTPS and UDP tracker announce requests.
#[derive(Debug, Clone)]
pub struct AnnounceParams {
    /// Target torrent info-hash.
    pub info_hash: InfoHash,
    /// Local client 20-byte peer ID.
    pub peer_id: Id,
    /// Local listening TCP port.
    pub port: u16,
    /// Cumulative bytes uploaded in this session.
    pub uploaded: u64,
    /// Cumulative bytes downloaded in this session.
    pub downloaded: u64,
    /// Estimated bytes remaining to complete the torrent.
    pub left: u64,
    /// Optional lifecycle event (`started`, `completed`, `stopped`).
    pub event: Option<TrackerEvent>,
    /// Desired peer count requested from the tracker.
    pub numwant: u32,
}

/// Formats an HTTP/HTTPS tracker announce URL, properly handling existing query strings
/// and enabling BEP-23 compact peer responses.
#[must_use]
pub fn build_http_url(base_url: &str, params: &AnnounceParams) -> String {
    let sep = if base_url.contains('?') { '&' } else { '?' };
    let mut url = format!(
        "{base_url}{sep}info_hash={}&peer_id={}&port={}&uploaded={}&downloaded={}&left={}&compact=1&numwant={}",
        params.info_hash.to_url_encoded(),
        params.peer_id.url_encoded(),
        params.port,
        params.uploaded,
        params.downloaded,
        params.left,
        params.numwant,
    );
    if let Some(ev) = params.event {
        url.push_str("&event=");
        url.push_str(ev.as_str());
    }
    url
}

fn default_announce_params(torrent: &Torrent) -> AnnounceParams {
    AnnounceParams {
        info_hash: torrent.info_hash,
        peer_id: *peer::ID,
        port: 6881,
        uploaded: 0,
        downloaded: 0,
        left: torrent.info.total_length(),
        event: Some(TrackerEvent::Started),
        numwant: 50,
    }
}

/// Builds a default announce URL for `torrent` (used by CLI diagnostics).
#[must_use]
pub fn get_url(torrent: &Torrent) -> String {
    let base = torrent
        .tracker_urls()
        .into_iter()
        .next()
        .unwrap_or_default();
    build_http_url(base, &default_announce_params(torrent))
}

/// Announces to a single tracker URL (`http://`, `https://`, or `udp://`).
///
/// # Errors
/// Returns [`Error`] if the scheme is unsupported, network fails, HTTP status is non-success,
/// or response decoding fails.
pub async fn announce_url(
    url: &str,
    params: &AnnounceParams,
) -> Result<Response> {
    announce_url_raw(url, params).await.map(|(resp, _)| resp)
}

async fn announce_url_raw(
    url: &str,
    params: &AnnounceParams,
) -> Result<(Response, Option<Bytes>)> {
    if url.starts_with("http://") || url.starts_with("https://") {
        let full_url = build_http_url(url, params);
        let bytes = fetch_tracker_bytes(&full_url).await?;
        let resp = Response::try_from(bytes.as_ref())?;
        Ok((resp, Some(bytes)))
    } else if url.starts_with("udp://") {
        let resp = udp::announce_udp(url, params).await?;
        Ok((resp, None))
    } else {
        Err(Error::UnsupportedScheme(url.to_string()))
    }
}

/// Announces across all tracker URLs listed in `torrent` until one succeeds.
///
/// # Errors
/// Returns [`Error::MissingTracker`] if `torrent` has no tracker URLs, or the last
/// tracker error if every tracker fails.
pub async fn announce(
    torrent: &Torrent,
    params: &AnnounceParams,
) -> Result<Response> {
    announce_with_raw(torrent, params)
        .await
        .map(|(resp, _)| resp)
}

async fn announce_with_raw(
    torrent: &Torrent,
    params: &AnnounceParams,
) -> Result<(Response, Option<Bytes>)> {
    let urls = torrent.tracker_urls();
    if urls.is_empty() {
        return Err(Error::MissingTracker);
    }

    let mut last_err = Error::MissingTracker;
    for url in urls {
        match announce_url_raw(url, params).await {
            Ok(ok) => return Ok(ok),
            Err(err) => {
                warn!(tracker = url, error = %err, "tracker announce failed; trying next");
                last_err = err;
            }
        }
    }
    Err(last_err)
}

/// Loads a fresh cached tracker response if valid, otherwise fetches from the
/// tracker(s) and refreshes the cache. Corrupt cache entries are automatically cleared.
///
/// # Errors
/// Returns [`Error`] if no tracker succeeds.
pub async fn load_cache_or_fetch_tracker(
    torrent: &Torrent,
) -> Result<Response> {
    let cache =
        Cache::new(CacheType::TrackerResponse, torrent.info_hash).await?;
    if let Some(response) =
        try_read_cached_response(&cache, torrent.info_hash).await
    {
        return Ok(response);
    }
    fetch_and_cache_response(torrent, &cache).await
}

async fn try_read_cached_response(
    cache: &Cache,
    info_hash: InfoHash,
) -> Option<Response> {
    if cache.is_empty().await {
        return None;
    }
    let bytes = cache.read().await.ok()?;
    match Response::try_from(bytes.as_ref()) {
        Ok(response) if cache.is_fresher_than(response.interval).await => {
            debug!(%info_hash, "using fresh cached tracker response");
            Some(response)
        }
        Ok(_) => {
            debug!(%info_hash, "cached tracker response expired");
            None
        }
        Err(err) => {
            warn!(%info_hash, error = %err, "corrupted tracker cache; clearing");
            let _ = cache.clear().await;
            None
        }
    }
}

async fn fetch_and_cache_response(
    torrent: &Torrent,
    cache: &Cache,
) -> Result<Response> {
    let params = default_announce_params(torrent);
    let (resp, raw_bytes) = announce_with_raw(torrent, &params).await?;
    if let Some(bytes) = raw_bytes {
        let _ = cache.update(&bytes).await;
    }
    Ok(resp)
}

/// Fetches raw tracker response bytes over HTTP/HTTPS, validating success status.
///
/// # Errors
/// Returns [`Error::Http`] on transport failure or [`Error::HttpStatus`] on non-2xx responses.
pub async fn fetch_tracker_bytes<T>(url: T) -> Result<Bytes>
where
    T: reqwest::IntoUrl,
{
    let client = shared_http_client().await?;
    let resp = client.get(url).send().await?;
    let status = resp.status();
    if !status.is_success() {
        return Err(Error::HttpStatus(status));
    }
    let bytes = resp.bytes().await?;
    Ok(bytes)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]
mod test {
    use std::net::SocketAddr;

    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::{TcpListener, TcpStream},
        task::JoinHandle,
    };

    use super::*;

    const VALID_RESPONSE_BODY: &[u8] = b"d8:intervali900e5:peersld2:ip11:77.79.169.44:porti18820eed2:ip12:82.197.75.394:porti40604eed2:ip14:64.135.236.1424:porti55304eed2:ip12:176.102.77.94:porti50413eed2:ip12:51.154.2.2404:porti12102eed2:ip14:193.77.135.1814:porti65382eed2:ip14:146.70.194.1084:porti56116eed2:ip13:70.175.76.2394:porti22222eed2:ip13:62.169.136.764:porti6881eeee";

    async fn server_that_responds_with_valid_response_body()
    -> (JoinHandle<()>, SocketAddr) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let server_addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut resp_buffer = [0u8; 1024];
            let _ = stream.read(&mut resp_buffer).await.unwrap();

            stream.write_all(VALID_RESPONSE_BODY).await.unwrap();
        });

        (handle, server_addr)
    }

    #[tokio::test]
    async fn send_get_request_and_parse_response() {
        let (handle, server_addr) =
            server_that_responds_with_valid_response_body().await;

        let mut peer_stream = TcpStream::connect(server_addr).await.unwrap();
        peer_stream
            .write_all(b"GET /announce HTTP/1.1\r\n\r\n")
            .await
            .unwrap();
        handle.await.unwrap();

        let mut response_buffer = Vec::new();
        peer_stream.read_to_end(&mut response_buffer).await.unwrap();

        assert!(Response::try_from(response_buffer.as_slice()).is_ok());
    }

    #[test]
    fn url_builder_handles_existing_query_separator() {
        let params = AnnounceParams {
            info_hash: InfoHash::from([0x12; 20]),
            peer_id: *peer::ID,
            port: 6881,
            uploaded: 100,
            downloaded: 200,
            left: 300,
            event: Some(TrackerEvent::Started),
            numwant: 50,
        };

        let plain =
            build_http_url("http://tracker.example.com/announce", &params);
        assert!(plain.contains("/announce?info_hash="));
        assert!(plain.contains("&compact=1"));
        assert!(plain.contains("&event=started"));

        let with_query = build_http_url(
            "http://tracker.example.com/announce?passkey=abc",
            &params,
        );
        assert!(with_query.contains("/announce?passkey=abc&info_hash="));
        assert!(!with_query.contains("??"));
    }
}
