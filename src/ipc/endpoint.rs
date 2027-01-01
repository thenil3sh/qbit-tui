//! Cross-platform IPC endpoint addressing for `qbitd` and `qbit-tui`.

use std::{
    fmt,
    net::{Ipv4Addr, SocketAddr, SocketAddrV4},
    str::FromStr,
};

#[cfg(unix)]
use std::path::{Path, PathBuf};

use crate::ipc::{Error, Result};

/// Default loopback UDP port bound by `qbitd` on non-Unix platforms.
pub const DEFAULT_DAEMON_UDP_PORT: u16 = 24701;
/// Default loopback UDP port bound by the UI frontend on non-Unix platforms.
pub const DEFAULT_UI_UDP_PORT: u16 = 24702;

/// Cross-platform datagram endpoint address for daemon/frontend IPC.
///
/// On Unix targets this defaults to filesystem `UnixDatagram` socket paths under
/// `$XDG_RUNTIME_DIR` (falling back to `/tmp`), while [`IpcEndpoint::Udp`] remains
/// available on all targets (and is the default on Windows / non-Unix OSes).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IpcEndpoint {
    /// Filesystem-backed `UnixDatagram` socket path (Unix targets).
    #[cfg(unix)]
    Unix(PathBuf),
    /// Loopback UDP socket address (cross-platform fallback / Windows).
    Udp(SocketAddr),
}

impl IpcEndpoint {
    /// Parses a socket path or `ip:port` string into an [`IpcEndpoint`].
    ///
    /// # Examples
    /// ```
    /// use qbit::ipc::IpcEndpoint;
    ///
    /// let udp = IpcEndpoint::parse("127.0.0.1:24701").unwrap();
    /// assert!(udp.is_udp());
    /// ```
    ///
    /// # Errors
    /// Returns [`Error::InvalidEndpoint`] if `raw` is empty or invalid for the host platform.
    pub fn parse(raw: &str) -> Result<Self> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(Error::InvalidEndpoint(
                "endpoint cannot be empty".to_string(),
            ));
        }
        if let Ok(addr) = trimmed.parse::<SocketAddr>() {
            return Ok(Self::Udp(addr));
        }
        #[cfg(unix)]
        {
            Ok(Self::Unix(PathBuf::from(trimmed)))
        }
        #[cfg(not(unix))]
        {
            Err(Error::InvalidEndpoint(format!(
                "expected <ip:port> socket address, got '{trimmed}'"
            )))
        }
    }

    /// Returns `true` if this endpoint uses a UDP socket transport.
    #[must_use]
    pub const fn is_udp(&self) -> bool {
        matches!(self, Self::Udp(_))
    }

    /// Returns the filesystem socket path if this is a Unix socket endpoint.
    #[cfg(unix)]
    #[must_use]
    pub fn unix_path(&self) -> Option<&Path> {
        match self {
            Self::Unix(path) => Some(path.as_path()),
            Self::Udp(_) => None,
        }
    }
}

impl FromStr for IpcEndpoint {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self> {
        Self::parse(s)
    }
}

impl fmt::Display for IpcEndpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            #[cfg(unix)]
            Self::Unix(path) => write!(f, "{}", path.display()),
            Self::Udp(addr) => write!(f, "{addr}"),
        }
    }
}

/// Paired endpoints for the two-datagram-socket IPC topology (`qbitd` command socket
/// and `qbit-ui` telemetry event socket).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IpcConfig {
    /// Endpoint bound by `qbitd` for incoming `ClientCommand`s.
    pub daemon: IpcEndpoint,
    /// Endpoint bound by the frontend for incoming `DaemonEvent`s.
    pub ui: IpcEndpoint,
}

impl Default for IpcConfig {
    fn default() -> Self {
        Self::default_for_platform()
    }
}

impl IpcConfig {
    /// Creates an [`IpcConfig`] from explicit `daemon` and `ui` endpoints.
    #[must_use]
    pub const fn new(daemon: IpcEndpoint, ui: IpcEndpoint) -> Self {
        Self { daemon, ui }
    }

    /// Resolves platform-default endpoints:
    /// - Unix: `$XDG_RUNTIME_DIR/qbitd.sock` & `$XDG_RUNTIME_DIR/qbit-ui.sock` (fallback `/tmp/...`)
    /// - Non-Unix: `127.0.0.1:24701` & `127.0.0.1:24702`
    #[must_use]
    #[cfg_attr(not(unix), expect(clippy::missing_const_for_fn))]
    pub fn default_for_platform() -> Self {
        #[cfg(unix)]
        {
            let dir = std::env::var_os("XDG_RUNTIME_DIR")
                .filter(|s| !s.is_empty())
                .map_or_else(|| PathBuf::from("/tmp"), PathBuf::from);
            Self::from_unix_dir(dir)
        }
        #[cfg(not(unix))]
        {
            Self::loopback_udp(DEFAULT_DAEMON_UDP_PORT, DEFAULT_UI_UDP_PORT)
        }
    }

    /// Builds Unix socket endpoints `<dir>/qbitd.sock` and `<dir>/qbit-ui.sock`.
    #[cfg(unix)]
    #[must_use]
    pub fn from_unix_dir(dir: impl AsRef<Path>) -> Self {
        let base = dir.as_ref();
        Self {
            daemon: IpcEndpoint::Unix(base.join("qbitd.sock")),
            ui: IpcEndpoint::Unix(base.join("qbit-ui.sock")),
        }
    }

    /// Builds IPv4 loopback UDP endpoints on `daemon_port` and `ui_port`.
    #[must_use]
    pub const fn loopback_udp(daemon_port: u16, ui_port: u16) -> Self {
        Self {
            daemon: IpcEndpoint::Udp(SocketAddr::V4(SocketAddrV4::new(
                Ipv4Addr::LOCALHOST,
                daemon_port,
            ))),
            ui: IpcEndpoint::Udp(SocketAddr::V4(SocketAddrV4::new(
                Ipv4Addr::LOCALHOST,
                ui_port,
            ))),
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    #[test]
    fn parses_udp_socket_addr_on_all_platforms() {
        let ep = IpcEndpoint::parse("127.0.0.1:25000").unwrap();
        assert!(ep.is_udp());
        assert_eq!(ep.to_string(), "127.0.0.1:25000");
    }

    #[cfg(unix)]
    #[test]
    fn parses_unix_socket_path() {
        let ep = IpcEndpoint::parse("/tmp/custom-qbitd.sock").unwrap();
        assert!(!ep.is_udp());
        assert_eq!(ep.unix_path(), Some(Path::new("/tmp/custom-qbitd.sock")));
    }

    #[test]
    fn rejects_empty_endpoint() {
        assert!(IpcEndpoint::parse("   ").is_err());
    }
}
