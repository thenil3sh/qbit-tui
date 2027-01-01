//! Command-line flag definitions via `clap`.

use std::path::PathBuf;

use clap::Parser;

use crate::{
    engine::EngineConfig,
    ipc::{self, IpcConfig, IpcEndpoint},
};

/// `qbit` — Minimal `BitTorrent` client with a live `Ratatui` TUI and headless mode.
#[derive(Parser, Debug, Clone, PartialEq)]
#[command(name = "qbit", version, about)]
// Clap CLI boolean flags (--headless, --attach, --no-seed, --recheck) map 1:1 to struct fields.
#[expect(clippy::struct_excessive_bools)]
pub struct Cli {
    /// One or more `.torrent` files to load on startup.
    #[arg(value_name = "TORRENT_FILE")]
    pub torrents: Vec<PathBuf>,

    /// Output directory for downloaded files.
    #[arg(short, long, value_name = "DIR")]
    pub output: Option<PathBuf>,

    /// TCP listen port for incoming peer connections.
    #[arg(short, long, default_value_t = 6881)]
    pub port: u16,

    /// Maximum concurrent peers per torrent.
    #[arg(long, default_value_t = 50)]
    pub max_peers: usize,

    /// Run without the interactive TUI, printing clean periodic status to stdout.
    #[arg(long, default_value_t = false)]
    pub headless: bool,

    /// Attach the TUI to a running `qbitd` daemon over IPC instead of starting a local engine.
    #[arg(long, default_value_t = false, conflicts_with = "headless")]
    pub attach: bool,

    /// Override `qbitd` command socket path or `ip:port` (used with `--attach`).
    #[arg(long, value_name = "ENDPOINT")]
    pub daemon_socket: Option<String>,

    /// Override `qbit-ui` event socket path or `ip:port` (used with `--attach`).
    #[arg(long, value_name = "ENDPOINT")]
    pub ui_socket: Option<String>,

    /// Stop automatically once downloads complete (do not seed).
    #[arg(long, default_value_t = false)]
    pub no_seed: bool,

    /// Stop seeding once `upload/total_length` reaches this ratio (e.g. `1.5`).
    #[arg(long, value_name = "RATIO")]
    pub seed_ratio: Option<f64>,

    /// Force full disk SHA-1 verification on startup.
    #[arg(long, default_value_t = false)]
    pub recheck: bool,
}

impl Cli {
    /// Converts parsed CLI flags into an [`EngineConfig`].
    #[must_use]
    pub fn to_engine_config(&self) -> EngineConfig {
        let output_dir = self.output.clone().unwrap_or_else(|| {
            dirs::download_dir().unwrap_or_else(|| PathBuf::from("."))
        });
        EngineConfig {
            output_dir,
            listen_port: self.port,
            max_peers: self.max_peers.max(1),
            max_unchoked: 4,
            seed_ratio: self.seed_ratio,
            no_seed: self.no_seed,
            recheck_on_start: self.recheck,
        }
    }

    /// Resolves IPC endpoints from `--daemon-socket` / `--ui-socket` overrides and platform defaults.
    ///
    /// # Errors
    /// Returns [`ipc::Error::InvalidEndpoint`] if a provided override cannot be parsed.
    pub fn to_ipc_config(&self) -> ipc::Result<IpcConfig> {
        let mut cfg = IpcConfig::default_for_platform();
        if let Some(raw) = self.daemon_socket.as_deref() {
            cfg.daemon = IpcEndpoint::parse(raw)?;
        }
        if let Some(raw) = self.ui_socket.as_deref() {
            cfg.ui = IpcEndpoint::parse(raw)?;
        }
        Ok(cfg)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    #[test]
    fn parses_cli_flags_and_positional_torrents() {
        let cli = Cli::try_parse_from([
            "qbit",
            "a.torrent",
            "b.torrent",
            "-o",
            "/tmp/dl",
            "-p",
            "51413",
            "--max-peers",
            "32",
            "--headless",
            "--no-seed",
            "--recheck",
        ])
        .unwrap();

        assert_eq!(
            cli.torrents,
            vec![PathBuf::from("a.torrent"), PathBuf::from("b.torrent")]
        );
        assert_eq!(cli.output, Some(PathBuf::from("/tmp/dl")));
        assert_eq!(cli.port, 51413);
        assert_eq!(cli.max_peers, 32);
        assert!(cli.headless);
        assert!(cli.no_seed);
        assert!(cli.recheck);

        let cfg = cli.to_engine_config();
        assert_eq!(cfg.output_dir, PathBuf::from("/tmp/dl"));
        assert_eq!(cfg.listen_port, 51413);
        assert_eq!(cfg.max_peers, 32);
        assert!(cfg.no_seed);
        assert!(cfg.recheck_on_start);
    }

    #[test]
    fn parses_empty_args_with_sane_defaults() {
        let cli = Cli::try_parse_from(["qbit"]).unwrap();
        assert_eq!(cli.torrents, Vec::<PathBuf>::new());
        assert_eq!(cli.port, 6881);
        assert_eq!(cli.max_peers, 50);
        assert!(!cli.headless);
        assert!(!cli.no_seed);
        assert_eq!(cli.seed_ratio, None);
    }
}
