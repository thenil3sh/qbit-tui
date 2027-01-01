//! Two-datagram-socket `bincode-next` IPC between `qbitd` and `qbit-tui`.
//!
//! ## Transport Topology
//!
//! ```text
//!  qbit-tui (frontend)                        qbitd (headless daemon)
//!  ┌─────────────────────────┐                ┌──────────────────────────┐
//!  │ DatagramListener        │◀──DaemonEvent──│ Broadcaster (unbound)    │
//!  │ (qbit-ui.sock / UDP)    │                │ skips encode when detached│
//!  ├─────────────────────────┤                ├──────────────────────────┤
//!  │ DatagramSender (unbound)│──ClientCommand▶│ DatagramListener         │
//!  └─────────────────────────┘                │ (qbitd.sock / UDP)       │
//!                                             └──────────────────────────┘
//! ```
//!
//! On Unix targets (`#[cfg(unix)]`), `IpcConfig` defaults to `UnixDatagram` sockets
//! under `$XDG_RUNTIME_DIR` (`qbitd.sock` & `qbit-ui.sock`, falling back to `/tmp`).
//! On non-Unix targets (such as Windows), `IpcConfig` defaults to loopback `UdpSocket`
//! addresses (`127.0.0.1:24701` & `127.0.0.1:24702`), using the exact same framing and
//! chunking protocol with no platform-specific protocol branches.

mod broadcaster;
mod client;
mod daemon;
mod endpoint;
/// IPC transport, codec, and endpoint error types.
pub mod error;
mod protocol;
mod transport;

pub use broadcaster::Broadcaster;
pub use client::IpcClient;
pub use daemon::{DaemonLogLayer, DaemonLogSink, IpcDaemon};
pub use endpoint::{
    DEFAULT_DAEMON_UDP_PORT, DEFAULT_UI_UDP_PORT, IpcConfig, IpcEndpoint,
};
pub use error::{Error, Result};
pub use protocol::{
    ClientCommand, CommandKind, DaemonEvent, IpcFileEntry, IpcLogEntry,
    IpcLogLevel, IpcPeerInfo, IpcTorrentMeta, IpcTorrentStats,
    IpcTorrentStatus, MAX_DATAGRAM_BYTES, TARGET_CHUNK_BYTES,
    build_hydration_events, build_state_synced_events, build_stats_events,
    build_torrent_added_events, decode_command, decode_event, encode_command,
    encode_event, make_command_feedback, make_log_entry, truncate_utf8,
};
pub use transport::{DatagramListener, DatagramSender, SendOutcome};

#[cfg(test)]
mod tests;
