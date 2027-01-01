//! `qbit` — Asynchronous `BitTorrent` client library and TUI engine.
//!
//! This crate implements BEP-3 peer wire protocol, BEP-15 UDP and BEP-23 compact
//! HTTP/HTTPS tracker announces, rarest-first / endgame piece picking, atomic
//! CBOR state persistence, and a multi-torrent actor runtime (`Engine`).
//!
//! ## Module Overview
//!
//! - [`engine`] — Multi-torrent [`engine::Engine`] runtime, per-torrent actor
//!   supervision, and live telemetry snapshots.
//! - [`torrent`] — `.torrent` metadata decoding, [`torrent::info::NormalisedInfo`],
//!   path-safe [`torrent::FileLayout`], [`torrent::PiecePicker`], disk verification,
//!   CBOR [`torrent::State`], and the single-writer [`torrent::Committer`].
//! - [`peer`] — Peer wire [`peer::Handshake`], cancel-safe [`peer::Connection`],
//!   [`peer::Bitfield`], tit-for-tat [`peer::choking::ChokeCoordinator`], and
//!   [`peer::PeerSession`].
//! - [`tracker`] — HTTP/HTTPS (BEP-23) and UDP (BEP-15) tracker clients and
//!   bencoded [`tracker::Response`] parsing.
//! - [`cache`] — Asynchronous XDG tracker-response cache for offline CLI tools.
//! - [`cli`] — `clap` command-line flags and [`engine::EngineConfig`] mapping.
//! - [`ipc`] — Cross-platform two-datagram-socket `bincode-next` IPC for `qbitd`
//!   and `qbit-tui` (`UnixDatagram` on Unix, `UdpSocket` fallback).
//!
//! ## Runtime Topology
//!
//! ```text
//! EngineHandle ──(mpsc)──▶ EngineRuntime ──(TcpListener)──▶ InboundPeer
//!                              │
//!                              ▼
//!                        TorrentActor
//!               ┌──────────────┼──────────────┐
//!               ▼              ▼              ▼
//!         TrackerTask     PeerSession(s)   Committer (single-writer)
//!                              │              │
//!                              └─(mpsc Job)──▶└─(broadcast Event)──▶ PeerSession(s)
//! ```

/// Asynchronous XDG tracker-response cache.
pub mod cache;
/// Command-line interface parsing and engine configuration mapping.
pub mod cli;
/// Multi-torrent orchestration engine, actors, and live snapshots.
pub mod engine;
/// Cross-platform two-datagram-socket IPC between `qbitd` and `qbit-tui`.
pub mod ipc;
/// Peer wire framing, bitfields, choking coordinator, and session runtime.
pub mod peer;
/// Torrent metadata, layouts, piece picking, verification, and disk commits.
pub mod torrent;
/// HTTP/HTTPS and UDP tracker announcement clients and response decoding.
pub mod tracker;

/// Converts a `u64` to `f64` without `as` casts by splitting into 32-bit halves.
#[must_use]
pub fn u64_to_f64(value: u64) -> f64 {
    let hi = u32::try_from(value >> 32).unwrap_or(0);
    let lo = u32::try_from(value & u64::from(u32::MAX)).unwrap_or(0);
    f64::from(hi).mul_add(4_294_967_296.0, f64::from(lo))
}
