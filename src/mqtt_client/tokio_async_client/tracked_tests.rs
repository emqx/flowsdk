// SPDX-License-Identifier: Apache-2.0

use super::*;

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
