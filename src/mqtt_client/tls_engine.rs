// SPDX-License-Identifier: Apache-2.0

use std::io;
use std::sync::Arc;
use std::time::Instant;

use rustls::pki_types::ServerName;
use rustls::ClientConfig;

use super::commands::{PublishCommand, SubscribeCommand, UnsubscribeCommand};
use super::engine::{MqttEngine, MqttEvent};
use super::error::MqttClientError;
use super::opts::MqttClientOptions;
use super::tls_records::TlsRecordEngine;
use crate::mqtt_serde::mqttv5::common::properties::Property;

/// A "Sans-I/O" MQTT over TLS protocol engine.
///
/// This engine combines the `MqttEngine` (MQTT state machine) with `rustls` (TLS state machine)
/// to provide a complete MQTT-over-TLS implementation that does not perform any direct I/O.
pub struct TlsMqttEngine {
    mqtt_engine: MqttEngine,
    tls: TlsRecordEngine,
    outgoing_plaintext: Vec<u8>,
    closing: bool,
}

impl TlsMqttEngine {
    pub fn new(
        options: MqttClientOptions,
        server_name: &str,
        config: Arc<ClientConfig>,
    ) -> Result<Self, MqttClientError> {
        Self::new_at(options, server_name, config, Instant::now())
    }

    /// Construct the MQTT clock at the caller's monotonic origin. Rustls uses
    /// the supplied configuration for certificate verification and its time source.
    pub fn new_at(
        options: MqttClientOptions,
        server_name: &str,
        config: Arc<ClientConfig>,
        now: Instant,
    ) -> Result<Self, MqttClientError> {
        let mqtt_engine = MqttEngine::try_new_at(options, now)?;
        let server_name = ServerName::try_from(server_name)
            .map_err(|e| MqttClientError::InternalError {
                message: format!("Invalid server name: {e}"),
            })?
            .to_owned();
        let tls = TlsRecordEngine::new(server_name, config).map_err(|e| {
            MqttClientError::InternalError {
                message: format!("Failed to create TLS connection: {e}"),
            }
        })?;
        Ok(Self {
            mqtt_engine,
            tls,
            outgoing_plaintext: Vec::new(),
            closing: false,
        })
    }

    /// Start a fresh TLS handshake while retaining the MQTT session/inflight state.
    pub fn reset_for_new_transport(&mut self) -> Result<(), MqttClientError> {
        self.reset_for_new_transport_at(self.mqtt_engine.host_now())
    }

    /// Reset TLS and MQTT together at the supplied time.
    pub fn reset_for_new_transport_at(&mut self, now: Instant) -> Result<(), MqttClientError> {
        self.mqtt_engine.begin_update(now)?;
        self.tls
            .reset_for_new_transport()
            .map_err(|e| MqttClientError::InternalError {
                message: e.to_string(),
            })?;
        self.outgoing_plaintext.clear();
        self.closing = false;
        self.mqtt_engine.reset_for_new_transport_at(now)
    }

    pub fn handle_connection_lost(&mut self) {
        self.mqtt_engine.handle_connection_lost();
    }

    /// Record transport loss and schedule any reconnect using the caller's clock.
    pub fn handle_connection_lost_at(&mut self, now: Instant) -> Result<(), MqttClientError> {
        self.mqtt_engine.handle_connection_lost_at(now)
    }

    /// Feed encrypted data received from the socket into the TLS engine.
    pub fn handle_socket_data(&mut self, data: &[u8]) -> Result<(), MqttClientError> {
        self.handle_socket_data_at(data, self.mqtt_engine.host_now())
    }

    /// Process ciphertext at one caller-supplied MQTT timestamp. Events are
    /// available through `take_events` or the next tick.
    pub fn handle_socket_data_at(
        &mut self,
        mut data: &[u8],
        now: Instant,
    ) -> Result<(), MqttClientError> {
        self.mqtt_engine.begin_update(now)?;
        let mut buf = [0; 4096];
        while !data.is_empty() {
            let consumed = self.tls.handle_socket_data(data).map_err(|error| {
                MqttClientError::InternalError {
                    message: format!("TLS input error: {error}"),
                }
            })?;
            if consumed == 0 {
                break;
            }
            data = &data[consumed..];
            loop {
                match self.tls.read_plaintext(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        let events = self.mqtt_engine.handle_incoming_at(&buf[..n], now)?;
                        self.mqtt_engine.defer_events(events);
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                    Err(e) => {
                        return Err(MqttClientError::InternalError {
                            message: format!("Plaintext read error: {e}"),
                        })
                    }
                }
            }
        }
        Ok(())
    }

    /// Take encrypted data from the TLS engine to be sent to the socket.
    pub fn take_socket_data(&mut self) -> Vec<u8> {
        self.tls.take_socket_data()
    }

    /// Drop the MQTT session and queued commands without sending DISCONNECT.
    /// Pass any unwritten ciphertext from `take_socket_data`. If a TLS close is
    /// available, try one nonblocking write, then close the socket immediately.
    /// See [`TlsRecordEngine::force_close`].
    pub fn force_close(self, unwritten: &[u8]) -> Option<Vec<u8>> {
        self.tls.force_close(unwritten)
    }

    /// Drive both engines, tolerating stale host-clock samples.
    pub fn handle_tick(&mut self, now: Instant) -> Vec<MqttEvent> {
        self.handle_tick_at(now.max(self.mqtt_engine.host_now()))
            .unwrap_or_else(|error| vec![MqttEvent::Error(error)])
    }

    /// Drive buffered input, timers and outgoing MQTT at one caller-supplied timestamp.
    pub fn handle_tick_at(&mut self, now: Instant) -> Result<Vec<MqttEvent>, MqttClientError> {
        let mut mqtt_events = self.mqtt_engine.handle_incoming_at(&[], now)?;
        mqtt_events.extend(self.mqtt_engine.handle_tick_at(now)?);
        if self.outgoing_plaintext.is_empty() {
            self.outgoing_plaintext = self.mqtt_engine.take_outgoing_at(now)?;
        }
        if !self.outgoing_plaintext.is_empty() {
            match self.tls.write_plaintext(&self.outgoing_plaintext) {
                Ok(written) => {
                    self.outgoing_plaintext.drain(..written);
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                Err(error) => mqtt_events.push(MqttEvent::Error(MqttClientError::InternalError {
                    message: format!("TLS plaintext write failed: {error}"),
                })),
            }
        }
        if self.closing && self.plaintext_drained() {
            self.tls.queue_close_notify();
        }
        mqtt_events.extend(self.mqtt_engine.take_events());
        Ok(mqtt_events)
    }

    /// Initiate the MQTT connection (sends CONNECT packet).
    /// This should be called after the TLS handshake is potentially complete,
    /// or just to kick off the MQTT level.
    pub fn connect(&mut self) -> Result<(), MqttClientError> {
        self.command_engine()?.connect()
    }

    /// Queue MQTT CONNECT at the caller's monotonic timestamp.
    pub fn connect_at(&mut self, now: Instant) -> Result<(), MqttClientError> {
        self.command_engine()?.connect_at(now)
    }

    pub fn engine(&self) -> &MqttEngine {
        &self.mqtt_engine
    }

    /// Direct access bypasses the TLS shutdown checks. Stop issuing commands
    /// after [`Self::disconnect_and_close`] until the transport is reset.
    pub fn engine_mut(&mut self) -> &mut MqttEngine {
        &mut self.mqtt_engine
    }

    fn command_engine(&mut self) -> Result<&mut MqttEngine, MqttClientError> {
        if self.closing {
            return Err(MqttClientError::InvalidState {
                expected: "open TLS write side".into(),
                actual: "TLS shutdown requested".into(),
            });
        }
        Ok(&mut self.mqtt_engine)
    }

    // Delegation methods
    pub fn publish(&mut self, command: PublishCommand) -> Result<Option<u16>, MqttClientError> {
        self.command_engine()?.publish(command)
    }

    /// Publish at the caller's monotonic timestamp.
    pub fn publish_at(
        &mut self,
        command: PublishCommand,
        now: Instant,
    ) -> Result<Option<u16>, MqttClientError> {
        self.command_engine()?.publish_at(command, now)
    }

    pub fn subscribe(&mut self, command: SubscribeCommand) -> Result<u16, MqttClientError> {
        self.command_engine()?.subscribe(command)
    }

    /// Subscribe at the caller's monotonic timestamp.
    pub fn subscribe_at(
        &mut self,
        command: SubscribeCommand,
        now: Instant,
    ) -> Result<u16, MqttClientError> {
        self.command_engine()?.subscribe_at(command, now)
    }

    pub fn unsubscribe(&mut self, command: UnsubscribeCommand) -> Result<u16, MqttClientError> {
        self.command_engine()?.unsubscribe(command)
    }

    /// Unsubscribe at the caller's monotonic timestamp.
    pub fn unsubscribe_at(
        &mut self,
        command: UnsubscribeCommand,
        now: Instant,
    ) -> Result<u16, MqttClientError> {
        self.command_engine()?.unsubscribe_at(command, now)
    }

    pub fn disconnect(&mut self) -> Result<(), MqttClientError> {
        self.mqtt_engine.disconnect()
    }

    /// Queue MQTT DISCONNECT at the caller's monotonic timestamp.
    pub fn disconnect_at(&mut self, now: Instant) -> Result<(), MqttClientError> {
        self.mqtt_engine.disconnect_at(now)
    }

    /// Request MQTT disconnect followed by TLS `close_notify`. Keep driving
    /// ticks, handshake input and socket writes until [`Self::disconnect_complete`]
    /// and the caller's write buffer is empty.
    pub fn disconnect_and_close(&mut self) -> Result<(), MqttClientError> {
        self.disconnect_and_close_at(self.mqtt_engine.host_now())
    }

    /// Request MQTT and TLS shutdown at the caller's monotonic timestamp.
    /// If MQTT rejects the disconnect, the TLS write side stays open.
    pub fn disconnect_and_close_at(&mut self, now: Instant) -> Result<(), MqttClientError> {
        self.disconnect_at(now)?;
        self.closing = true;
        Ok(())
    }

    pub fn try_disconnect(&mut self) -> Result<(), MqttClientError> {
        self.mqtt_engine.try_disconnect()
    }

    pub fn try_disconnect_with(
        &mut self,
        reason_code: u8,
        properties: Vec<Property>,
    ) -> Result<(), MqttClientError> {
        self.mqtt_engine
            .try_disconnect_with(reason_code, properties)
    }

    /// Queue MQTT DISCONNECT with a reason and properties at the supplied time.
    pub fn try_disconnect_with_at(
        &mut self,
        reason_code: u8,
        properties: Vec<Property>,
        now: Instant,
    ) -> Result<(), MqttClientError> {
        self.mqtt_engine
            .try_disconnect_with_at(reason_code, properties, now)
    }

    fn plaintext_drained(&self) -> bool {
        self.outgoing_plaintext.is_empty() && !self.mqtt_engine.has_pending_output()
    }

    /// All queued MQTT plaintext and TLS records, including any requested
    /// close alert, have been drained into the caller's write buffer.
    pub fn disconnect_complete(&self) -> bool {
        if self.closing {
            return self.tls.close_complete();
        }
        !self.is_connected() && self.plaintext_drained() && !self.tls.has_pending_output()
    }

    pub fn is_connected(&self) -> bool {
        self.mqtt_engine.is_connected()
    }

    pub fn mqtt_version(&self) -> u8 {
        self.mqtt_engine.mqtt_version()
    }

    pub fn try_send_ping(&mut self) -> Result<(), MqttClientError> {
        self.command_engine()?.try_send_ping()
    }

    /// Send a ping at the caller's monotonic timestamp.
    pub fn try_send_ping_at(&mut self, now: Instant) -> Result<(), MqttClientError> {
        self.command_engine()?.try_send_ping_at(now)
    }

    pub fn try_auth(
        &mut self,
        reason_code: u8,
        properties: Vec<Property>,
    ) -> Result<(), MqttClientError> {
        self.command_engine()?.try_auth(reason_code, properties)
    }

    /// Send an MQTT AUTH packet at the caller's monotonic timestamp.
    pub fn try_auth_at(
        &mut self,
        reason_code: u8,
        properties: Vec<Property>,
        now: Instant,
    ) -> Result<(), MqttClientError> {
        self.command_engine()?
            .try_auth_at(reason_code, properties, now)
    }

    pub fn take_events(&mut self) -> Vec<MqttEvent> {
        self.mqtt_engine.take_events()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn client_config() -> Arc<ClientConfig> {
        Arc::new(
            ClientConfig::builder_with_provider(Arc::new(rustls_openssl::default_provider()))
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_root_certificates(rustls::RootCertStore::empty())
                .with_no_client_auth(),
        )
    }

    #[test]
    fn test_tls_engine_creation() {
        let options = MqttClientOptions::builder()
            .client_id("test_client")
            .build();
        let engine = TlsMqttEngine::new(options, "localhost", client_config()).unwrap();
        assert!(!engine.is_connected());
    }

    #[test]
    fn construction_rejects_zero_event_capacity() {
        let options = MqttClientOptions::builder().max_event_count(0).build();
        assert!(matches!(
            TlsMqttEngine::new_at(options, "localhost", client_config(), Instant::now()),
            Err(MqttClientError::InvalidConfiguration { .. })
        ));
    }

    #[test]
    fn polling_tls_with_empty_input_keeps_the_handshake_open() {
        let mut records =
            TlsRecordEngine::new("localhost".try_into().unwrap(), client_config()).unwrap();
        assert_eq!(records.handle_socket_data(&[]).unwrap(), 0);
        assert!(records.has_pending_output() && records.is_handshaking());
        assert_eq!(
            records.read_plaintext(&mut [0]).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
    }
}
