// SPDX-License-Identifier: Apache-2.0

//! Bounded QoS 1 submission with publisher-wide ACK progress and failure.

use super::{admission, MqttClientError, PublishCommand, TokioAsyncMqttClient, TokioClientCommand};
use std::fmt;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use tokio::sync::{mpsc, Notify};
use tokio::time::Instant;

/// Limits cover queued and admitted publications until their terminal result.
/// Bytes use the logical command charge documented by `PublishAdmissionConfig`;
/// they exclude spare capacity, shared backing allocations and encoded frames.
#[derive(Clone, Debug)]
pub struct Qos1PublisherConfig {
    pub max_pending_messages: usize,
    pub max_pending_bytes: usize,
}

impl Default for Qos1PublisherConfig {
    fn default() -> Self {
        Self {
            max_pending_messages: 64,
            max_pending_bytes: 64 * 1024 * 1024,
        }
    }
}

/// The first terminal failure is sticky. A publisher never silently skips it.
#[derive(Clone, Debug)]
pub struct Qos1PublishFailure {
    pub sequence: u64,
    pub error: MqttClientError,
}

/// Neither variant submitted the returned command; ownership stays with the caller.
#[derive(Debug)]
pub enum Qos1SubmitError {
    Full(PublishCommand),
    Rejected {
        command: PublishCommand,
        error: MqttClientError,
    },
}

impl fmt::Display for Qos1SubmitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Full(_) => f.write_str("QoS 1 publisher capacity exhausted"),
            Self::Rejected { error, .. } => write!(f, "QoS 1 publication not submitted: {error}"),
        }
    }
}

impl std::error::Error for Qos1SubmitError {}

#[derive(Debug)]
struct AckProgress {
    acked: AtomicU64,
    bytes: AtomicUsize,
    completed: Box<[AtomicU64]>,
    byte_limit: usize,
    failure: OnceLock<Qos1PublishFailure>,
    changed: Notify,
    failed: Notify,
}

impl AckProgress {
    fn available(&self, sequence: u64, bytes: usize) -> bool {
        sequence - self.acked.load(Ordering::Acquire) <= self.completed.len() as u64
            && self.bytes.load(Ordering::Acquire) <= self.byte_limit - bytes
    }

    fn fail(&self, sequence: u64, error: MqttClientError) {
        if self
            .failure
            .set(Qos1PublishFailure { sequence, error })
            .is_ok()
        {
            self.failed.notify_waiters();
            self.changed.notify_waiters();
        }
    }

    fn complete(&self, sequence: u64, bytes: usize, result: Result<(), MqttClientError>) {
        self.bytes.fetch_sub(bytes, Ordering::AcqRel);
        match result {
            Ok(()) => {
                // Successful completions run only on the owning worker. Ring slots
                // are reusable only after the contiguous prefix releases capacity.
                let slot = (sequence % self.completed.len() as u64) as usize;
                self.completed[slot].store(sequence, Ordering::Release);
                let mut prefix = self.acked.load(Ordering::Acquire);
                while let Some(next) = prefix.checked_add(1) {
                    let slot = (next % self.completed.len() as u64) as usize;
                    if self.completed[slot].load(Ordering::Acquire) != next {
                        break;
                    }
                    prefix = next;
                }
                self.acked.store(prefix, Ordering::Release);
            }
            Err(error) => self.fail(sequence, error),
        }
        self.changed.notify_waiters();
    }

    fn result(&self, through: u64) -> Option<Result<(), MqttClientError>> {
        if self.acked.load(Ordering::Acquire) >= through {
            return Some(Ok(()));
        }
        self.failure.get().map(|failure| {
            // A completed prefix remains successful even if a later request fails.
            if self.acked.load(Ordering::Acquire) >= through {
                Ok(())
            } else {
                Err(failure.error.clone())
            }
        })
    }
}

/// An independent asynchronous failure observer; successful ACKs do not wake it.
#[derive(Clone, Debug)]
pub struct Qos1PublisherStatus(Arc<AckProgress>);

impl Qos1PublisherStatus {
    pub fn failure(&self) -> Option<Qos1PublishFailure> {
        self.0.failure.get().cloned()
    }

    pub async fn failed(&self) -> Qos1PublishFailure {
        loop {
            let notified = self.0.failed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if let Some(failure) = self.failure() {
                return failure;
            }
            notified.await;
        }
    }
}

/// Submit individual QoS 1 publications without per-publication receipts.
///
/// A successful submission transfers ownership to the worker queue, not the
/// broker. Local admission failures, negative PUBACKs, session loss and worker
/// termination poison this publisher and wake `status().failed()`. The SDK still
/// owns the normal protocol inflight/replay state. PUBACK results for this API are
/// consumed internally rather than duplicated through `on_published`/`on_error`.
/// Connection-wide events remain available through the normal event handler.
///
/// Each publisher has an independent bounded ACK window, including queued work.
/// Retain the last returned sequence and use `drain_acked` at delivery boundaries.
/// Dropping the publisher or cancelling a reservation/drain does not retract any
/// publication that has already been submitted. No durable storage is implied.
pub struct Qos1Publisher {
    sender: mpsc::Sender<TokioClientCommand>,
    progress: Arc<AckProgress>,
    submitted: u64,
}

fn invalid(reason: &str) -> MqttClientError {
    MqttClientError::InvalidConfiguration {
        field: "qos1_publisher".into(),
        reason: reason.into(),
    }
}

fn closed() -> MqttClientError {
    MqttClientError::ChannelClosed {
        channel: "QoS 1 publisher worker".into(),
    }
}

impl Qos1Publisher {
    pub(super) fn new(
        sender: mpsc::Sender<TokioClientCommand>,
        config: Qos1PublisherConfig,
    ) -> Result<Self, MqttClientError> {
        if config.max_pending_messages == 0
            || config.max_pending_messages > u16::MAX as usize
            || config.max_pending_bytes == 0
        {
            return Err(invalid(
                "Require 1..=65535 pending messages and a nonzero byte limit",
            ));
        }
        Ok(Self {
            sender,
            progress: Arc::new(AckProgress {
                acked: AtomicU64::new(0),
                bytes: AtomicUsize::new(0),
                completed: (0..config.max_pending_messages)
                    .map(|_| AtomicU64::new(0))
                    .collect(),
                byte_limit: config.max_pending_bytes,
                failure: OnceLock::new(),
                changed: Notify::new(),
                failed: Notify::new(),
            }),
            submitted: 0,
        })
    }

    pub fn status(&self) -> Qos1PublisherStatus {
        Qos1PublisherStatus(self.progress.clone())
    }

    pub fn last_sequence(&self) -> u64 {
        self.submitted
    }

    fn charge(&self, command: &PublishCommand) -> Result<usize, MqttClientError> {
        if command.qos != 1 {
            return Err(invalid("Only QoS 1 publications are accepted"));
        }
        if self.submitted == u64::MAX {
            return Err(invalid(
                "Publication sequence exhausted; create a new publisher",
            ));
        }
        if let Some(failure) = self.progress.failure.get() {
            return Err(failure.error.clone());
        }
        let bytes = admission::command_bytes(command)?;
        if bytes > self.progress.byte_limit {
            return Err(invalid("Publication exceeds the publisher byte limit"));
        }
        Ok(bytes)
    }

    // Return the original command without allocating on queue/window backpressure.
    #[allow(clippy::result_large_err)]
    pub fn try_publish(&mut self, command: PublishCommand) -> Result<u64, Qos1SubmitError> {
        let bytes = match self.charge(&command) {
            Ok(bytes) => bytes,
            Err(error) => return Err(Qos1SubmitError::Rejected { command, error }),
        };
        if !self.progress.available(self.submitted + 1, bytes) {
            return Err(Qos1SubmitError::Full(command));
        }
        let permit = match self.sender.try_reserve() {
            Ok(permit) => permit,
            Err(mpsc::error::TrySendError::Full(())) => return Err(Qos1SubmitError::Full(command)),
            Err(mpsc::error::TrySendError::Closed(())) => {
                return Err(Qos1SubmitError::Rejected {
                    command,
                    error: closed(),
                });
            }
        };
        Qos1PublishPermit {
            permit,
            sender: &self.sender,
            progress: &self.progress,
            submitted: &mut self.submitted,
            bytes,
        }
        .send(command)
    }

    /// Reserve queue/window capacity for this command without submitting it.
    /// Cancelling or dropping the reservation leaves publication ownership with
    /// the caller. Send or drop promptly: the permit holds a worker queue slot.
    pub async fn reserve(
        &mut self,
        command: &PublishCommand,
    ) -> Result<Qos1PublishPermit<'_>, MqttClientError> {
        let bytes = self.charge(command)?;
        // Waiting for PUBACKs must not hold a queue slot needed by control commands.
        loop {
            let changed = self.progress.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if let Some(failure) = self.progress.failure.get() {
                return Err(failure.error.clone());
            }
            if self.progress.available(self.submitted + 1, bytes) {
                break;
            }
            tokio::select! {
                _ = changed => {},
                _ = self.sender.closed() => return Err(closed()),
            }
        }
        // The exclusive publisher borrow keeps this credit available while the
        // queue is full. Worker failures still interrupt the queue reservation.
        let status = self.status();
        let permit = tokio::select! {
            biased;
            failure = status.failed() => return Err(failure.error),
            permit = self.sender.reserve() => permit.map_err(|_| closed())?,
        };
        Ok(Qos1PublishPermit {
            permit,
            sender: &self.sender,
            progress: &self.progress,
            submitted: &mut self.submitted,
            bytes,
        })
    }

    /// Wait for every publication through a previously returned sequence to
    /// receive a successful PUBACK. A later publication is outside this fence.
    /// A terminal publisher failure fails unresolved drains; successful prefixes
    /// remain successful. Timeout does not cancel work or poison later drains.
    pub async fn drain_acked(
        &self,
        through: u64,
        deadline: Instant,
    ) -> Result<(), MqttClientError> {
        if through > self.submitted {
            return Err(invalid(
                "Drain sequence has not been submitted by this publisher",
            ));
        }
        loop {
            let changed = self.progress.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if let Some(result) = self.progress.result(through) {
                return result;
            }
            tokio::time::timeout_at(deadline, changed)
                .await
                .map_err(|_| MqttClientError::OperationTimeout {
                    operation: "QoS 1 ACK drain".into(),
                    timeout_ms: 0,
                })?;
        }
    }
}

#[must_use = "Send a publication or drop the permit to release capacity"]
pub struct Qos1PublishPermit<'a> {
    permit: mpsc::Permit<'a, TokioClientCommand>,
    sender: &'a mpsc::Sender<TokioClientCommand>,
    progress: &'a Arc<AckProgress>,
    submitted: &'a mut u64,
    bytes: usize,
}

impl Qos1PublishPermit<'_> {
    /// Submit synchronously. A replacement command must fit the reserved byte charge.
    // Ownership recovery on rejection must not require boxing the command.
    #[allow(clippy::result_large_err)]
    pub fn send(self, command: PublishCommand) -> Result<u64, Qos1SubmitError> {
        let validation = (|| {
            if command.qos != 1 {
                return Err(invalid("Only QoS 1 publications are accepted"));
            }
            if self.sender.is_closed() {
                return Err(closed());
            }
            if let Some(failure) = self.progress.failure.get() {
                return Err(failure.error.clone());
            }
            let bytes = admission::command_bytes(&command)?;
            if bytes > self.bytes {
                return Err(invalid("Command exceeds reserved byte charge"));
            }
            Ok(bytes)
        })();
        let bytes = match validation {
            Ok(bytes) => bytes,
            Err(error) => return Err(Qos1SubmitError::Rejected { command, error }),
        };
        *self.submitted += 1;
        let sequence = *self.submitted;
        self.progress.bytes.fetch_add(bytes, Ordering::AcqRel);
        self.permit
            .send(TokioClientCommand::PublishQos1(Qos1Command {
                command,
                token: AckToken {
                    progress: self.progress.clone(),
                    sequence,
                    bytes,
                    finished: false,
                },
            }));
        // A permit can race receiver teardown. Do not leave an accepted sequence
        // waiting forever even when the closed receiver still owns its queue.
        if self.sender.is_closed() && self.progress.acked.load(Ordering::Acquire) < sequence {
            self.progress.fail(sequence, closed());
        }
        Ok(sequence)
    }
}

#[derive(Debug)]
pub(super) struct Qos1Command {
    pub command: PublishCommand,
    pub token: AckToken,
}

#[derive(Debug)]
pub(super) struct AckToken {
    progress: Arc<AckProgress>,
    sequence: u64,
    bytes: usize,
    finished: bool,
}

impl AckToken {
    pub fn failure(&self) -> Option<MqttClientError> {
        self.progress
            .failure
            .get()
            .map(|failure| failure.error.clone())
    }

    pub fn complete(mut self, result: Result<(), MqttClientError>) {
        self.finished = true;
        self.progress.complete(self.sequence, self.bytes, result);
    }
}

impl Drop for AckToken {
    fn drop(&mut self) {
        if !self.finished {
            self.progress
                .complete(self.sequence, self.bytes, Err(closed()));
        }
    }
}

impl TokioAsyncMqttClient {
    pub fn qos1_publisher(
        &self,
        config: Qos1PublisherConfig,
    ) -> Result<Qos1Publisher, MqttClientError> {
        Qos1Publisher::new(self.command_tx.clone(), config)
    }
}

#[cfg(test)]
mod tests;
