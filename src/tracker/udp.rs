use std::{
    net::{Ipv4Addr, Ipv6Addr, SocketAddr},
    time::Duration,
};

use rand::RngCore;
use tokio::{
    net::{UdpSocket, lookup_host},
    time::timeout,
};

use crate::{
    peer::Peer,
    tracker::{AnnounceParams, Error, Response, Result, TrackerEvent},
};

const PROTOCOL_ID: u64 = 0x0417_2710_1980;
const ACTION_CONNECT: u32 = 0;
const ACTION_ANNOUNCE: u32 = 1;
const ACTION_ERROR: u32 = 3;

/// Parses `udp://host:port[/...]` into `"host:port"` (supporting bracketed IPv6).
fn parse_udp_authority(url: &str) -> Result<&str> {
    let rest = url
        .strip_prefix("udp://")
        .ok_or_else(|| Error::InvalidUrl(url.to_string()))?;
    let authority = rest.split(['/', '?', '#']).next().unwrap_or(rest);
    if authority.is_empty() {
        return Err(Error::InvalidUrl(url.to_string()));
    }
    let has_port = if authority.starts_with('[') {
        authority
            .split_once("]:")
            .is_some_and(|(_, port)| !port.is_empty())
    } else {
        authority
            .split_once(':')
            .is_some_and(|(host, port)| !host.is_empty() && !port.is_empty())
    };
    if !has_port {
        return Err(Error::InvalidUrl(url.to_string()));
    }
    Ok(authority)
}

fn read_u32_be(slice: &[u8], offset: usize) -> Result<u32> {
    let end = offset
        .checked_add(4)
        .ok_or(Error::UdpProtocol("UDP response offset overflow"))?;
    let arr: [u8; 4] = slice
        .get(offset..end)
        .and_then(|s| s.try_into().ok())
        .ok_or(Error::UdpProtocol("short UDP response"))?;
    Ok(u32::from_be_bytes(arr))
}

fn read_u64_be(slice: &[u8], offset: usize) -> Result<u64> {
    let end = offset
        .checked_add(8)
        .ok_or(Error::UdpProtocol("UDP response offset overflow"))?;
    let arr: [u8; 8] = slice
        .get(offset..end)
        .and_then(|s| s.try_into().ok())
        .ok_or(Error::UdpProtocol("short UDP response"))?;
    Ok(u64::from_be_bytes(arr))
}

/// Performs a BEP-15 UDP tracker announce (`connect` + `announce`).
///
/// # Errors
/// Returns [`Error`] on DNS resolution failure, socket I/O error, timeout,
/// or malformed tracker response.
pub async fn announce_udp(
    url: &str,
    params: &AnnounceParams,
) -> Result<Response> {
    announce_udp_with_backoff(url, params, Duration::from_secs(15), 2).await
}

pub(crate) async fn announce_udp_with_backoff(
    url: &str,
    params: &AnnounceParams,
    base_timeout: Duration,
    max_retries: u32,
) -> Result<Response> {
    let authority = parse_udp_authority(url)?;
    let (socket, is_ipv6) = connect_udp_socket(authority).await?;

    let connection_id =
        connect_phase(&socket, base_timeout, max_retries).await?;
    announce_phase(
        &socket,
        is_ipv6,
        connection_id,
        params,
        base_timeout,
        max_retries,
    )
    .await
}

async fn connect_udp_socket(authority: &str) -> Result<(UdpSocket, bool)> {
    let addrs: Vec<SocketAddr> = lookup_host(authority).await?.collect();
    let mut last_err = None;
    for target_addr in addrs {
        let canonical = SocketAddr::new(
            target_addr.ip().to_canonical(),
            target_addr.port(),
        );
        let bind_addr = match canonical {
            SocketAddr::V4(_) => "0.0.0.0:0",
            SocketAddr::V6(_) => "[::]:0",
        };
        match UdpSocket::bind(bind_addr).await {
            Ok(socket) => match socket.connect(canonical).await {
                Ok(()) => return Ok((socket, canonical.is_ipv6())),
                Err(err) => last_err = Some(err),
            },
            Err(err) => last_err = Some(err),
        }
    }
    Err(last_err.map_or_else(
        || Error::InvalidUrl(format!("no address resolved for {authority}")),
        Error::from,
    ))
}

async fn connect_phase(
    socket: &UdpSocket,
    base_timeout: Duration,
    max_retries: u32,
) -> Result<u64> {
    let tx_id = rand::rng().next_u32();
    let req = encode_connect_request(tx_id);
    let mut resp = [0u8; 1024];

    let len = send_and_recv_with_backoff(
        socket,
        &req,
        &mut resp,
        base_timeout,
        max_retries,
    )
    .await?;
    parse_connect_response(resp.get(..len).unwrap_or_default(), tx_id)
}

async fn announce_phase(
    socket: &UdpSocket,
    is_ipv6: bool,
    connection_id: u64,
    params: &AnnounceParams,
    base_timeout: Duration,
    max_retries: u32,
) -> Result<Response> {
    let tx_id = rand::rng().next_u32();
    let req = encode_announce_request(connection_id, tx_id, params);
    let mut resp = [0u8; 4096];

    let len = send_and_recv_with_backoff(
        socket,
        &req,
        &mut resp,
        base_timeout,
        max_retries,
    )
    .await?;
    parse_announce_response(resp.get(..len).unwrap_or_default(), tx_id, is_ipv6)
}

async fn send_and_recv_with_backoff(
    socket: &UdpSocket,
    req: &[u8],
    resp: &mut [u8],
    base_timeout: Duration,
    max_retries: u32,
) -> Result<usize> {
    for attempt in 0..=max_retries {
        socket.send(req).await?;
        let shift = 1u32.checked_shl(attempt).unwrap_or(u32::MAX);
        let wait = base_timeout.saturating_mul(shift);
        match timeout(wait, socket.recv(resp)).await {
            Ok(Ok(len)) => return Ok(len),
            Ok(Err(e)) => return Err(e.into()),
            Err(_) if attempt < max_retries => {}
            Err(_) => return Err(Error::Timeout),
        }
    }
    Err(Error::Timeout)
}

fn encode_connect_request(tx_id: u32) -> Vec<u8> {
    let mut req = Vec::with_capacity(16);
    req.extend_from_slice(&PROTOCOL_ID.to_be_bytes());
    req.extend_from_slice(&ACTION_CONNECT.to_be_bytes());
    req.extend_from_slice(&tx_id.to_be_bytes());
    req
}

fn encode_announce_request(
    connection_id: u64,
    tx_id: u32,
    params: &AnnounceParams,
) -> Vec<u8> {
    let key = rand::rng().next_u32();
    let event_code: u32 = match params.event {
        None => 0,
        Some(TrackerEvent::Completed) => 1,
        Some(TrackerEvent::Started) => 2,
        Some(TrackerEvent::Stopped) => 3,
    };
    let num_want = i32::try_from(params.numwant).unwrap_or(50);

    let mut req = Vec::with_capacity(98);
    req.extend_from_slice(&connection_id.to_be_bytes());
    req.extend_from_slice(&ACTION_ANNOUNCE.to_be_bytes());
    req.extend_from_slice(&tx_id.to_be_bytes());
    req.extend_from_slice(params.info_hash.as_ref());
    req.extend_from_slice(params.peer_id.as_bytes());
    req.extend_from_slice(&params.downloaded.to_be_bytes());
    req.extend_from_slice(&params.left.to_be_bytes());
    req.extend_from_slice(&params.uploaded.to_be_bytes());
    req.extend_from_slice(&event_code.to_be_bytes());
    req.extend_from_slice(&0u32.to_be_bytes()); // ip = 0 (default)
    req.extend_from_slice(&key.to_be_bytes());
    req.extend_from_slice(&num_want.to_be_bytes());
    req.extend_from_slice(&params.port.to_be_bytes());
    req
}

fn parse_udp_header(packet: &[u8], expected_tx: u32) -> Result<u32> {
    if packet.len() < 8 {
        return Err(Error::UdpProtocol("short UDP tracker response"));
    }
    let action = read_u32_be(packet, 0)?;
    let resp_tx = read_u32_be(packet, 4)?;
    if resp_tx != expected_tx {
        return Err(Error::UdpProtocol(
            "transaction id mismatch in UDP response",
        ));
    }
    if action == ACTION_ERROR {
        let msg = String::from_utf8_lossy(packet.get(8..).unwrap_or_default())
            .into_owned();
        return Err(Error::FailureReason(msg));
    }
    Ok(action)
}

fn parse_connect_response(packet: &[u8], expected_tx: u32) -> Result<u64> {
    let action = parse_udp_header(packet, expected_tx)?;
    if action != ACTION_CONNECT || packet.len() < 16 {
        return Err(Error::UdpProtocol(
            "unexpected action or short UDP connect response",
        ));
    }
    read_u64_be(packet, 8)
}

fn parse_announce_response(
    packet: &[u8],
    expected_tx: u32,
    is_ipv6: bool,
) -> Result<Response> {
    let action = parse_udp_header(packet, expected_tx)?;
    if action != ACTION_ANNOUNCE || packet.len() < 20 {
        return Err(Error::UdpProtocol("invalid UDP announce response header"));
    }

    let interval = read_u32_be(packet, 8)?;
    let leechers = read_u32_be(packet, 12)?;
    let seeders = read_u32_be(packet, 16)?;
    let payload = packet.get(20..).unwrap_or_default();
    let peers = if is_ipv6 {
        parse_compact_udp_peers6(payload)?
    } else {
        parse_compact_udp_peers(payload)?
    };

    Ok(Response {
        interval,
        min_interval: None,
        complete: Some(seeders),
        incomplete: Some(leechers),
        peers,
    })
}

fn parse_compact_udp_peers(peers_raw: &[u8]) -> Result<Vec<Peer>> {
    if !peers_raw.len().is_multiple_of(6) {
        return Err(Error::UdpProtocol(
            "UDP compact peers payload not divisible by 6",
        ));
    }
    let (chunks, _) = peers_raw.as_chunks::<6>();
    Ok(chunks
        .iter()
        .map(|c| {
            Peer::new(
                Ipv4Addr::new(c[0], c[1], c[2], c[3]),
                u16::from_be_bytes([c[4], c[5]]),
            )
        })
        .collect())
}

fn parse_compact_udp_peers6(peers_raw: &[u8]) -> Result<Vec<Peer>> {
    if !peers_raw.len().is_multiple_of(18) {
        return Err(Error::UdpProtocol(
            "UDP compact IPv6 peers payload not divisible by 18",
        ));
    }
    let (chunks, _) = peers_raw.as_chunks::<18>();
    Ok(chunks
        .iter()
        .map(|c| {
            let ip = Ipv6Addr::from([
                c[0], c[1], c[2], c[3], c[4], c[5], c[6], c[7], c[8], c[9],
                c[10], c[11], c[12], c[13], c[14], c[15],
            ]);
            Peer::new(ip, u16::from_be_bytes([c[16], c[17]]))
        })
        .collect())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]
mod tests {
    use super::*;
    use crate::{peer, torrent::InfoHash};

    #[tokio::test]
    async fn udp_tracker_connect_and_announce_over_loopback() {
        let server = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let addr = server.local_addr().unwrap();

        let srv_task = tokio::spawn(async move {
            let mut buf = [0u8; 256];
            // 1. Connect request
            let (len, from) = server.recv_from(&mut buf).await.unwrap();
            assert_eq!(len, 16);
            let tx_id = &buf[12..16];
            let conn_id = 0x1122_3344_5566_7788u64;
            let mut conn_resp = [0u8; 16];
            conn_resp[0..4].copy_from_slice(&0u32.to_be_bytes());
            conn_resp[4..8].copy_from_slice(tx_id);
            conn_resp[8..16].copy_from_slice(&conn_id.to_be_bytes());
            server.send_to(&conn_resp, from).await.unwrap();

            // 2. Announce request
            let (len, from) = server.recv_from(&mut buf).await.unwrap();
            assert_eq!(len, 98);
            let tx_id = &buf[12..16];
            let mut ann_resp = Vec::with_capacity(26);

            ann_resp.extend_from_slice(&1u32.to_be_bytes());
            ann_resp.extend_from_slice(tx_id);
            ann_resp.extend_from_slice(&600u32.to_be_bytes()); // interval
            ann_resp.extend_from_slice(&3u32.to_be_bytes()); // leechers
            ann_resp.extend_from_slice(&7u32.to_be_bytes()); // seeders
            ann_resp.extend_from_slice(&[127, 0, 0, 1, 0x1A, 0xE1]); // 127.0.0.1:6881
            server.send_to(&ann_resp, from).await.unwrap();
        });

        let url = format!("udp://127.0.0.1:{}/announce", addr.port());
        let params = AnnounceParams {
            info_hash: InfoHash::from([0xAA; 20]),
            peer_id: *peer::ID,
            port: 6881,
            uploaded: 0,
            downloaded: 0,
            left: 16384,
            event: Some(TrackerEvent::Started),
            numwant: 50,
        };

        let resp = announce_udp_with_backoff(
            &url,
            &params,
            Duration::from_millis(500),
            1,
        )
        .await
        .unwrap();
        assert_eq!(resp.interval, 600);
        assert_eq!(resp.complete, Some(7));
        assert_eq!(resp.incomplete, Some(3));
        assert_eq!(resp.peers, vec![Peer::new(Ipv4Addr::LOCALHOST, 6881)]);
        srv_task.await.unwrap();
    }

    #[tokio::test]
    async fn udp_tracker_connect_and_announce_over_ipv6_loopback() {
        let Ok(server) = UdpSocket::bind("[::1]:0").await else {
            return;
        };
        let addr = server.local_addr().unwrap();

        let srv_task = tokio::spawn(async move {
            let mut buf = [0u8; 256];
            let (len, from) = server.recv_from(&mut buf).await.unwrap();
            assert_eq!(len, 16);
            let tx_id = &buf[12..16];
            let conn_id = 0x1122_3344_5566_7788u64;
            let mut conn_resp = [0u8; 16];
            conn_resp[0..4].copy_from_slice(&0u32.to_be_bytes());
            conn_resp[4..8].copy_from_slice(tx_id);
            conn_resp[8..16].copy_from_slice(&conn_id.to_be_bytes());
            server.send_to(&conn_resp, from).await.unwrap();

            let (len, from) = server.recv_from(&mut buf).await.unwrap();
            assert_eq!(len, 98);
            let tx_id = &buf[12..16];
            let mut ann_resp = Vec::with_capacity(38);
            ann_resp.extend_from_slice(&1u32.to_be_bytes());
            ann_resp.extend_from_slice(tx_id);
            ann_resp.extend_from_slice(&900u32.to_be_bytes());
            ann_resp.extend_from_slice(&1u32.to_be_bytes());
            ann_resp.extend_from_slice(&2u32.to_be_bytes());
            ann_resp.extend_from_slice(&Ipv6Addr::LOCALHOST.octets());
            ann_resp.extend_from_slice(&6881u16.to_be_bytes());
            server.send_to(&ann_resp, from).await.unwrap();
        });

        let url = format!("udp://[::1]:{}/announce", addr.port());
        let params = AnnounceParams {
            info_hash: InfoHash::from([0xBB; 20]),
            peer_id: *peer::ID,
            port: 6881,
            uploaded: 0,
            downloaded: 0,
            left: 16384,
            event: Some(TrackerEvent::Started),
            numwant: 50,
        };

        let resp = announce_udp_with_backoff(
            &url,
            &params,
            Duration::from_millis(500),
            1,
        )
        .await
        .unwrap();
        assert_eq!(resp.interval, 900);
        assert_eq!(resp.peers, vec![Peer::new(Ipv6Addr::LOCALHOST, 6881)]);
        srv_task.await.unwrap();
    }

    #[test]
    fn parse_udp_authority_validates_ipv4_and_bracketed_ipv6() {
        assert_eq!(
            parse_udp_authority("udp://[::1]:6969/announce").unwrap(),
            "[::1]:6969"
        );
        assert_eq!(
            parse_udp_authority("udp://tracker.example.com:1337?x=1").unwrap(),
            "tracker.example.com:1337"
        );
        assert!(parse_udp_authority("udp://[::1]/announce").is_err());
        assert!(
            parse_udp_authority("udp://tracker.example.com/announce").is_err()
        );
    }
}
