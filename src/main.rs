//! `qbit` — Terminal UI and headless `BitTorrent` client binary.

mod ui;

use std::{
    path::{Path, PathBuf},
    time::Duration,
};

use clap::Parser;
use crossterm::event::EventStream;
use futures::StreamExt;
use qbit::{
    cli::Cli,
    engine::{
        ClientSnapshot, Engine, EngineConfig, EngineHandle, TorrentStatus,
    },
    ipc::{ClientCommand, CommandKind, IpcClient, SendOutcome},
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
    remote::RemoteState,
};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();

    if cli.headless {
        let config = cli.to_engine_config();
        run_headless_mode(&cli, config).await
    } else if cli.attach {
        run_attached_mode(&cli).await
    } else {
        let config = cli.to_engine_config();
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

fn resolve_client_path(path: &Path) -> PathBuf {
    std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf())
}

async fn run_attached_mode(cli: &Cli) -> anyhow::Result<()> {
    let ipc_config = cli.to_ipc_config()?;
    let logs = LogBuffer::new();
    init_tui_tracing(logs.clone());

    let mut client = IpcClient::bind(&ipc_config).await?;
    let hello_sent = matches!(
        client.send_command(&ClientCommand::Hello).await,
        Ok(SendOutcome::Sent(_))
    );

    let mut pending_torrents = Vec::new();
    for path in &cli.torrents {
        let abs_path = resolve_client_path(path);
        if hello_sent {
            let outcome = client
                .send_command(&ClientCommand::AddTorrent {
                    path: abs_path.clone(),
                })
                .await;
            if !matches!(outcome, Ok(SendOutcome::Sent(_))) {
                pending_torrents.push(abs_path);
            }
        } else {
            pending_torrents.push(abs_path);
        }
    }

    let mut app = App::new(logs.clone());
    app.set_daemon_online(Some(false));
    let mut terminal = ratatui::init();
    let res = run_attached_tui(
        &mut terminal,
        &mut client,
        &mut app,
        &logs,
        pending_torrents,
    )
    .await;
    ratatui::restore();
    let _ = client.send_command(&ClientCommand::Bye).await;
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
    let term = std::future::pending::<io::Result<()>>();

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

async fn run_attached_tui(
    terminal: &mut DefaultTerminal,
    client: &mut IpcClient,
    app: &mut App,
    logs: &LogBuffer,
    mut pending_torrents: Vec<PathBuf>,
) -> anyhow::Result<()> {
    let mut event_stream = EventStream::new();
    let mut remote = RemoteState::default();
    let mut ticker = tokio::time::interval(Duration::from_millis(250));
    ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut needs_render = true;
    let mut hello_ticks = 0u64;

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
                        dispatch_remote_actions(client, app).await;
                        needs_render = true;
                    }
                    Some(Err(err)) => return Err(err.into()),
                    None => break,
                }
            }
            ev_res = client.recv_event() => {
                match ev_res {
                    Ok(ev) => {
                        let outcome = remote.apply_event(ev, logs);
                        app.set_daemon_online(Some(remote.daemon_online));
                        if !pending_torrents.is_empty() && remote.daemon_online {
                            for path in std::mem::take(&mut pending_torrents) {
                                let _ = client
                                    .send_command(&ClientCommand::AddTorrent { path })
                                    .await;
                            }
                        }
                        if outcome.snapshot_changed {
                            app.update_snapshot(remote.to_client_snapshot());
                        }
                        if let Some((cmd, ok, msg)) = outcome.feedback {
                            apply_command_feedback(app, cmd, ok, msg);
                        }
                        needs_render = true;
                    }
                    Err(err) => {
                        warn!(error = %err, "failed decoding daemon IPC event");
                    }
                }
            }
            _ = ticker.tick() => {
                let expired = remote
                    .last_seen
                    .is_none_or(|t| t.elapsed() >= Duration::from_secs(7));
                if expired {
                    if remote.daemon_online {
                        remote.daemon_online = false;
                        app.set_daemon_online(Some(false));
                        app.clear_live_rates();
                    }
                    hello_ticks = hello_ticks.saturating_add(1);
                    let retry_every = if remote.last_seen.is_none() { 2 } else { 6 };
                    if hello_ticks.is_multiple_of(retry_every) {
                        let _ = client.send_command(&ClientCommand::Hello).await;
                    }
                }
                needs_render = true;
            }
        }
    }

    Ok(())
}

async fn dispatch_remote_actions(client: &IpcClient, app: &mut App) {
    for action in app.take_actions() {
        let cmd = match action {
            UiAction::TogglePause {
                info_hash,
                is_paused,
            } => {
                if is_paused {
                    ClientCommand::Resume {
                        info_hash: *info_hash,
                    }
                } else {
                    ClientCommand::Pause {
                        info_hash: *info_hash,
                    }
                }
            }
            UiAction::Recheck(info_hash) => ClientCommand::Recheck {
                info_hash: *info_hash,
            },
            UiAction::AddTorrent(path) => ClientCommand::AddTorrent {
                path: resolve_client_path(&path),
            },
        };
        if let Err(err) = client.send_command(&cmd).await {
            warn!(error = %err, "failed sending IPC command to qbitd");
        }
    }
}

fn apply_command_feedback(
    app: &mut App,
    command: CommandKind,
    ok: bool,
    message: Option<String>,
) {
    match command {
        CommandKind::AddTorrent => {
            if ok {
                app.close_add_modal();
            } else {
                app.set_add_error(
                    message.unwrap_or_else(|| "Failed to add torrent".into()),
                );
            }
        }
        CommandKind::Pause
        | CommandKind::Resume
        | CommandKind::Recheck
        | CommandKind::Shutdown => {
            if !ok && let Some(msg) = message {
                warn!(error = %msg, ?command, "daemon command failed");
            }
        }
    }
}
