// SPDX-License-Identifier: Apache-2.0

use rustls::{pki_types::ServerName, ClientConfig, ClientConnection};
use std::{
    io::{self, Read, Write},
    sync::Arc,
};

/// Client-side TLS records on a caller-owned byte stream.
pub struct TlsRecordEngine {
    connection: ClientConnection,
    config: Arc<ClientConfig>,
    server_name: ServerName<'static>,
    close_requested: bool,
}

impl TlsRecordEngine {
    pub fn new(
        server_name: ServerName<'static>,
        config: Arc<ClientConfig>,
    ) -> Result<Self, rustls::Error> {
        let connection = ClientConnection::new(config.clone(), server_name.clone())?;
        Ok(Self {
            connection,
            config,
            server_name,
            close_requested: false,
        })
    }

    /// Discard the old stream and start a handshake with the same identity and configuration.
    pub fn reset_for_new_transport(&mut self) -> Result<(), rustls::Error> {
        self.connection = ClientConnection::new(self.config.clone(), self.server_name.clone())?;
        self.close_requested = false;
        Ok(())
    }

    /// Process one prefix of incoming ciphertext. Drain available plaintext before
    /// offering the remaining bytes. Empty input is a no-op; zero on nonempty input
    /// indicates the peer has already closed the TLS stream.
    pub fn handle_socket_data(&mut self, mut bytes: &[u8]) -> io::Result<usize> {
        if bytes.is_empty() {
            return Ok(0);
        }
        let consumed = self.connection.read_tls(&mut bytes)?;
        self.connection
            .process_new_packets()
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        // Rustls encrypts buffered plaintext as part of completing the handshake.
        self.flush_close_notify();
        Ok(consumed)
    }

    /// Read decrypted application bytes. With a nonempty output slice, WouldBlock
    /// means more records are needed; `Ok(0)` means the peer sent close_notify.
    pub fn read_plaintext(&mut self, output: &mut [u8]) -> io::Result<usize> {
        self.connection.reader().read(output)
    }

    /// Queue application bytes for encryption and return the accepted prefix length.
    /// Once a close is requested, nonempty writes return [`io::ErrorKind::BrokenPipe`].
    pub fn write_plaintext(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if self.close_requested && !bytes.is_empty() {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        self.connection.writer().write(bytes)
    }

    /// Queue TLS `close_notify` after the final application bytes. During the
    /// handshake, return [`io::ErrorKind::WouldBlock`] without queuing an alert.
    /// Drive the handshake to completion and retry. After success, repeated
    /// calls are harmless. Write all pending ciphertext before closing the transport.
    pub fn send_close_notify(&mut self) -> io::Result<()> {
        if self.is_handshaking() {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        self.queue_close_notify();
        Ok(())
    }

    /// Finish the write side after all accepted plaintext. If the handshake is
    /// still in progress, keep driving it. The alert is queued automatically
    /// when the handshake succeeds. Repeated requests are harmless.
    pub fn queue_close_notify(&mut self) {
        self.close_requested = true;
        self.flush_close_notify();
    }

    fn flush_close_notify(&mut self) {
        if self.close_requested && !self.is_handshaking() {
            self.connection.send_close_notify();
        }
    }

    /// All ciphertext through the local close alert has been taken. The caller
    /// must still write any bytes it holds before closing the socket.
    pub fn close_complete(&self) -> bool {
        self.close_requested && !self.is_handshaking() && !self.has_pending_output()
    }

    /// Discard this connection and return a best-effort TLS close for one
    /// nonblocking write. Pass any unwritten ciphertext from `take_socket_data`.
    /// Close the socket immediately even if the write is short or would block.
    ///
    /// Returns `None` during the handshake or when earlier ciphertext is pending.
    /// Skipping a record would prevent the peer from authenticating the alert.
    pub fn force_close(mut self, unwritten: &[u8]) -> Option<Vec<u8>> {
        if !unwritten.is_empty() || self.has_pending_output() {
            return None;
        }
        self.send_close_notify().ok()?;
        let bytes = self.take_socket_data();
        (!bytes.is_empty()).then_some(bytes)
    }

    /// Take pending ciphertext. The caller retains its unwritten tail across short writes.
    pub fn take_socket_data(&mut self) -> Vec<u8> {
        let mut bytes = Vec::new();
        self.connection
            .write_tls(&mut bytes)
            .expect("writing TLS records to a Vec is infallible");
        bytes
    }

    pub fn has_pending_output(&self) -> bool {
        self.connection.wants_write()
    }

    pub fn is_handshaking(&self) -> bool {
        self.connection.is_handshaking()
    }

    /// The peer's negotiated ALPN protocol, if any. Check after authentication.
    pub fn alpn_protocol(&self) -> Option<&[u8]> {
        self.connection.alpn_protocol()
    }
}
