//! Frontend two-socket IPC client (`IpcClient`) for attaching to `qbitd`.

use crate::ipc::{
    ClientCommand, DaemonEvent, DatagramListener, DatagramSender, IpcConfig,
    IpcEndpoint, MAX_DATAGRAM_BYTES, Result, SendOutcome, decode_event,
    encode_command,
};

/// Two-datagram-socket IPC client used by `qbit-tui` or external CLI tools.
///
/// Binds `config.ui` to receive [`DaemonEvent`]s from `qbitd` and keeps an unbound
/// sender targeting `config.daemon` to transmit [`ClientCommand`]s.
pub struct IpcClient {
    ui_listener: DatagramListener,
    cmd_sender: DatagramSender,
    recv_buf: Vec<u8>,
}

impl IpcClient {
    /// Binds the UI event listener and prepares the command sender targeting `config.daemon`.
    ///
    /// # Errors
    /// Returns [`crate::ipc::Error::Io`] if binding `config.ui` or creating the unbound
    /// command socket fails.
    pub async fn bind(config: &IpcConfig) -> Result<Self> {
        let ui_listener = DatagramListener::bind(&config.ui).await?;
        let cmd_sender = DatagramSender::unbound_for(&config.daemon).await?;
        Ok(Self {
            ui_listener,
            cmd_sender,
            recv_buf: vec![0u8; MAX_DATAGRAM_BYTES],
        })
    }

    /// Returns the actual bound UI [`IpcEndpoint`] (useful when binding ephemeral `:0` UDP).
    ///
    /// # Errors
    /// Returns [`crate::ipc::Error::Io`] if inspecting the local socket address fails.
    pub fn ui_endpoint(&self) -> Result<IpcEndpoint> {
        self.ui_listener.local_endpoint()
    }

    /// Returns the target daemon command [`IpcEndpoint`].
    #[must_use]
    pub const fn daemon_endpoint(&self) -> &IpcEndpoint {
        self.cmd_sender.target()
    }

    /// Serializes and sends a [`ClientCommand`] to `qbitd`.
    ///
    /// # Errors
    /// Returns [`crate::ipc::Error`] on serialization or unexpected socket failure.
    pub async fn send_command(
        &self,
        cmd: &ClientCommand,
    ) -> Result<SendOutcome> {
        let bytes = encode_command(cmd)?;
        self.cmd_sender.send(&bytes).await
    }

    /// Receives and decodes the next [`DaemonEvent`] from `qbit-ui.sock`.
    ///
    /// Cancel-safe for use inside `tokio::select!`: each call reads one complete datagram.
    ///
    /// # Errors
    /// Returns [`crate::ipc::Error`] on socket read or `bincode-next` decode failure.
    pub async fn recv_event(&mut self) -> Result<DaemonEvent> {
        let len = self.ui_listener.recv(&mut self.recv_buf).await?;
        let slice = self.recv_buf.get(..len).unwrap_or_default();
        decode_event(slice)
    }
}
