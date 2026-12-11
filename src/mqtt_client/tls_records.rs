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
        })
    }

    /// Discard the old stream and start a handshake with the same identity and configuration.
    pub fn reset_for_new_transport(&mut self) -> Result<(), rustls::Error> {
        self.connection = ClientConnection::new(self.config.clone(), self.server_name.clone())?;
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
        Ok(consumed)
    }

    /// Read decrypted application bytes. With a nonempty output slice, WouldBlock
    /// means more records are needed; `Ok(0)` means the peer sent close_notify.
    pub fn read_plaintext(&mut self, output: &mut [u8]) -> io::Result<usize> {
        self.connection.reader().read(output)
    }

    /// Queue application bytes for encryption and return the accepted prefix length.
    pub fn write_plaintext(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.connection.writer().write(bytes)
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
