use std::{net::Ipv4Addr, time::Duration};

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

/// Parses `udp://host:port[/...]` into `"host:port"`.
fn parse_udp_authority(url: &str) -> Result<&str> {
    let rest = url
        .strip_prefix("udp://")
        .ok_or_else(|| Error::InvalidUrl(url.to_string()))?;
    let authority = rest.split(['/', '?']).next().unwrap_or(rest);
    if authority.is_empty() || !authority.contains(':') {
        return Err(Error::InvalidUrl(url.to_string()));
    }
    Ok(authority)
}

fn read_u32_be(slice: &[u8], offset: usize) -> Result<u32> {
    let end = offset.checked_add(4).ok_or_else(|| {
        Error::UdpProtocol("UDP response offset overflow".to_string())
    })?;
    let arr: [u8; 4] = slice
        .get(offset..end)
        .and_then(|s| s.try_into().ok())
        .ok_or_else(|| {
        Error::UdpProtocol("short UDP response".to_string())
    })?;
    Ok(u32::from_be_bytes(arr))
}

fn read_u64_be(slice: &[u8], offset: usize) -> Result<u64> {
    let end = offset.checked_add(8).ok_or_else(|| {
        Error::UdpProtocol("UDP response offset overflow".to_string())
    })?;
    let arr: [u8; 8] = slice
        .get(offset..end)
        .and_then(|s| s.try_into().ok())
        .ok_or_else(|| {
        Error::UdpProtocol("short UDP response".to_string())
    })?;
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
    let target_addr = lookup_host(authority)
        .await?
        .find(std::net::SocketAddr::is_ipv4)
        .ok_or_else(|| {
            Error::InvalidUrl(format!("no IPv4 address for {authority}"))
        })?;

    let socket = UdpSocket::bind("0.0.0.0:0").await?;
    socket.connect(target_addr).await?;

    let connection_id =
        connect_phase(&socket, base_timeout, max_retries).await?;
    announce_phase(&socket, connection_id, params, base_timeout, max_retries)
        .await
}

async fn connect_phase(
    socket: &UdpSocket,
    base_timeout: Duration,
    max_retries: u32,
) -> Result<u64> {
    let tx_id = rand::rng().next_u32();
    let mut req = Vec::with_capacity(16);
    req.extend_from_slice(&PROTOCOL_ID.to_be_bytes());
    req.extend_from_slice(&ACTION_CONNECT.to_be_bytes());
    req.extend_from_slice(&tx_id.to_be_bytes());

    let mut resp = [0u8; 1024];
    for attempt in 0..=max_retries {
        socket.send(&req).await?;
        let shift = 1u32.checked_shl(attempt).unwrap_or(u32::MAX);
        let wait = base_timeout.saturating_mul(shift);
        match timeout(wait, socket.recv(&mut resp)).await {
            Ok(Ok(len)) => {
                let packet = resp.get(..len).unwrap_or_default();
                if packet.len() < 8 {
                    return Err(Error::UdpProtocol(
                        "short UDP connect response".to_string(),
                    ));
                }
                let action = read_u32_be(packet, 0)?;
                let resp_tx = read_u32_be(packet, 4)?;
                if resp_tx != tx_id {
                    return Err(Error::UdpProtocol(
                        "unexpected transaction id in UDP connect".to_string(),
                    ));
                }
                if action == ACTION_ERROR {
                    let msg = String::from_utf8_lossy(
                        packet.get(8..).unwrap_or_default(),
                    )
                    .into_owned();
                    return Err(Error::FailureReason(msg));
                }
                if action != ACTION_CONNECT || packet.len() < 16 {
                    return Err(Error::UdpProtocol(
                        "unexpected action or short UDP connect response"
                            .to_string(),
                    ));
                }
                return read_u64_be(packet, 8);
            }
            Ok(Err(e)) => return Err(e.into()),
            Err(_) if attempt < max_retries => {}
            Err(_) => return Err(Error::Timeout),
        }
    }

    Err(Error::Timeout)
}

async fn announce_phase(
    socket: &UdpSocket,
    connection_id: u64,
    params: &AnnounceParams,
    base_timeout: Duration,
    max_retries: u32,
) -> Result<Response> {
    let tx_id = rand::rng().next_u32();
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

    let mut resp = [0u8; 4096];
    for attempt in 0..=max_retries {
        socket.send(&req).await?;
        let shift = 1u32.checked_shl(attempt).unwrap_or(u32::MAX);
        let wait = base_timeout.saturating_mul(shift);
        match timeout(wait, socket.recv(&mut resp)).await {
            Ok(Ok(len)) => {
                let packet = resp.get(..len).unwrap_or_default();
                if packet.len() < 8 {
                    return Err(Error::UdpProtocol(
                        "short UDP announce response".to_string(),
                    ));
                }
                let action = read_u32_be(packet, 0)?;
                let resp_tx = read_u32_be(packet, 4)?;
                if resp_tx != tx_id {
                    return Err(Error::UdpProtocol(
                        "transaction id mismatch in UDP announce".to_string(),
                    ));
                }
                if action == ACTION_ERROR {
                    let msg = String::from_utf8_lossy(
                        packet.get(8..).unwrap_or_default(),
                    )
                    .into_owned();
                    return Err(Error::FailureReason(msg));
                }
                if action != ACTION_ANNOUNCE || packet.len() < 20 {
                    return Err(Error::UdpProtocol(
                        "invalid UDP announce response header".to_string(),
                    ));
                }

                let interval = read_u32_be(packet, 8)?;
                let leechers = read_u32_be(packet, 12)?;
                let seeders = read_u32_be(packet, 16)?;

                let peers_raw = packet.get(20..).unwrap_or_default();
                if !peers_raw.len().is_multiple_of(6) {
                    return Err(Error::UdpProtocol(
                        "UDP compact peers payload not divisible by 6"
                            .to_string(),
                    ));
                }
                let (chunks, _) = peers_raw.as_chunks::<6>();
                let peers = chunks
                    .iter()
                    .map(|c| {
                        Peer::new(
                            Ipv4Addr::new(c[0], c[1], c[2], c[3]),
                            u16::from_be_bytes([c[4], c[5]]),
                        )
                    })
                    .collect();

                return Ok(Response {
                    interval,
                    min_interval: None,
                    complete: Some(seeders),
                    incomplete: Some(leechers),
                    peers,
                });
            }
            Ok(Err(e)) => return Err(e.into()),
            Err(_) if attempt < max_retries => {}
            Err(_) => return Err(Error::Timeout),
        }
    }

    Err(Error::Timeout)
}

#[cfg(test)]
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
}
