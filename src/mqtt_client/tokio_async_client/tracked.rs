// SPDX-License-Identifier: Apache-2.0
//! Opt-in operation receipts. Enqueueing transfers publication ownership to the worker.
use super::qos0::{Qos0Fence, WriteProgress};
use super::*;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use tokio::sync::Notify;
use tokio::time::Instant as Deadline;

#[derive(Debug)]
pub struct TrackedPublishError {
    /// Whether engine admission has been observed when this error is returned.
    /// On timeout, `false` does not prevent later admission or make retrying safe.
    pub admitted: bool,
    pub error: MqttClientError,
}

#[derive(Debug)]
pub(super) struct Completion {
    at: Deadline,
    result: Result<PublishResult, MqttClientError>,
}

#[derive(Debug)]
pub(super) struct Receipt {
    // Only the worker publishes these immutable milestones. Waiters never
    // change the request or contend with admission over mutable receipt state.
    pub generation: OnceLock<Arc<WriteProgress>>,
    pub completion: OnceLock<Completion>,
    pub written: OnceLock<Result<(), MqttClientError>>,
    confirmation_changed: Notify,
    // Streaming publishers normally inspect a completed fence only at close.
    // Allocate a separate notifier only when a drain actually has to wait.
    written_changed: OnceLock<Box<Notify>>,
    pub deadline: Deadline,
    pub pooled_qos0: bool,
    pub qos0_sequence: AtomicU64,
}

impl Receipt {
    pub fn new(deadline: Deadline) -> Self {
        Self {
            generation: OnceLock::new(),
            completion: OnceLock::new(),
            written: OnceLock::new(),
            confirmation_changed: Notify::new(),
            written_changed: OnceLock::new(),
            deadline,
            pooled_qos0: false,
            qos0_sequence: AtomicU64::new(0),
        }
    }

    pub fn new_qos0(deadline: Deadline) -> Self {
        let mut receipt = Self::new(deadline);
        receipt.pooled_qos0 = true;
        receipt
    }

    pub fn reset_qos0(&mut self, deadline: Deadline) {
        self.generation.take();
        self.completion.take();
        self.written.take();
        *self.qos0_sequence.get_mut() = 0;
        self.deadline = deadline;
    }

    fn qos0_fence(&self) -> Option<Qos0Fence> {
        let sequence = self.qos0_sequence.load(Ordering::Acquire);
        (sequence != 0).then(|| Qos0Fence {
            generation: self
                .generation
                .get()
                .expect("admitted QoS 0 generation")
                .clone(),
            sequence,
        })
    }

    pub fn set_qos0_sequence(&self, sequence: u64) {
        self.qos0_sequence.store(sequence, Ordering::Release);
        // A drain obtained before admission still owns this receipt. Wake it
        // once so it can switch to generation-wide transport progress.
        if let Some(changed) = self.written_changed.get() {
            changed.notify_waiters();
        }
    }

    pub fn is_admitted(&self) -> bool {
        self.generation.get().is_some()
    }

    pub fn fail(&self, error: MqttClientError) {
        self.complete(Err(error.clone()));
        self.written(Err(error));
    }

    pub fn written(&self, result: Result<(), MqttClientError>) {
        if self.written.set(result).is_ok() {
            if let Some(changed) = self.written_changed.get() {
                changed.notify_waiters();
            }
        }
    }

    pub fn complete(&self, result: Result<PublishResult, MqttClientError>) {
        // Preserve confirmation timing even if nobody is currently waiting.
        if self
            .completion
            .set(Completion {
                at: Deadline::now(),
                result,
            })
            .is_ok()
        {
            self.confirmation_changed.notify_waiters();
        }
    }
}

/// One publication, independently identified from its reusable MQTT packet ID.
/// Dropping this handle or cancelling `wait` never retracts a queued publication.
pub struct PublishOperation {
    pub(super) receipt: Arc<Receipt>,
    timed_out: bool,
}

impl PublishOperation {
    pub(super) fn new(receipt: Arc<Receipt>) -> Self {
        Self {
            receipt,
            timed_out: false,
        }
    }

    pub fn drain_receipt(&self) -> PublishDrain {
        PublishDrain(match self.receipt.qos0_fence() {
            Some(fence) => Drain::Qos0(fence),
            None => Drain::Receipt(self.receipt.clone()),
        })
    }

    /// QoS 0 completes at engine admission; QoS 1/2 at PUBACK/PUBCOMP (or rejection).
    /// Timeout stops only this wait; even a command awaiting admission may still
    /// publish afterward. A timeout is not evidence that retrying is safe.
    /// Cancelling this wait preserves its original deadline. Confirmations recorded
    /// before that deadline remain available when the wait resumes afterward.
    pub async fn wait(&mut self) -> Result<PublishResult, TrackedPublishError> {
        if self.timed_out {
            return Err(self.timeout_error());
        }
        loop {
            if let Some(result) = self.completed_result() {
                return result;
            }
            if Deadline::now() >= self.receipt.deadline {
                // A timely completion may have arrived between the first read
                // and observing the deadline. Prefer it over a local timeout.
                if let Some(result) = self.completed_result() {
                    return result;
                }
                // Cache timeout only on this handle. It neither changes worker
                // state nor poisons the independently observable write fence.
                self.timed_out = true;
                return Err(self.timeout_error());
            }
            // Register then recheck to avoid missing a concurrent completion.
            // Already completed receipts never need a notification waiter.
            let changed = self.receipt.confirmation_changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if self.receipt.completion.get().is_some() {
                continue;
            }
            let _ = tokio::time::timeout_at(self.receipt.deadline, changed).await;
        }
    }

    fn completed_result(&self) -> Option<Result<PublishResult, TrackedPublishError>> {
        self.receipt.completion.get().map(|completion| {
            if completion.at < self.receipt.deadline {
                completion
                    .result
                    .clone()
                    .map_err(|error| TrackedPublishError {
                        admitted: self.receipt.is_admitted(),
                        error,
                    })
            } else {
                Err(self.timeout_error())
            }
        })
    }

    fn timeout_error(&self) -> TrackedPublishError {
        TrackedPublishError {
            admitted: self.receipt.is_admitted(),
            error: MqttClientError::OperationTimeout {
                operation: "tracked publish".into(),
                timeout_ms: 0,
            },
        }
    }
}

/// A per-operation local transport write-and-flush fence.
/// Success does not prove broker delivery.
#[derive(Clone)]
pub struct PublishDrain(Drain);

#[derive(Clone)]
enum Drain {
    Receipt(Arc<Receipt>),
    Qos0(Qos0Fence),
}

impl PublishDrain {
    /// Compare the transports on which the operations were admitted. Every new
    /// transport, including an intentional reconnect, has a distinct generation.
    pub fn same_connection(&self, other: &Self) -> bool {
        match (self.generation(), other.generation()) {
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            _ => false,
        }
    }
    pub fn is_written(&self) -> bool {
        match &self.0 {
            Drain::Qos0(fence) => matches!(fence.result(), Some(Ok(()))),
            Drain::Receipt(receipt) => match receipt.qos0_fence() {
                Some(fence) => matches!(fence.result(), Some(Ok(()))),
                None => matches!(receipt.written.get(), Some(Ok(()))),
            },
        }
    }

    fn generation(&self) -> Option<&Arc<WriteProgress>> {
        match &self.0 {
            Drain::Receipt(receipt) => receipt.generation.get(),
            Drain::Qos0(fence) => Some(&fence.generation),
        }
    }

    /// Wait only through this operation, without disconnecting the shared client.
    pub async fn drain_through(&self, deadline: Deadline) -> Result<(), MqttClientError> {
        let receipt = match &self.0 {
            Drain::Qos0(fence) => return fence.drain_through(deadline).await,
            Drain::Receipt(receipt) => receipt,
        };
        loop {
            if let Some(fence) = receipt.qos0_fence() {
                return fence.drain_through(deadline).await;
            }
            if let Some(result) = receipt.written.get() {
                return result.clone();
            }
            let changed = receipt
                .written_changed
                .get_or_init(|| Box::new(Notify::new()))
                .notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if receipt.written.get().is_some() || receipt.qos0_sequence.load(Ordering::Acquire) != 0
            {
                continue;
            }
            tokio::time::timeout_at(deadline, changed)
                .await
                .map_err(|_| MqttClientError::OperationTimeout {
                    operation: "publish drain".into(),
                    timeout_ms: 0,
                })?;
        }
    }
}

#[derive(Debug)]
pub(super) struct TrackedCommand {
    pub command: Option<PublishCommand>,
    pub receipt: Arc<Receipt>,
}

impl TrackedCommand {
    pub fn take_command(&mut self) -> PublishCommand {
        self.command.take().expect("tracked command consumed once")
    }
}

impl Drop for TrackedCommand {
    fn drop(&mut self) {
        // Also wakes waiters when the worker is aborted with queued commands.
        if !self.receipt.is_admitted() {
            self.receipt.fail(MqttClientError::OperationCancelled {
                operation: "publish worker stopped before admission".into(),
            });
        }
    }
}

/// One reserved slot in the worker's bounded command queue.
///
/// No publication or receipt exists until [`Self::send`]. Dropping the permit
/// releases its capacity without submitting anything. Send or drop promptly:
/// holding it consumes capacity also used by connection and control commands.
#[derive(Debug)]
#[must_use = "Send a tracked publication or drop the permit to release capacity"]
pub struct TrackedPublishPermit<'a> {
    pub(super) permit: mpsc::Permit<'a, TokioClientCommand>,
    pub(super) sender: &'a mpsc::Sender<TokioClientCommand>,
}

impl TrackedPublishPermit<'_> {
    /// Submit without yielding and return the receipt before the caller can be
    /// cancelled. The deadline bounds confirmation waiting, not publication.
    ///
    /// A reservation may send after the worker starts closing its queue. If the
    /// worker stops before admission, the receipt reports that terminal failure.
    pub fn send(self, command: PublishCommand, deadline: Deadline) -> PublishOperation {
        let receipt = Arc::new(Receipt::new(deadline));
        self.send_receipt(command, receipt)
    }

    pub(super) fn send_receipt(
        self,
        command: PublishCommand,
        receipt: Arc<Receipt>,
    ) -> PublishOperation {
        if !self.sender.is_closed() {
            self.permit
                .send(TokioClientCommand::PublishTracked(TrackedCommand {
                    command: Some(command),
                    receipt: receipt.clone(),
                }));
        }
        // A permit can send after receiver teardown has drained the queue.
        // Recheck after sending so that race cannot strand an unadmitted receipt.
        // Already admitted operations retain their graceful shutdown milestones.
        if self.sender.is_closed() && !receipt.is_admitted() {
            receipt.fail(MqttClientError::OperationCancelled {
                operation: "publish worker stopped before admission".into(),
            });
        }
        PublishOperation::new(receipt)
    }
}

impl TokioAsyncMqttClient {
    /// Enqueue without yielding, so the caller can retain its receipt atomically.
    /// A full command channel has not admitted the publication and is retryable.
    /// After successful enqueueing, dropping the operation or reaching `deadline`
    /// does not cancel publication. The deadline bounds confirmation waiting only.
    pub fn try_publish_tracked(
        &self,
        command: PublishCommand,
        deadline: Deadline,
    ) -> Result<PublishOperation, MqttClientError> {
        self.try_publish_tracked_recover(command, deadline)
            .map_err(|error| match error {
                mpsc::error::TrySendError::Full(_) => MqttClientError::BufferFull {
                    buffer_type: "tracked command queue".into(),
                    capacity: self._config.command_queue_size,
                },
                mpsc::error::TrySendError::Closed(_) => MqttClientError::ChannelClosed {
                    channel: "tracked command queue".into(),
                },
            })
    }

    /// Like [`Self::try_publish_tracked`], but returns the original command if
    /// the queue is full or closed. Neither error submits the publication, so
    /// callers can retry without cloning its topic, payload or properties.
    pub fn try_publish_tracked_recover(
        &self,
        command: PublishCommand,
        deadline: Deadline,
    ) -> Result<PublishOperation, mpsc::error::TrySendError<PublishCommand>> {
        let permit = match self.command_tx.try_reserve() {
            Ok(permit) => permit,
            Err(mpsc::error::TrySendError::Full(())) => {
                return Err(mpsc::error::TrySendError::Full(command));
            }
            Err(mpsc::error::TrySendError::Closed(())) => {
                return Err(mpsc::error::TrySendError::Closed(command));
            }
        };
        Ok(TrackedPublishPermit {
            permit,
            sender: &self.command_tx,
        }
        .send(command, deadline))
    }

    /// Wait for command-queue capacity without submitting or allocating a receipt.
    ///
    /// Cancelling this wait submits nothing and leaves the caller's command
    /// untouched; it only loses the caller's place in the capacity wait queue.
    /// There is no implicit timeout. Apply a deadline to this wait separately,
    /// then use [`TrackedPublishPermit::send`] to submit and retain the operation
    /// without an intervening suspension. Queue closure returns `ChannelClosed`.
    /// This queue is not serviced while an event callback is blocked.
    ///
    /// ```no_run
    /// use flowsdk::mqtt_client::{commands::PublishCommand, TokioAsyncMqttClient};
    /// use flowsdk::mqtt_client::tokio_async_client::PublishOperation;
    /// use tokio::time::{timeout_at, Instant};
    ///
    /// # async fn submit(
    /// #     client: &TokioAsyncMqttClient,
    /// #     command: PublishCommand,
    /// #     deadline: Instant,
    /// # ) -> Result<PublishOperation, Box<dyn std::error::Error>> {
    /// let permit = timeout_at(deadline, client.reserve_publish_tracked()).await??;
    /// let operation = permit.send(command, deadline);
    /// // Save this operation before awaiting its confirmation.
    /// # Ok(operation)
    /// # }
    /// ```
    pub async fn reserve_publish_tracked(
        &self,
    ) -> Result<TrackedPublishPermit<'_>, MqttClientError> {
        self.command_tx
            .reserve()
            .await
            .map(|permit| TrackedPublishPermit {
                permit,
                sender: &self.command_tx,
            })
            .map_err(|_| MqttClientError::ChannelClosed {
                channel: "tracked command queue".into(),
            })
    }
}

#[cfg(test)]
#[path = "tracked_tests.rs"]
mod tests;
