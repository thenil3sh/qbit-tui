use std::path::PathBuf;

/// Runtime configuration for [`Engine`](crate::engine::Engine).
#[derive(Debug, Clone)]
pub struct EngineConfig {
    /// Destination directory where downloaded files are written.
    pub output_dir: PathBuf,
    /// Preferred TCP listen port for incoming peer handshakes (`0` for ephemeral).
    pub listen_port: u16,
    /// Maximum concurrent peer connections per torrent.
    pub max_peers: usize,
    /// Maximum regular unchoke slots per torrent (plus one optimistic slot).
    pub max_unchoked: usize,
    /// Optional upload/total-size ratio at which seeding stops automatically.
    pub seed_ratio: Option<f64>,
    /// When `true`, stop immediately once a torrent completes without seeding.
    pub no_seed: bool,
    /// When `true`, perform a full disk SHA-1 check on startup.
    pub recheck_on_start: bool,
}

impl Default for EngineConfig {
    fn default() -> Self {
        let output_dir =
            dirs::download_dir().unwrap_or_else(|| PathBuf::from("."));
        Self {
            output_dir,
            listen_port: 6881,
            max_peers: 50,
            max_unchoked: 4,
            seed_ratio: None,
            no_seed: false,
            recheck_on_start: false,
        }
    }
}
