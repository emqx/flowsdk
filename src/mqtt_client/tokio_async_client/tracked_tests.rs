// SPDX-License-Identifier: Apache-2.0

use super::*;
use std::future::Future;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::{Context, Poll, Wake, Waker};

struct Fixture {
    client: TokioAsyncMqttClient,
    commands: mpsc::Receiver<TokioClientCommand>,
}

impl Fixture {
    fn new() -> Self {
        let (command_tx, commands) = mpsc::channel(1);
        Self {
            client: TokioAsyncMqttClient {
                command_tx,
                admission_tx: mpsc::channel(1).0,
                admission_budget: None,
                _config: TokioAsyncClientConfig::builder()
                    .command_queue_size(1)
                    .build(),
                worker: tokio::spawn(std::future::pending()),
            },
            commands,
        }
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.client.worker.abort();
    }
}

fn command() -> PublishCommand {
    let mut command = PublishCommand::simple("sensors/temperature", b"22.5".to_vec(), 0, false);
    command.properties = vec![Property::UserProperty("site".into(), "factory".into())];
    command
}

fn admit_cached(fixture: &mut Fixture, generation: &Arc<WriteProgress>, sequence: u64) {
    let TokioClientCommand::PublishTracked(mut request) = fixture.commands.try_recv().unwrap()
    else {
        panic!("expected tracked command");
    };
    assert!(request.receipt.pooled_qos0);
    assert_eq!(request.take_command().qos, 0);
    request.receipt.generation.set(generation.clone()).unwrap();
    request.receipt.set_qos0_sequence(sequence);
    request.receipt.complete(Ok(PublishResult {
        packet_id: None,
        reason_code: None,
        properties: None,
        qos: 0,
    }));
}

#[tokio::test]
async fn qos0_cache_reuses_receipts_without_retargeting_operations_or_old_fences() {
    let mut fixture = Fixture::new();
    let mut publisher = fixture.client.qos0_publisher();
    let deadline = Deadline::now() + Duration::from_secs(5);
    let generation = Arc::default();
    let mut first = publisher.try_publish(command(), deadline).unwrap();
    let address = Arc::as_ptr(&first.receipt);
    admit_cached(&mut fixture, &generation, 1);
    first.wait().await.unwrap();
    let first_drain = first.drain_receipt();
    let second = publisher.try_publish(command(), deadline).unwrap();
    assert_ne!(Arc::as_ptr(&second.receipt), address);
    admit_cached(&mut fixture, &generation, 2);
    // Both cached operations are retained: the third must spill, not overwrite.
    let third = publisher.try_publish(command(), deadline).unwrap();
    assert_ne!(Arc::as_ptr(&third.receipt), address);
    assert_ne!(Arc::as_ptr(&third.receipt), Arc::as_ptr(&second.receipt));
    admit_cached(&mut fixture, &generation, 3);
    drop(first);
    let mut fourth = publisher.try_publish(command(), deadline).unwrap();
    assert_eq!(Arc::as_ptr(&fourth.receipt), address);
    assert!(fourth.receipt.completion.get().is_none());
    admit_cached(&mut fixture, &generation, 4);
    fourth.wait().await.unwrap();
    let fourth_drain = fourth.drain_receipt();
    Qos0Fence {
        generation: generation.clone(),
        sequence: 1,
    }
    .finish(Ok(()));
    assert!(first_drain.is_written());
    assert!(!fourth_drain.is_written());
    Qos0Fence {
        generation,
        sequence: 2,
    }
    .finish(Err(MqttClientError::NotConnected));
    first_drain.drain_through(deadline).await.unwrap();
    assert!(fourth_drain.drain_through(deadline).await.is_err());
    assert_eq!(second.receipt.qos0_sequence.load(Ordering::Acquire), 2);
    assert_eq!(third.receipt.qos0_sequence.load(Ordering::Acquire), 3);
}

#[tokio::test]
async fn qos0_early_drain_follows_admission_and_keeps_its_slot_alive() {
    let mut fixture = Fixture::new();
    let mut publisher = fixture.client.qos0_publisher();
    let deadline = Deadline::now() + Duration::from_secs(5);
    let operation = publisher.try_publish(command(), deadline).unwrap();
    let address = Arc::as_ptr(&operation.receipt);
    let early = operation.drain_receipt();
    drop(operation);
    let mut waiting = Box::pin(early.drain_through(deadline));
    assert!(futures::poll!(waiting.as_mut()).is_pending());
    let generation = Arc::default();
    admit_cached(&mut fixture, &generation, 1);
    assert!(futures::poll!(waiting.as_mut()).is_pending());
    let second = publisher.try_publish(command(), deadline).unwrap();
    assert_ne!(Arc::as_ptr(&second.receipt), address);
    Qos0Fence {
        generation,
        sequence: 1,
    }
    .finish(Ok(()));
    waiting.await.unwrap();
    drop(early);
    drop(fixture.commands.try_recv().unwrap());
    let third = publisher.try_publish(command(), deadline).unwrap();
    assert_eq!(Arc::as_ptr(&third.receipt), address);
}

#[tokio::test]
async fn qos0_reservation_preserves_ownership_cancellation_and_queue_closure() {
    let mut fixture = Fixture::new();
    let mut publisher = fixture.client.qos0_publisher();
    let deadline = Deadline::now() + Duration::from_secs(5);
    let _first = publisher.try_publish(command(), deadline).unwrap();
    let original = command();
    let addresses = buffers(&original);
    let Err(mpsc::error::TrySendError::Full(recovered)) = publisher.try_publish(original, deadline)
    else {
        panic!("queue is full");
    };
    assert_eq!(buffers(&recovered), addresses);
    {
        let mut waiting = Box::pin(publisher.reserve());
        assert!(futures::poll!(waiting.as_mut()).is_pending());
    }
    drop(fixture.commands.try_recv().unwrap());
    drop(publisher.reserve().await.unwrap());
    let permit = publisher.reserve().await.unwrap();
    fixture.commands.close();
    let mut operation = permit.send(recovered, deadline);
    let drain = operation.drain_receipt();
    assert!(operation.wait().await.is_err());
    assert!(drain.drain_through(deadline).await.is_err());
    assert!(fixture.commands.recv().await.is_none());
    assert!(matches!(
        publisher.try_publish(command(), deadline),
        Err(mpsc::error::TrySendError::Closed(_))
    ));
}

fn buffers(command: &PublishCommand) -> [usize; 4] {
    let Property::UserProperty(key, value) = &command.properties[0] else {
        panic!("expected user property");
    };
    [
        command.topic_name.as_ptr() as usize,
        command.payload.as_ptr() as usize,
        key.as_ptr() as usize,
        value.as_ptr() as usize,
    ]
}

#[tokio::test]
async fn full_queue_returns_original_buffers_for_retry() {
    let mut fixture = Fixture::new();
    let deadline = Deadline::now() + Duration::from_secs(5);
    let _first = fixture
        .client
        .try_publish_tracked(command(), deadline)
        .unwrap();
    let original = command();
    let addresses = buffers(&original);
    let error = fixture
        .client
        .try_publish_tracked_recover(original, deadline)
        .err()
        .unwrap();
    let mpsc::error::TrySendError::Full(recovered) = error else {
        panic!("queue must be full");
    };
    assert_eq!(buffers(&recovered), addresses);

    drop(fixture.commands.try_recv().unwrap());
    let _operation = fixture
        .client
        .try_publish_tracked_recover(recovered, deadline)
        .unwrap();
    let TokioClientCommand::PublishTracked(request) = fixture.commands.try_recv().unwrap() else {
        panic!("expected tracked publish");
    };
    assert_eq!(buffers(request.command.as_ref().unwrap()), addresses);
    assert!(matches!(
        fixture.commands.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));
}

#[tokio::test]
async fn closed_queue_returns_original_command_and_legacy_errors_stay_compatible() {
    let mut fixture = Fixture::new();
    let deadline = Deadline::now() + Duration::from_secs(5);
    let _first = fixture
        .client
        .try_publish_tracked(command(), deadline)
        .unwrap();
    assert!(matches!(
        fixture.client.try_publish_tracked(command(), deadline),
        Err(MqttClientError::BufferFull { capacity: 1, .. })
    ));
    fixture.commands.close();
    let original = command();
    let addresses = buffers(&original);
    let error = fixture
        .client
        .try_publish_tracked_recover(original, deadline)
        .err()
        .unwrap();
    let mpsc::error::TrySendError::Closed(recovered) = error else {
        panic!("queue must be closed");
    };
    assert_eq!(buffers(&recovered), addresses);
    assert!(matches!(
        fixture.client.try_publish_tracked(command(), deadline),
        Err(MqttClientError::ChannelClosed { .. })
    ));
}

#[tokio::test]
async fn reservation_waits_for_capacity_and_send_is_the_submission_boundary() {
    let mut fixture = Fixture::new();
    let deadline = Deadline::now() + Duration::from_secs(5);
    let _first = fixture
        .client
        .try_publish_tracked(command(), deadline)
        .unwrap();
    let mut reservation = Box::pin(fixture.client.reserve_publish_tracked());
    assert!(futures::poll!(reservation.as_mut()).is_pending());
    drop(fixture.commands.try_recv().unwrap());
    let permit = reservation.await.unwrap();
    assert!(matches!(
        fixture.commands.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));
    assert!(matches!(
        fixture.client.try_publish_tracked(command(), deadline),
        Err(MqttClientError::BufferFull { .. })
    ));

    let original = command();
    let addresses = buffers(&original);
    let mut operation = permit.send(original, deadline);
    let TokioClientCommand::PublishTracked(request) = fixture.commands.try_recv().unwrap() else {
        panic!("expected tracked publish");
    };
    assert_eq!(buffers(request.command.as_ref().unwrap()), addresses);
    drop(request);
    assert!(matches!(
        operation.wait().await.unwrap_err().error,
        MqttClientError::OperationCancelled { .. }
    ));
}

#[tokio::test]
async fn cancelling_reservation_and_dropping_permit_release_capacity() {
    let mut fixture = Fixture::new();
    let deadline = Deadline::now() + Duration::from_secs(5);
    let _first = fixture
        .client
        .try_publish_tracked(command(), deadline)
        .unwrap();
    {
        let mut cancelled = Box::pin(fixture.client.reserve_publish_tracked());
        assert!(futures::poll!(cancelled.as_mut()).is_pending());
    }
    drop(fixture.commands.try_recv().unwrap());
    let permit = tokio::time::timeout_at(deadline, fixture.client.reserve_publish_tracked())
        .await
        .unwrap()
        .unwrap();
    drop(permit);
    let permit = tokio::time::timeout_at(deadline, fixture.client.reserve_publish_tracked())
        .await
        .unwrap()
        .unwrap();
    drop(permit);
    assert!(matches!(
        fixture.commands.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));
    assert!(fixture
        .client
        .try_publish_tracked(command(), deadline)
        .is_ok());
}

#[tokio::test]
async fn queue_closure_wakes_a_pending_reservation() {
    let mut fixture = Fixture::new();
    let deadline = Deadline::now() + Duration::from_secs(5);
    let _first = fixture
        .client
        .try_publish_tracked(command(), deadline)
        .unwrap();
    let mut reservation = Box::pin(fixture.client.reserve_publish_tracked());
    assert!(futures::poll!(reservation.as_mut()).is_pending());
    fixture.commands.close();
    assert!(matches!(
        reservation.await,
        Err(MqttClientError::ChannelClosed { .. })
    ));
    assert!(matches!(
        fixture.client.reserve_publish_tracked().await,
        Err(MqttClientError::ChannelClosed { .. })
    ));
}

#[tokio::test]
async fn reserved_submission_observes_receiver_shutdown() {
    for dropped_receiver in [false, true] {
        let mut fixture = Fixture::new();
        let deadline = Deadline::now() + Duration::from_secs(5);
        let permit = fixture.client.reserve_publish_tracked().await.unwrap();
        if dropped_receiver {
            let receiver = std::mem::replace(&mut fixture.commands, mpsc::channel(1).1);
            drop(receiver);
        } else {
            fixture.commands.close();
        }
        let mut operation = permit.send(command(), deadline);
        if !dropped_receiver {
            // Closure was already visible at send, so no command is queued.
            assert!(fixture.commands.recv().await.is_none());
        }
        let drain = operation.drain_receipt();
        assert!(matches!(
            operation.wait().await.unwrap_err().error,
            MqttClientError::OperationCancelled { .. }
        ));
        assert!(matches!(
            drain.drain_through(deadline).await,
            Err(MqttClientError::OperationCancelled { .. })
        ));
    }
}

#[tokio::test]
async fn reserved_send_racing_receiver_drop_does_not_strand_receipts() {
    for _ in 0..64 {
        let mut fixture = Fixture::new();
        let permit = fixture.client.reserve_publish_tracked().await.unwrap();
        let receiver = std::mem::replace(&mut fixture.commands, mpsc::channel(1).1);
        let start = Arc::new(std::sync::Barrier::new(2));
        let other_start = start.clone();
        let teardown = std::thread::spawn(move || {
            other_start.wait();
            drop(receiver);
        });
        start.wait();
        let deadline = Deadline::now() + Duration::from_secs(10);
        let mut operation = permit.send(command(), deadline);
        teardown.join().unwrap();
        let drain = operation.drain_receipt();
        tokio::time::timeout(Duration::from_secs(1), async {
            assert!(matches!(
                operation.wait().await.unwrap_err().error,
                MqttClientError::OperationCancelled { .. }
            ));
            assert!(matches!(
                drain.drain_through(deadline).await,
                Err(MqttClientError::OperationCancelled { .. })
            ));
        })
        .await
        .expect("worker teardown must fail both receipt milestones promptly");
    }
}

#[derive(Default)]
struct WakeCount(AtomicUsize);

impl Wake for WakeCount {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

impl WakeCount {
    fn count(&self) -> usize {
        self.0.load(Ordering::SeqCst)
    }
}

#[tokio::test(start_paused = true)]
async fn confirmation_and_write_progress_only_wake_their_own_waiters() {
    for confirmation_first in [false, true] {
        let deadline = Deadline::now() + Duration::from_secs(10);
        let receipt = Arc::new(Receipt::new(deadline));
        let mut operation = PublishOperation::new(receipt.clone());
        let drain = operation.drain_receipt();
        let other_drain = drain.clone();
        let mut confirmation = Box::pin(operation.wait());
        let mut writing = Box::pin(drain.drain_through(deadline));
        let mut other_writing = Box::pin(other_drain.drain_through(deadline));
        let confirms = Arc::new(WakeCount::default());
        let writes = Arc::new(WakeCount::default());
        let other_writes = Arc::new(WakeCount::default());
        let confirm_waker = Waker::from(confirms.clone());
        let write_waker = Waker::from(writes.clone());
        let other_write_waker = Waker::from(other_writes.clone());
        let mut confirm_cx = Context::from_waker(&confirm_waker);
        let mut write_cx = Context::from_waker(&write_waker);
        let mut other_write_cx = Context::from_waker(&other_write_waker);
        assert!(confirmation.as_mut().poll(&mut confirm_cx).is_pending());
        assert!(writing.as_mut().poll(&mut write_cx).is_pending());
        assert!(other_writing
            .as_mut()
            .poll(&mut other_write_cx)
            .is_pending());
        assert_eq!(
            (confirms.count(), writes.count(), other_writes.count()),
            (0, 0, 0)
        );

        let complete = || {
            receipt.complete(Ok(PublishResult {
                packet_id: Some(1),
                reason_code: Some(0),
                properties: None,
                qos: 1,
            }))
        };
        if confirmation_first {
            complete();
            assert_eq!(
                (confirms.count(), writes.count(), other_writes.count()),
                (1, 0, 0)
            );
            receipt.written(Ok(()));
        } else {
            receipt.written(Ok(()));
            assert_eq!(
                (confirms.count(), writes.count(), other_writes.count()),
                (0, 1, 1)
            );
            complete();
        }
        assert_eq!(
            (confirms.count(), writes.count(), other_writes.count()),
            (1, 1, 1)
        );
        assert!(matches!(
            confirmation.as_mut().poll(&mut confirm_cx),
            Poll::Ready(Ok(_))
        ));
        assert!(matches!(
            writing.as_mut().poll(&mut write_cx),
            Poll::Ready(Ok(()))
        ));
        assert!(matches!(
            other_writing.as_mut().poll(&mut other_write_cx),
            Poll::Ready(Ok(()))
        ));
    }
}

#[tokio::test(start_paused = true)]
async fn terminal_failure_wakes_both_milestones_and_preserves_completed_ones() {
    for completed in [None, Some("confirmation"), Some("write")] {
        let deadline = Deadline::now() + Duration::from_secs(10);
        let receipt = Arc::new(Receipt::new(deadline));
        let mut operation = PublishOperation::new(receipt.clone());
        let drain = operation.drain_receipt();
        if completed == Some("confirmation") {
            receipt.complete(Ok(PublishResult {
                packet_id: None,
                reason_code: None,
                properties: None,
                qos: 0,
            }));
        } else if completed == Some("write") {
            receipt.written(Ok(()));
        }
        let confirms = Arc::new(WakeCount::default());
        let writes = Arc::new(WakeCount::default());
        let confirm_waker = Waker::from(confirms.clone());
        let write_waker = Waker::from(writes.clone());
        let mut confirm_cx = Context::from_waker(&confirm_waker);
        let mut write_cx = Context::from_waker(&write_waker);
        let mut confirmation = Box::pin(operation.wait());
        let mut writing = Box::pin(drain.drain_through(deadline));
        assert_eq!(
            confirmation.as_mut().poll(&mut confirm_cx).is_ready(),
            completed == Some("confirmation")
        );
        assert_eq!(
            writing.as_mut().poll(&mut write_cx).is_ready(),
            completed == Some("write")
        );
        receipt.fail(MqttClientError::NotConnected);
        assert_eq!(
            confirms.count(),
            usize::from(completed != Some("confirmation"))
        );
        assert_eq!(writes.count(), usize::from(completed != Some("write")));
        // Recreate waits after cancelling the old futures, including those
        // already polled to completion. The first terminal result stays intact.
        drop(confirmation);
        drop(writing);
        assert_eq!(
            operation.wait().await.is_ok(),
            completed == Some("confirmation")
        );
        assert_eq!(
            drain.drain_through(deadline).await.is_ok(),
            completed == Some("write")
        );
    }
}
