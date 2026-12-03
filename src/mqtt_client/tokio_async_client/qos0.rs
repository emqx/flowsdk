// SPDX-License-Identifier: Apache-2.0

//! Reusable admission receipts and ordered write progress for streaming QoS 0.

use super::tracked::{Receipt, TrackedPublishPermit};
use super::{
    MqttClientError, PublishCommand, PublishOperation, TokioAsyncMqttClient, TokioClientCommand,
};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use tokio::sync::{mpsc, Notify};
use tokio::time::Instant;

#[derive(Debug, Default)]
pub(super) struct WriteProgress {
    written: AtomicU64,
    failure: OnceLock<MqttClientError>,
    changed: OnceLock<Box<Notify>>,
}

/// A fence into the consecutive successful writes of one transport generation.
#[derive(Clone, Debug)]
pub(super) struct Qos0Fence {
    pub generation: Arc<WriteProgress>,
    pub sequence: u64,
}

impl Qos0Fence {
    pub fn result(&self) -> Option<Result<(), MqttClientError>> {
        // A later failure must never overwrite the already written prefix.
        if self.generation.written.load(Ordering::Acquire) >= self.sequence {
            Some(Ok(()))
        } else {
            self.generation.failure.get().map(|error| {
                // A prefix write may have completed between the first load and
                // this later transport failure. Failure publication orders all
                // preceding writes; re-read before classifying this fence.
                if self.generation.written.load(Ordering::Acquire) >= self.sequence {
                    Ok(())
                } else {
                    Err(error.clone())
                }
            })
        }
    }

    pub fn finish(&self, result: Result<(), MqttClientError>) {
        match result {
            Ok(()) => {
                // The worker writes frames in order and never continues a failed
                // transport. Thus this cannot skip an unwritten publication.
                self.generation
                    .written
                    .store(self.sequence, Ordering::Release);
            }
            Err(error) => {
                let _ = self.generation.failure.set(error);
            }
        }
        if let Some(changed) = self.generation.changed.get() {
            changed.notify_waiters();
        }
    }

    pub async fn drain_through(&self, deadline: Instant) -> Result<(), MqttClientError> {
        loop {
            if let Some(result) = self.result() {
                return result;
            }
            let changed = self
                .generation
                .changed
                .get_or_init(|| Box::new(Notify::new()))
                .notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if let Some(result) = self.result() {
                return result;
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

/// A QoS 0 publisher with two reusable admission receipts.
///
/// Sequential publishers normally reuse these slots without allocating another
/// receipt. A slot is reused only after every operation, worker and pre-admission
/// drain handle has released it. If both remain referenced, submission uses an
/// independent receipt; this cache does not limit outstanding operations or add
/// another backpressure queue. Command-queue capacity remains the hard bound.
///
/// Success still means engine admission, not broker delivery. Dropping an
/// operation or timing out its wait does not cancel a queued publication.
/// Commands with nonzero QoS are rejected by the worker without publication.
pub struct Qos0Publisher {
    sender: mpsc::Sender<TokioClientCommand>,
    slots: [Arc<Receipt>; 2],
}

impl Qos0Publisher {
    /// Submit without yielding; full/closed queues return the owned command.
    pub fn try_publish(
        &mut self,
        command: PublishCommand,
        deadline: Instant,
    ) -> Result<PublishOperation, mpsc::error::TrySendError<PublishCommand>> {
        let permit = match self.sender.try_reserve() {
            Ok(permit) => permit,
            Err(mpsc::error::TrySendError::Full(())) => {
                return Err(mpsc::error::TrySendError::Full(command))
            }
            Err(mpsc::error::TrySendError::Closed(())) => {
                return Err(mpsc::error::TrySendError::Closed(command))
            }
        };
        Ok(Qos0PublishPermit {
            permit: TrackedPublishPermit {
                permit,
                sender: &self.sender,
            },
            slots: &mut self.slots,
        }
        .send(command, deadline))
    }

    /// Reserve queue capacity without submitting or acquiring a receipt.
    pub async fn reserve(&mut self) -> Result<Qos0PublishPermit<'_>, MqttClientError> {
        let permit = self
            .sender
            .reserve()
            .await
            .map_err(|_| MqttClientError::ChannelClosed {
                channel: "tracked command queue".into(),
            })?;
        Ok(Qos0PublishPermit {
            permit: TrackedPublishPermit {
                permit,
                sender: &self.sender,
            },
            slots: &mut self.slots,
        })
    }
}

/// Reserved capacity for one QoS 0 publication. Drop releases capacity.
#[must_use = "Send a publication or drop the permit to release capacity"]
pub struct Qos0PublishPermit<'a> {
    permit: TrackedPublishPermit<'a>,
    slots: &'a mut [Arc<Receipt>; 2],
}

impl Qos0PublishPermit<'_> {
    /// Transfer ownership and return its operation without an intervening await.
    pub fn send(self, command: PublishCommand, deadline: Instant) -> PublishOperation {
        let receipt = self
            .slots
            .iter_mut()
            .find_map(|slot| {
                let receipt = Arc::get_mut(slot)?;
                receipt.reset_qos0(deadline);
                Some(slot.clone())
            })
            .unwrap_or_else(|| Arc::new(Receipt::new_qos0(deadline)));
        self.permit.send_receipt(command, receipt)
    }
}

impl TokioAsyncMqttClient {
    /// Create an independent reusable QoS 0 publisher for this client's queue.
    /// Prefer one handle per sequential producer; callers can retain operations
    /// and drain fences independently of the publisher's lifetime.
    pub fn qos0_publisher(&self) -> Qos0Publisher {
        Qos0Publisher {
            sender: self.command_tx.clone(),
            slots: std::array::from_fn(|_| Arc::new(Receipt::new_qos0(Instant::now()))),
        }
    }
}
