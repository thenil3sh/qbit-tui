use std::path::PathBuf;

#[derive(Debug, Clone)]
pub struct EngineConfig {
    pub output_dir: PathBuf,
    pub listen_port: u16,
    pub max_peers: usize,
    pub max_unchoked: usize,
    pub seed_ratio: Option<f64>,
    pub no_seed: bool,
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
