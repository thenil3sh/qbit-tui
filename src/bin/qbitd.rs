//! `qbitd` — Headless `BitTorrent` daemon with cross-platform datagram IPC.

use std::{
    path::PathBuf,
    sync::{Arc, atomic::AtomicBool},
};

use clap::Parser;
use qbit::{
    engine::{Engine, EngineConfig},
    ipc::{DaemonLogLayer, DaemonLogSink, IpcConfig, IpcDaemon, IpcEndpoint},
};
use tokio::{io, signal, sync::watch};
use tracing::{error, info};
use tracing_subscriber::{
    EnvFilter, layer::SubscriberExt, util::SubscriberInitExt,
};

/// `qbitd` — Headless `BitTorrent` daemon exporting live telemetry over IPC.
#[derive(Parser, Debug, Clone)]
#[command(name = "qbitd", version, about)]
struct DaemonCli {
    /// One or more `.torrent` files to load on startup.
    #[arg(value_name = "TORRENT_FILE")]
    torrents: Vec<PathBuf>,

    /// Output directory for downloaded files.
    #[arg(short, long, value_name = "DIR")]
    output: Option<PathBuf>,

    /// TCP listen port for incoming peer connections.
    #[arg(short, long, default_value_t = 6881)]
    port: u16,

    /// Maximum concurrent peers per torrent.
    #[arg(long, default_value_t = 50)]
    max_peers: usize,

    /// Stop automatically once downloads complete (do not seed).
    #[arg(long, default_value_t = false)]
    no_seed: bool,

    /// Stop seeding once `upload/total_length` reaches this ratio (e.g. `1.5`).
    #[arg(long, value_name = "RATIO")]
    seed_ratio: Option<f64>,

    /// Force full disk SHA-1 verification on startup.
    #[arg(long, default_value_t = false)]
    recheck: bool,

    /// Override `qbitd` command socket path or `ip:port`.
    #[arg(long, value_name = "ENDPOINT")]
    daemon_socket: Option<String>,

    /// Override `qbit-ui` event socket path or `ip:port`.
    #[arg(long, value_name = "ENDPOINT")]
    ui_socket: Option<String>,
}

impl DaemonCli {
    fn to_engine_config(&self) -> EngineConfig {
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

    fn to_ipc_config(&self) -> qbit::ipc::Result<IpcConfig> {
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

fn init_daemon_tracing(log_sink: DaemonLogSink) {
    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new("info"));
    let _ = tracing_subscriber::registry()
        .with(filter)
        .with(tracing_subscriber::fmt::layer().with_writer(std::io::stderr))
        .with(DaemonLogLayer::new(log_sink))
        .try_init();
}

async fn shutdown_signal() -> io::Result<()> {
    let ctrl_c = signal::ctrl_c();

    #[cfg(unix)]
    let term = async {
        use tokio::signal::unix::{SignalKind, signal};

        let mut sig = signal(SignalKind::terminate())?;
        let _ = sig.recv().await;
        Ok::<(), io::Error>(())
    };

    #[cfg(not(unix))]
    let term = std::future::pending::<io::Result<()>>();

    tokio::select! {
        res = ctrl_c => res,
        res = term => res,
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let cli = DaemonCli::parse();
    let ipc_config = cli.to_ipc_config()?;
    let engine_config = cli.to_engine_config();

    let attached_flag = Arc::new(AtomicBool::new(false));
    let (log_sink, log_rx) = DaemonLogSink::new(attached_flag.clone());
    init_daemon_tracing(log_sink.clone());

    let engine = Engine::start(engine_config).await?;
    let mut daemon = IpcDaemon::bind_with_logs(
        engine.clone(),
        &ipc_config,
        attached_flag,
        log_sink,
        log_rx,
    )
    .await?;

    info!(
        daemon_socket = %ipc_config.daemon,
        ui_socket = %ipc_config.ui,
        "qbitd IPC ready"
    );

    for path in &cli.torrents {
        if let Err(err) = engine.add_torrent_file(path).await {
            error!(path = %path.display(), error = %err, "failed to load torrent");
        }
    }

    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let sig_task = tokio::spawn(async move {
        let _ = shutdown_signal().await;
        let _ = shutdown_tx.send(true);
    });

    let run_res = daemon.run(shutdown_rx).await;
    sig_task.abort();

    info!("qbitd shutting down engine");
    engine.shutdown().await;
    run_res?;
    Ok(())
}
