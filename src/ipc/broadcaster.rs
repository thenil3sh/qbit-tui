//! Unbound daemon broadcaster with zero-overhead detach gating.

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use crate::ipc::{
    DaemonEvent, DatagramSender, IpcEndpoint, Result, SendOutcome, encode_event,
};

const BULK_YIELD_EVERY: usize = 16;
const WOULD_BLOCK_MAX_RETRIES: usize = 5;
const WOULD_BLOCK_RETRY_DELAY: Duration = Duration::from_millis(1);

/// Unbound datagram broadcaster targeting the frontend UI socket (`qbit-ui.sock`).
///
/// Tracks attachment state (`ui_attached`) and skips both `bincode-next` serialization
/// and socket syscalls completely whenever no frontend is attached, or immediately after
/// a send fails with `ENOENT` / `ECONNREFUSED` / `ECONNRESET`.
pub struct Broadcaster {
    sender: DatagramSender,
    ui_attached: bool,
    attached_flag: Arc<AtomicBool>,
    encode_count: u64,
    send_count: u64,
}

impl Broadcaster {
    /// Creates a new detached [`Broadcaster`] targeting `ui_endpoint`.
    ///
    /// # Errors
    /// Returns [`crate::ipc::Error::Io`] if creating the unbound local socket fails.
    pub async fn new(ui_endpoint: &IpcEndpoint) -> Result<Self> {
        Self::with_attached_flag(ui_endpoint, Arc::new(AtomicBool::new(false)))
            .await
    }

    /// Creates a new detached [`Broadcaster`] sharing an existing `attached_flag`.
    ///
    /// # Errors
    /// Returns [`crate::ipc::Error::Io`] if creating the unbound local socket fails.
    pub async fn with_attached_flag(
        ui_endpoint: &IpcEndpoint,
        attached_flag: Arc<AtomicBool>,
    ) -> Result<Self> {
        attached_flag.store(false, Ordering::Release);
        let sender = DatagramSender::unbound_for(ui_endpoint).await?;
        Ok(Self {
            sender,
            ui_attached: false,
            attached_flag,
            encode_count: 0,
            send_count: 0,
        })
    }

    /// Returns a shared atomic mirror of `ui_attached` for non-blocking producers
    /// such as tracing log layers.
    #[must_use]
    pub fn attached_flag(&self) -> Arc<AtomicBool> {
        self.attached_flag.clone()
    }

    /// Returns `true` if a frontend is currently considered attached.
    #[must_use]
    pub const fn is_attached(&self) -> bool {
        self.ui_attached
    }

    /// Updates attachment state explicitly (e.g. `true` on `Hello`, `false` on `Bye`).
    pub fn set_attached(&mut self, attached: bool) {
        self.ui_attached = attached;
        self.attached_flag.store(attached, Ordering::Release);
    }

    /// Drains any stale asynchronous UDP disconnect errors queued prior to re-attaching.
    pub async fn clear_pending_errors(&self) {
        self.sender.clear_pending_errors().await;
    }

    /// Returns the total number of `bincode-next` event serializations performed.
    #[must_use]
    pub const fn encode_count(&self) -> u64 {
        self.encode_count
    }

    /// Returns the total number of datagram transmissions attempted.
    #[must_use]
    pub const fn send_count(&self) -> u64 {
        self.send_count
    }

    /// Returns the configured destination [`IpcEndpoint`].
    #[must_use]
    pub const fn target(&self) -> &IpcEndpoint {
        self.sender.target()
    }

    /// Serializes and sends `event` only when `ui_attached` is `true`.
    ///
    /// Returns `Ok(true)` if the datagram was transmitted, `Ok(false)` if skipped
    /// because no frontend is attached (or the send detected a disconnected peer).
    ///
    /// # Errors
    /// Returns [`crate::ipc::Error`] on `bincode-next` encoding errors, oversized payloads,
    /// or unexpected OS socket errors.
    pub async fn send_event(&mut self, event: &DaemonEvent) -> Result<bool> {
        if !self.ui_attached {
            return Ok(false);
        }
        self.encode_count = self.encode_count.saturating_add(1);
        let bytes = encode_event(event)?;
        self.send_count = self.send_count.saturating_add(1);
        match self.sender.send(&bytes).await? {
            SendOutcome::Sent(_) => Ok(true),
            SendOutcome::Disconnected => {
                self.set_attached(false);
                Ok(false)
            }
            SendOutcome::WouldBlock => Ok(false),
        }
    }

    /// Lazily constructs and sends a [`DaemonEvent`] only when `ui_attached` is `true`.
    ///
    /// Avoids even constructing event structs when detached.
    ///
    /// # Errors
    /// Propagates any error from [`Self::send_event`].
    pub async fn send_lazy<F>(&mut self, build: F) -> Result<bool>
    where
        F: FnOnce() -> DaemonEvent,
    {
        if !self.ui_attached {
            return Ok(false);
        }
        let event = build();
        self.send_event(&event).await
    }

    /// Sends a slice of events sequentially, yielding periodically and retrying briefly
    /// on `WouldBlock` so large hydration bursts do not overflow the receiver socket buffer.
    ///
    /// Stops immediately if the frontend detaches.
    ///
    /// # Errors
    /// Propagates any error from `bincode-next` encoding or unexpected OS socket errors.
    pub async fn send_events(
        &mut self,
        events: &[DaemonEvent],
    ) -> Result<usize> {
        let mut sent = 0usize;
        for (idx, event) in events.iter().enumerate() {
            if !self.ui_attached {
                break;
            }
            if idx > 0 && idx.is_multiple_of(BULK_YIELD_EVERY) {
                tokio::task::yield_now().await;
            }
            if self.send_event_with_backpressure(event).await? {
                sent = sent.saturating_add(1);
            }
        }
        Ok(sent)
    }

    async fn send_event_with_backpressure(
        &mut self,
        event: &DaemonEvent,
    ) -> Result<bool> {
        if !self.ui_attached {
            return Ok(false);
        }
        self.encode_count = self.encode_count.saturating_add(1);
        let bytes = encode_event(event)?;
        for attempt in 0..=WOULD_BLOCK_MAX_RETRIES {
            self.send_count = self.send_count.saturating_add(1);
            match self.sender.send(&bytes).await? {
                SendOutcome::Sent(_) => return Ok(true),
                SendOutcome::Disconnected => {
                    self.set_attached(false);
                    return Ok(false);
                }
                SendOutcome::WouldBlock => {
                    if attempt < WOULD_BLOCK_MAX_RETRIES {
                        tokio::time::sleep(WOULD_BLOCK_RETRY_DELAY).await;
                    }
                }
            }
        }
        Ok(false)
    }
}
