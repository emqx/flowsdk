// SPDX-License-Identifier: Apache-2.0

#[cfg(feature = "std")]
pub mod async_client;
#[cfg(feature = "std")]
pub mod client;
pub mod commands;
pub mod engine;
pub mod error;
pub mod inflight;
pub mod no_io_client;
pub mod opts;
#[cfg(all(test, feature = "std", feature = "shared-payloads"))]
mod payload_tests;
#[cfg(feature = "protocol-testing")]
pub mod raw_packet;
#[cfg(feature = "tls-proto")]
pub mod tls_engine;
#[cfg(feature = "tls-proto")]
pub mod tls_records;
#[cfg(feature = "async-client")]
pub mod tokio_async_client;
#[cfg(feature = "quic")]
pub mod tokio_quic_client;
#[cfg(feature = "async-client")]
pub mod transport;
pub mod types;

// Re-exports
#[cfg(feature = "durable-session")]
pub use crate::mqtt_session::{ClientSessionState, ClientSessionStore};
#[cfg(feature = "std")]
pub use async_client::{AsyncClientConfig, AsyncMqttClient, MqttEventHandler};
#[cfg(feature = "std")]
pub use client::MqttClient;
pub use commands::{
    PublishBuilderError, PublishCommand, PublishCommandBuilder, SubscribeBuilderError,
    SubscribeCommand, SubscribeCommandBuilder, UnsubscribeCommand,
};
pub use engine::{
    MqttEngine, MqttEvent, MqttMessage, OperationKind, PortableMqttEngine, SharedMqttClientOptions,
    SharedMqttEngine,
};
#[cfg(feature = "quic-proto")]
pub use engine::{QuicMqttEngine, QuicZeroRttConfig, QuicZeroRttStatus};
pub use error::{MqttClientError, MqttClientResult};
pub use no_io_client::{NoIoMqttClient, PortableNoIoMqttClient};
pub use opts::{MqttClientOptions, MqttClientOptionsBuilder, OperationTimeouts};
#[cfg(feature = "tls-proto")]
pub use tls_engine::TlsMqttEngine;
#[cfg(feature = "tls-proto")]
pub use tls_records::TlsRecordEngine;
#[cfg(feature = "async-client")]
pub use tokio_async_client::{
    PublishAdmissionConfig, PublishBatchAdmission, PublishBatchAdmissionError,
    TokioAsyncClientConfig, TokioAsyncMqttClient, TokioMqttEvent, TokioMqttEventHandler,
};
#[cfg(feature = "quic")]
pub use tokio_quic_client::TokioQuicMqttClient;
pub use types::{
    AuthResult, ConnectionResult, PingResult, PublishResult, SubscribeResult, Subscription,
    UnsubscribeResult,
};
