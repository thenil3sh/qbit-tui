//! `qbit` — Terminal UI and headless `BitTorrent` client binary.

mod ui;

use std::time::Duration;

use clap::Parser;
use crossterm::event::EventStream;
use futures::StreamExt;
use qbit::{
    cli::Cli,
    engine::{
        ClientSnapshot, Engine, EngineConfig, EngineHandle, TorrentStatus,
    },
};
use ratatui::{DefaultTerminal, widgets::Widget};
use tokio::{io, signal, time::MissedTickBehavior};
use tracing::{error, info, warn};
use tracing_subscriber::{
    EnvFilter, layer::SubscriberExt, util::SubscriberInitExt,
};

use crate::ui::{
    app::{App, UiAction},
    format::{format_bytes, format_rate},
    log_layer::{LogBuffer, TuiLogLayer},
};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    let config = cli.to_engine_config();

    if cli.headless {
        run_headless_mode(&cli, config).await
    } else {
        run_tui_mode(&cli, config).await
    }
}

async fn run_headless_mode(
    cli: &Cli,
    config: EngineConfig,
) -> anyhow::Result<()> {
    init_headless_tracing();
    if cli.torrents.is_empty() {
        anyhow::bail!("--headless requires at least one .torrent file");
    }
    let engine = Engine::start(config).await?;
    let mut loaded = 0usize;
    for path in &cli.torrents {
        match engine.add_torrent_file(path).await {
            Ok(_) => loaded += 1,
            Err(err) => {
                error!(path = %path.display(), error = %err, "failed to load torrent");
            }
        }
    }
    if loaded == 0 {
        engine.shutdown().await;
        anyhow::bail!("failed to load any torrent files in headless mode");
    }
    run_headless(engine, true).await;
    Ok(())
}

async fn run_tui_mode(cli: &Cli, config: EngineConfig) -> anyhow::Result<()> {
    let logs = LogBuffer::new();
    init_tui_tracing(logs.clone());

    let engine = Engine::start(config).await?;
    let mut app = App::new(logs);
    for path in &cli.torrents {
        if let Err(err) = engine.add_torrent_file(path).await {
            warn!(path = %path.display(), error = %err, "failed to load torrent from CLI");
        }
    }

    let mut terminal = ratatui::init();
    let res = run_tui(&mut terminal, &engine, &mut app).await;
    ratatui::restore();
    engine.shutdown().await;
    res
}

fn init_headless_tracing() {
    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new("info"));
    let _ = tracing_subscriber::registry()
        .with(filter)
        .with(tracing_subscriber::fmt::layer().with_writer(std::io::stderr))
        .try_init();
}

fn init_tui_tracing(buffer: LogBuffer) {
    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new("info"));
    let _ = tracing_subscriber::registry()
        .with(filter)
        .with(TuiLogLayer::new(buffer))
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
    let term = async {
        std::future::pending::<()>().await;
        Ok::<(), io::Error>(())
    };

    tokio::select! {
        res = ctrl_c => res,
        res = term => res,
    }
}

async fn run_headless(engine: EngineHandle, exit_when_all_completed: bool) {
    let mut snap_rx = engine.subscribe();
    let mut ticker = tokio::time::interval(Duration::from_secs(2));
    ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);

    loop {
        tokio::select! {
            _ = shutdown_signal() => {
                info!("received termination signal; shutting down");
                break;
            }
            _ = ticker.tick() => {
                let snap = snap_rx.borrow_and_update().clone();
                print_headless_status(&snap);
                if exit_when_all_completed
                    && !snap.torrents.is_empty()
                    && snap.torrents.iter().all(|t| t.status == TorrentStatus::Completed)
                {
                    info!("all torrents completed");
                    break;
                }
            }
        }
    }

    engine.shutdown().await;
}

fn print_headless_status(snap: &ClientSnapshot) {
    for t in &snap.torrents {
        println!(
            "[{}] {} {:5.1}% ({}/{}) | {} | ↓ {} ↑ {} | peers: {}",
            t.status.label(),
            t.name,
            t.progress_ratio() * 100.0,
            t.completed_pieces,
            t.num_pieces,
            format_bytes(t.total_length),
            format_rate(t.down_rate_bps),
            format_rate(t.up_rate_bps),
            t.peers.len(),
        );
    }
}

async fn run_tui(
    terminal: &mut DefaultTerminal,
    engine: &EngineHandle,
    app: &mut App,
) -> anyhow::Result<()> {
    let mut event_stream = EventStream::new();
    let mut snap_rx = engine.subscribe();
    let mut snap_closed = false;
    app.update_snapshot(snap_rx.borrow_and_update().clone());

    let mut ticker = tokio::time::interval(Duration::from_millis(250));
    ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut needs_render = true;

    while !app.should_quit {
        if needs_render {
            terminal.draw(|f| app.render(f.area(), f.buffer_mut()))?;
            needs_render = false;
        }

        tokio::select! {
            _ = shutdown_signal() => {
                app.should_quit = true;
            }
            maybe_ev = event_stream.next() => {
                match maybe_ev {
                    Some(Ok(ev)) => {
                        app.handle_event(&ev);
                        dispatch_actions(engine, app).await;
                        needs_render = true;
                    }
                    Some(Err(err)) => return Err(err.into()),
                    None => break,
                }
            }
            changed = snap_rx.changed(), if !snap_closed => {
                if changed.is_ok() {
                    app.update_snapshot(snap_rx.borrow_and_update().clone());
                    needs_render = true;
                } else {
                    snap_closed = true;
                }
            }
            _ = ticker.tick() => {
                needs_render = true;
            }
        }
    }

    Ok(())
}

async fn dispatch_actions(engine: &EngineHandle, app: &mut App) {
    for action in app.take_actions() {
        match action {
            UiAction::TogglePause {
                info_hash,
                is_paused,
            } => {
                let res = if is_paused {
                    engine.resume(info_hash).await
                } else {
                    engine.pause(info_hash).await
                };
                if let Err(err) = res {
                    warn!(%info_hash, error = %err, "toggle pause failed");
                }
            }
            UiAction::Recheck(info_hash) => {
                if let Err(err) = engine.recheck(info_hash).await {
                    warn!(%info_hash, error = %err, "recheck failed");
                }
            }
            UiAction::AddTorrent(path) => {
                if let Err(err) = engine.add_torrent_file(&path).await {
                    app.set_add_error(err.to_string());
                } else {
                    app.close_add_modal();
                }
            }
        }
    }
}
