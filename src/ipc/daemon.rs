//! Headless daemon IPC bridge (`IpcDaemon`) and non-blocking log forwarder.

use std::{
    collections::VecDeque,
    fmt,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use tokio::{
    sync::{broadcast::error::RecvError, mpsc, watch},
    time::MissedTickBehavior,
};
use tracing::{
    Event, Level, Subscriber,
    field::{Field, Visit},
    warn,
};
use tracing_subscriber::{Layer, layer::Context};

use crate::{
    engine::{EngineEvent, EngineHandle},
    ipc::{
        Broadcaster, ClientCommand, CommandKind, DaemonEvent, DatagramListener,
        IpcConfig, IpcEndpoint, IpcLogEntry, IpcLogLevel, IpcTorrentStatus,
        MAX_DATAGRAM_BYTES, Result, build_hydration_events,
        build_state_synced_events, build_stats_events,
        build_torrent_added_events, decode_command, make_command_feedback,
        make_log_entry,
    },
    torrent::InfoHash,
};

const MAX_DAEMON_LOG_HISTORY: usize = 200;
const LOG_CHANNEL_CAPACITY: usize = 256;
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(3);

/// Shared bounded log history + live channel used by [`DaemonLogLayer`] and [`IpcDaemon`].
#[derive(Clone)]
pub struct DaemonLogSink {
    history: Arc<Mutex<VecDeque<IpcLogEntry>>>,
    live_tx: mpsc::Sender<IpcLogEntry>,
    attached_flag: Arc<AtomicBool>,
}

impl DaemonLogSink {
    /// Creates a new [`DaemonLogSink`] paired with its live [`mpsc::Receiver`].
    #[must_use]
    pub fn new(
        attached_flag: Arc<AtomicBool>,
    ) -> (Self, mpsc::Receiver<IpcLogEntry>) {
        let (live_tx, live_rx) = mpsc::channel(LOG_CHANNEL_CAPACITY);
        let sink = Self {
            history: Arc::new(Mutex::new(VecDeque::with_capacity(
                MAX_DAEMON_LOG_HISTORY,
            ))),
            live_tx,
            attached_flag,
        };
        (sink, live_rx)
    }

    /// Records a log entry into the bounded history buffer and forwards it live
    /// only when a frontend is currently attached.
    pub fn record(&self, entry: IpcLogEntry) {
        if let Ok(mut guard) = self.history.lock() {
            if guard.len() >= MAX_DAEMON_LOG_HISTORY {
                let _ = guard.pop_front();
            }
            guard.push_back(entry.clone());
        }
        if self.attached_flag.load(Ordering::Acquire) {
            let _ = self.live_tx.try_send(entry);
        }
    }

    /// Returns a cloned snapshot of recent log entries for late-attaching frontends.
    #[must_use]
    pub fn snapshot(&self) -> Vec<IpcLogEntry> {
        self.history
            .lock()
            .map_or_default(|guard| guard.iter().cloned().collect())
    }
}

/// `tracing_subscriber::Layer` forwarding structured daemon logs to [`DaemonLogSink`].
pub struct DaemonLogLayer {
    sink: DaemonLogSink,
}

impl DaemonLogLayer {
    /// Creates a [`DaemonLogLayer`] backed by `sink`.
    #[must_use]
    pub const fn new(sink: DaemonLogSink) -> Self {
        Self { sink }
    }
}

struct LogVisitor {
    message: Option<String>,
    fields: Vec<String>,
}

impl LogVisitor {
    const fn new() -> Self {
        Self {
            message: None,
            fields: Vec::new(),
        }
    }

    fn finish(self) -> String {
        match (self.message, self.fields.is_empty()) {
            (Some(msg), true) => msg,
            (Some(msg), false) => format!("{msg} ({})", self.fields.join(", ")),
            (None, true) => String::new(),
            (None, false) => self.fields.join(", "),
        }
    }
}

impl Visit for LogVisitor {
    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        if field.name() == "message" {
            self.message = Some(format!("{value:?}"));
        } else {
            self.fields.push(format!("{}={value:?}", field.name()));
        }
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "message" {
            self.message = Some(value.to_string());
        } else {
            self.fields.push(format!("{}={value}", field.name()));
        }
    }
}

impl<S: Subscriber> Layer<S> for DaemonLogLayer {
    fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
        let mut visitor = LogVisitor::new();
        event.record(&mut visitor);

        let meta = event.metadata();
        let level = match *meta.level() {
            Level::TRACE => IpcLogLevel::Trace,
            Level::DEBUG => IpcLogLevel::Debug,
            Level::INFO => IpcLogLevel::Info,
            Level::WARN => IpcLogLevel::Warn,
            Level::ERROR => IpcLogLevel::Error,
        };
        let timestamp_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX));

        self.sink.record(make_log_entry(
            timestamp_ms,
            level,
            meta.target(),
            &visitor.finish(),
        ));
    }
}

/// Two-datagram-socket IPC server bridging [`EngineHandle`] and an attachable frontend.
///
/// Binds `qbitd.sock` for [`ClientCommand`]s, maintains an unbound [`Broadcaster`]
/// targeting `qbit-ui.sock`, skips serialization completely while detached, and handles
/// late-attach hydration on [`ClientCommand::Hello`].
pub struct IpcDaemon {
    engine: EngineHandle,
    cmd_listener: DatagramListener,
    broadcaster: Broadcaster,
    log_sink: Option<DaemonLogSink>,
    log_rx: Option<mpsc::Receiver<IpcLogEntry>>,
    hydration_gen: u64,
    stats_rev: u64,
}

impl IpcDaemon {
    /// Binds the daemon command listener (`config.daemon`) and initializes an unbound
    /// [`Broadcaster`] targeting `config.ui`.
    ///
    /// # Errors
    /// Returns [`crate::ipc::Error::Io`] if binding the command socket or creating the
    /// broadcaster fails.
    pub async fn bind(
        engine: EngineHandle,
        config: &IpcConfig,
    ) -> Result<Self> {
        let cmd_listener = DatagramListener::bind(&config.daemon).await?;
        let broadcaster = Broadcaster::new(&config.ui).await?;
        Ok(Self {
            engine,
            cmd_listener,
            broadcaster,
            log_sink: None,
            log_rx: None,
            hydration_gen: 0,
            stats_rev: 0,
        })
    }

    /// Binds the daemon command listener with a pre-installed [`DaemonLogSink`],
    /// capturing startup logs emitted before IPC initialization.
    ///
    /// # Errors
    /// Returns [`crate::ipc::Error::Io`] if binding the command socket or creating the
    /// broadcaster fails.
    pub async fn bind_with_logs(
        engine: EngineHandle,
        config: &IpcConfig,
        attached_flag: Arc<AtomicBool>,
        log_sink: DaemonLogSink,
        log_rx: mpsc::Receiver<IpcLogEntry>,
    ) -> Result<Self> {
        let cmd_listener = DatagramListener::bind(&config.daemon).await?;
        let broadcaster =
            Broadcaster::with_attached_flag(&config.ui, attached_flag).await?;
        Ok(Self {
            engine,
            cmd_listener,
            broadcaster,
            log_sink: Some(log_sink),
            log_rx: Some(log_rx),
            hydration_gen: 0,
            stats_rev: 0,
        })
    }

    /// Creates a [`DaemonLogSink`] attached to this daemon's [`Broadcaster`] attachment flag
    /// and wires live log forwarding into [`Self::run`].
    #[must_use]
    pub fn install_log_sink(&mut self) -> DaemonLogSink {
        let (sink, rx) = DaemonLogSink::new(self.broadcaster.attached_flag());
        self.log_sink = Some(sink.clone());
        self.log_rx = Some(rx);
        sink
    }

    /// Returns the actual bound daemon command [`IpcEndpoint`].
    ///
    /// # Errors
    /// Returns [`crate::ipc::Error::Io`] if querying `local_addr` fails.
    pub fn daemon_endpoint(&self) -> Result<IpcEndpoint> {
        self.cmd_listener.local_endpoint()
    }

    /// Returns the target UI [`IpcEndpoint`].
    #[must_use]
    pub const fn ui_endpoint(&self) -> &IpcEndpoint {
        self.broadcaster.target()
    }

    /// Returns `true` if a frontend is currently attached.
    #[must_use]
    pub const fn is_attached(&self) -> bool {
        self.broadcaster.is_attached()
    }

    /// Returns the number of `bincode-next` event serializations performed so far.
    #[must_use]
    pub const fn encode_count(&self) -> u64 {
        self.broadcaster.encode_count()
    }

    /// Returns the number of datagram transmissions attempted so far.
    #[must_use]
    pub const fn send_count(&self) -> u64 {
        self.broadcaster.send_count()
    }

    /// Runs the daemon IPC event loop until `shutdown` triggers, the engine closes,
    /// or [`ClientCommand::Shutdown`] is received.
    ///
    /// Does **not** call [`EngineHandle::shutdown`] itself, allowing callers (`qbitd`)
    /// to coordinate shutdown sequencing cleanly.
    ///
    /// # Errors
    /// Returns [`crate::ipc::Error`] on fatal socket listener failures.
    pub async fn run(
        &mut self,
        mut shutdown: watch::Receiver<bool>,
    ) -> Result<()> {
        let mut engine_events = self.engine.subscribe_events();
        let mut cmd_buf = vec![0u8; MAX_DATAGRAM_BYTES];
        let mut heartbeat = tokio::time::interval(HEARTBEAT_INTERVAL);
        heartbeat.set_missed_tick_behavior(MissedTickBehavior::Delay);
        heartbeat.tick().await;

        loop {
            tokio::select! {
                changed = shutdown.changed() => {
                    if changed.is_err() || *shutdown.borrow() {
                        break;
                    }
                }
                recv_res = self.cmd_listener.recv(&mut cmd_buf) => {
                    match recv_res {
                        Ok(len) => {
                            let slice = cmd_buf.get(..len).unwrap_or_default();
                            match decode_command(slice) {
                                Ok(cmd) => {
                                    if !self.handle_command(cmd).await {
                                        break;
                                    }
                                }
                                Err(err) => {
                                    warn!(error = %err, "ignoring invalid IPC command datagram");
                                }
                            }
                        }
                        Err(crate::ipc::Error::Io(ref io_err))
                            if is_recoverable_recv_error(io_err) =>
                        {
                            warn!(error = %io_err, "transient IPC command recv error");
                        }
                        Err(err) => return Err(err),
                    }
                }
                ev_res = engine_events.recv() => {
                    if !self.handle_engine_recv(ev_res).await {
                        break;
                    }
                }
                Some(log_entry) = recv_log(self.log_rx.as_mut()) => {
                    let _ = self
                        .broadcaster
                        .send_lazy(|| DaemonEvent::LogEntry(log_entry))
                        .await;
                }
                _ = heartbeat.tick() => {
                    let _ = self.broadcaster.send_event(&DaemonEvent::Heartbeat).await;
                }
            }
        }

        Ok(())
    }

    async fn handle_command(&mut self, cmd: ClientCommand) -> bool {
        match cmd {
            ClientCommand::Hello => {
                self.broadcaster.clear_pending_errors().await;
                self.broadcaster.set_attached(true);
                self.send_hydration().await;
                true
            }
            ClientCommand::Bye => {
                self.broadcaster.set_attached(false);
                true
            }
            ClientCommand::AddTorrent { path } => {
                let res = self.engine.add_torrent_file(&path).await;
                self.send_feedback(CommandKind::AddTorrent, res.map(|_| ()))
                    .await;
                true
            }
            ClientCommand::Pause { info_hash } => {
                let res = self.engine.pause(InfoHash::from(info_hash)).await;
                self.send_feedback(CommandKind::Pause, res).await;
                true
            }
            ClientCommand::Resume { info_hash } => {
                let res = self.engine.resume(InfoHash::from(info_hash)).await;
                self.send_feedback(CommandKind::Resume, res).await;
                true
            }
            ClientCommand::Recheck { info_hash } => {
                let res = self.engine.recheck(InfoHash::from(info_hash)).await;
                self.send_feedback(CommandKind::Recheck, res).await;
                true
            }
            ClientCommand::Shutdown => {
                self.send_feedback(CommandKind::Shutdown, Ok(())).await;
                false
            }
        }
    }

    async fn send_feedback(
        &mut self,
        command: CommandKind,
        res: crate::engine::Result<()>,
    ) {
        if !self.broadcaster.is_attached() {
            return;
        }
        let feedback = match res {
            Ok(()) => make_command_feedback(command, true, None),
            Err(err) => {
                let msg = err.to_string();
                make_command_feedback(command, false, Some(&msg))
            }
        };
        let _ = self.broadcaster.send_event(&feedback).await;
    }

    async fn send_hydration(&mut self) {
        if !self.broadcaster.is_attached() {
            return;
        }
        let Ok(hydration) = self.engine.hydrate().await else {
            return;
        };
        self.hydration_gen = self.hydration_gen.saturating_add(1);
        let events = build_hydration_events(self.hydration_gen, &hydration);
        if let Err(err) = self.broadcaster.send_events(&events).await {
            warn!(error = %err, "failed sending hydration event batch");
            let _ = self
                .broadcaster
                .send_event(&DaemonEvent::HydrationEnd {
                    generation: self.hydration_gen,
                })
                .await;
        }

        if let Some(rx) = self.log_rx.as_mut() {
            while rx.try_recv().is_ok() {}
        }
        if let Some(sink) = &self.log_sink
            && self.broadcaster.is_attached()
        {
            let log_events: Vec<DaemonEvent> = sink
                .snapshot()
                .into_iter()
                .map(DaemonEvent::LogEntry)
                .collect();
            let _ = self.broadcaster.send_events(&log_events).await;
        }
    }

    async fn handle_engine_recv(
        &mut self,
        res: std::result::Result<EngineEvent, RecvError>,
    ) -> bool {
        match res {
            Ok(ev) => {
                self.forward_engine_event(ev).await;
                true
            }
            Err(RecvError::Lagged(_)) => {
                if self.broadcaster.is_attached() {
                    self.send_hydration().await;
                }
                true
            }
            Err(RecvError::Closed) => false,
        }
    }

    async fn forward_engine_event(&mut self, ev: EngineEvent) {
        if !self.broadcaster.is_attached() {
            return;
        }

        match ev {
            EngineEvent::TorrentAdded(torrent) => {
                let events = build_torrent_added_events(&torrent);
                let _ = self.broadcaster.send_events(&events).await;
            }
            EngineEvent::TorrentRemoved { info_hash } => {
                let _ = self
                    .broadcaster
                    .send_event(&DaemonEvent::TorrentRemoved {
                        info_hash: *info_hash,
                    })
                    .await;
            }
            EngineEvent::TorrentStatusChanged { info_hash, status } => {
                let _ = self
                    .broadcaster
                    .send_event(&DaemonEvent::TorrentStatusChanged {
                        info_hash: *info_hash,
                        status: IpcTorrentStatus::from(&status),
                    })
                    .await;
            }
            EngineEvent::PieceCommitted {
                info_hash,
                piece_index,
                completed_pieces,
            } => {
                let _ = self
                    .broadcaster
                    .send_event(&DaemonEvent::PieceCommitted {
                        info_hash: *info_hash,
                        piece_index,
                        completed_pieces,
                    })
                    .await;
            }
            EngineEvent::PieceInFlight {
                info_hash,
                piece_index,
                active,
            } => {
                let _ = self
                    .broadcaster
                    .send_event(&DaemonEvent::PieceInFlight {
                        info_hash: *info_hash,
                        piece_index,
                        active,
                    })
                    .await;
            }
            EngineEvent::TorrentStateSynced {
                info_hash,
                completed,
                in_flight_pieces,
                status,
                ..
            } => {
                let events = build_state_synced_events(
                    *info_hash,
                    &completed,
                    &in_flight_pieces,
                    &status,
                );
                let _ = self.broadcaster.send_events(&events).await;
            }
            EngineEvent::StatsTick(tick) => {
                self.stats_rev = self.stats_rev.saturating_add(1);
                let events = build_stats_events(&tick, self.stats_rev);
                let _ = self.broadcaster.send_events(&events).await;
            }
        }
    }
}

async fn recv_log(
    rx: Option<&mut mpsc::Receiver<IpcLogEntry>>,
) -> Option<IpcLogEntry> {
    match rx {
        Some(rx) => rx.recv().await,
        None => std::future::pending().await,
    }
}

fn is_recoverable_recv_error(err: &std::io::Error) -> bool {
    matches!(
        err.kind(),
        std::io::ErrorKind::Interrupted
            | std::io::ErrorKind::WouldBlock
            | std::io::ErrorKind::ConnectionReset
            | std::io::ErrorKind::ConnectionRefused
    ) || err.raw_os_error() == Some(10040) // WSAEMSGSIZE on Windows UDP
}
