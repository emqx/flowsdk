// SPDX-License-Identifier: Apache-2.0

use super::{DefaultTime, MqttClientError, MqttClientOptions, MqttEngine, TimePoint};
#[cfg(not(target_has_atomic = "ptr"))]
use alloc::rc::Rc as Shared;
use alloc::string::String;
#[cfg(target_has_atomic = "ptr")]
use alloc::sync::Arc as Shared;
use core::ops::Deref;

/// An engine sharing an immutable options template with other engines.
/// See [`MqttEngine::try_new_shared_at`].
pub type SharedMqttEngine<T = DefaultTime> = MqttEngine<T, SharedMqttClientOptions>;

/// Per-client settings returned by [`SharedMqttEngine::options`].
pub struct SharedMqttClientOptions {
    /// The current identifier, including any broker-assigned value.
    pub client_id: String,
    /// The current automatic reconnect policy for this engine.
    pub reconnect: bool,
    template: Shared<MqttClientOptions>,
}

impl SharedMqttClientOptions {
    /// The original shared settings. Use `client_id` and `reconnect` on
    /// this client for the effective values of those two fields.
    pub fn template(&self) -> &MqttClientOptions {
        &self.template
    }
}

impl<T: TimePoint> MqttEngine<T> {
    /// Create an engine with its own client ID and a shared configuration.
    ///
    /// Reuse one `Arc` across engines (`Rc` on targets without pointer atomics).
    /// The given ID overrides the template ID. Broker-assigned IDs and calls
    /// to [`Self::set_reconnect`] affect only this engine. Validation is the
    /// same as for [`Self::try_new_at`].
    ///
    /// ```
    /// use flowsdk::{mqtt_client::{MqttClientOptions, MqttEngine}, time::Timestamp};
    /// use std::sync::Arc;
    ///
    /// let template = Arc::new(MqttClientOptions::builder().keep_alive(30).build());
    /// let now = Timestamp::ZERO;
    /// let a = MqttEngine::try_new_shared_at(template.clone(), "a", now).unwrap();
    /// let b = MqttEngine::try_new_shared_at(template, "b", now).unwrap();
    /// assert_eq!(a.options().client_id, "a");
    /// assert_eq!(b.options().template().keep_alive, 30);
    /// ```
    pub fn try_new_shared_at(
        template: Shared<MqttClientOptions>,
        client_id: impl Into<String>,
        now: T,
    ) -> Result<SharedMqttEngine<T>, MqttClientError> {
        Self::validate_options(&template, now)?;
        Ok(SharedMqttEngine::with_options(
            SharedMqttClientOptions {
                client_id: client_id.into(),
                reconnect: template.reconnect,
                template,
            },
            now,
        ))
    }
}

// Keep the owned layout inline. Only the two settings that can change after
// construction need separate accessors for the shared layout.
pub trait EngineConfig {
    fn common(&self) -> &MqttClientOptions;
    fn client_id(&self) -> &str;
    fn set_client_id(&mut self, id: String);
    fn reconnect(&self) -> bool;
    fn set_reconnect(&mut self, enabled: bool);
}

impl EngineConfig for MqttClientOptions {
    fn common(&self) -> &MqttClientOptions {
        self
    }
    fn client_id(&self) -> &str {
        &self.client_id
    }
    fn set_client_id(&mut self, id: String) {
        self.client_id = id;
    }
    fn reconnect(&self) -> bool {
        self.reconnect
    }
    fn set_reconnect(&mut self, enabled: bool) {
        self.reconnect = enabled;
    }
}

impl EngineConfig for SharedMqttClientOptions {
    fn common(&self) -> &MqttClientOptions {
        &self.template
    }
    fn client_id(&self) -> &str {
        &self.client_id
    }
    fn set_client_id(&mut self, id: String) {
        self.client_id = id;
    }
    fn reconnect(&self) -> bool {
        self.reconnect
    }
    fn set_reconnect(&mut self, enabled: bool) {
        self.reconnect = enabled;
    }
}

// Only the engine dereferences the shared template. Its public options()
// always returns the per-client view.
pub(super) struct Config<O> {
    pub(super) local: O,
}

impl<O: EngineConfig> Deref for Config<O> {
    type Target = MqttClientOptions;
    fn deref(&self) -> &Self::Target {
        self.local.common()
    }
}
