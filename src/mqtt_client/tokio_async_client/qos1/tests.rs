// SPDX-License-Identifier: Apache-2.0
use super::*;
use std::time::Duration;

fn command() -> PublishCommand {
    PublishCommand::simple("qos1", b"payload".to_vec(), 1, false)
}

fn publisher(window: usize, queue: usize) -> (Qos1Publisher, mpsc::Receiver<TokioClientCommand>) {
    let (tx, rx) = mpsc::channel(queue);
    (
        Qos1Publisher::new(
            tx,
            Qos1PublisherConfig {
                max_pending_messages: window,
                max_pending_bytes: admission::command_bytes(&command()).unwrap() * window,
            },
        )
        .unwrap(),
        rx,
    )
}

async fn token(rx: &mut mpsc::Receiver<TokioClientCommand>) -> AckToken {
    match rx.recv().await.unwrap() {
        TokioClientCommand::PublishQos1(request) => request.token,
        _ => panic!("expected QoS 1 command"),
    }
}

fn deadline() -> Instant {
    Instant::now() + Duration::from_secs(1)
}

#[tokio::test]
async fn waiting_for_ack_credit_leaves_the_control_queue_available() {
    let bytes = admission::command_bytes(&command()).unwrap();
    for (messages, byte_limit) in [(1, bytes * 2), (2, bytes)] {
        let (control, mut rx) = mpsc::channel(1);
        let mut publisher = Qos1Publisher::new(
            control.clone(),
            Qos1PublisherConfig {
                max_pending_messages: messages,
                max_pending_bytes: byte_limit,
            },
        )
        .unwrap();
        publisher.try_publish(command()).unwrap();
        let outstanding = token(&mut rx).await;
        let next = command();
        let permit = {
            let reservation = publisher.reserve(&next);
            tokio::pin!(reservation);
            assert!(futures::poll!(&mut reservation).is_pending());

            for control_command in [
                TokioClientCommand::Connect,
                TokioClientCommand::Disconnect {
                    reason_code: 0,
                    properties: vec![],
                    response_tx: None,
                },
                TokioClientCommand::Shutdown,
            ] {
                let kind = std::mem::discriminant(&control_command);
                control.try_send(control_command).unwrap();
                assert_eq!(std::mem::discriminant(&rx.try_recv().unwrap()), kind);
                assert!(futures::poll!(&mut reservation).is_pending());
            }

            outstanding.complete(Ok(()));
            reservation.await.unwrap()
        };
        assert_eq!(control.capacity(), 0, "a ready permit owns the queue slot");
        assert_eq!(permit.send(next).unwrap(), 2);
        token(&mut rx).await.complete(Ok(()));
    }
}

#[tokio::test(start_paused = true)]
async fn reservations_wake_on_failure_or_closure_at_either_capacity_wait() {
    for wait_for_queue in [false, true] {
        for close in [false, true] {
            let (mut publisher, mut rx) = publisher(if wait_for_queue { 2 } else { 1 }, 1);
            publisher.try_publish(command()).unwrap();
            let outstanding = token(&mut rx).await;
            if wait_for_queue {
                publisher
                    .sender
                    .try_send(TokioClientCommand::Connect)
                    .unwrap();
            }
            let next = command();
            let reservation = publisher.reserve(&next);
            tokio::pin!(reservation);
            assert!(futures::poll!(&mut reservation).is_pending());
            if close {
                rx.close();
            } else {
                outstanding.complete(Err(MqttClientError::SessionExpired));
            }
            let result = tokio::time::timeout_at(deadline(), reservation)
                .await
                .unwrap();
            if close {
                assert!(matches!(result, Err(MqttClientError::ChannelClosed { .. })));
            } else {
                assert!(matches!(result, Err(MqttClientError::SessionExpired)));
            }
        }
    }
}

#[tokio::test(start_paused = true)]
async fn bounded_ack_prefix_handles_holes_and_ring_reuse() {
    let (mut publisher, mut rx) = publisher(2, 2);
    for pair in 0..10 {
        let first = publisher.try_publish(command()).unwrap();
        let second = publisher.try_publish(command()).unwrap();
        assert_eq!((first, second), (pair * 2 + 1, pair * 2 + 2));
        let a = token(&mut rx).await;
        let b = token(&mut rx).await;
        b.complete(Ok(()));
        assert!(matches!(
            publisher.try_publish(command()),
            Err(Qos1SubmitError::Full(_))
        ));
        let drain = publisher.drain_acked(second, deadline());
        tokio::pin!(drain);
        assert!(futures::poll!(&mut drain).is_pending());
        a.complete(Ok(()));
        drain.await.unwrap();
    }
    assert_eq!(publisher.progress.bytes.load(Ordering::Acquire), 0);
    assert!(publisher.status().failure().is_none());
}

#[tokio::test(start_paused = true)]
async fn reservation_cancellation_and_drain_timeout_do_not_cancel_submissions() {
    let (mut publisher, mut rx) = publisher(1, 2);
    let sequence = publisher.try_publish(command()).unwrap();
    let outstanding = token(&mut rx).await;
    let next = command();
    {
        let reservation = publisher.reserve(&next);
        tokio::pin!(reservation);
        assert!(futures::poll!(&mut reservation).is_pending());
    }
    assert_eq!(publisher.last_sequence(), sequence);
    assert!(rx.try_recv().is_err());
    assert!(publisher.drain_acked(sequence, deadline()).await.is_err());
    assert!(publisher.status().failure().is_none());
    outstanding.complete(Ok(()));
    publisher.drain_acked(sequence, deadline()).await.unwrap();
    drop(publisher.reserve(&next).await.unwrap());
    assert_eq!(publisher.last_sequence(), sequence);
    let next_sequence = publisher.reserve(&next).await.unwrap().send(next).unwrap();
    assert_eq!(next_sequence, sequence + 1);
    token(&mut rx).await.complete(Ok(()));
    publisher
        .drain_acked(next_sequence, deadline())
        .await
        .unwrap();
}

#[tokio::test]
async fn failed_publication_poison_is_visible_to_idle_observers_and_keeps_old_prefix() {
    let (mut publisher, mut rx) = publisher(2, 2);
    let first = publisher.try_publish(command()).unwrap();
    token(&mut rx).await.complete(Ok(()));
    let status = publisher.status();
    let failure = status.failed();
    tokio::pin!(failure);
    assert!(futures::poll!(&mut failure).is_pending());
    let second = publisher.try_publish(command()).unwrap();
    let retained = token(&mut rx).await;
    retained.complete(Err(MqttClientError::SessionExpired));
    let error = failure.await;
    assert_eq!(error.sequence, second);
    assert!(matches!(error.error, MqttClientError::SessionExpired));
    publisher.drain_acked(first, deadline()).await.unwrap();
    assert!(matches!(
        publisher.drain_acked(second, deadline()).await,
        Err(MqttClientError::SessionExpired)
    ));
    assert!(matches!(
        publisher.try_publish(command()),
        Err(Qos1SubmitError::Rejected {
            error: MqttClientError::SessionExpired,
            ..
        })
    ));
}

#[tokio::test]
async fn queue_full_and_closed_return_ownership_and_dropped_work_fails_drain() {
    let (mut publisher, mut rx) = publisher(2, 1);
    publisher.try_publish(command()).unwrap();
    let next = command();
    let ptr = next.payload.as_ptr();
    let next = match publisher.try_publish(next) {
        Err(Qos1SubmitError::Full(command)) => command,
        other => panic!("unexpected: {other:?}"),
    };
    assert_eq!(next.payload.as_ptr(), ptr);
    drop(token(&mut rx).await);
    assert!(publisher.drain_acked(1, deadline()).await.is_err());
    assert_eq!(publisher.status().failed().await.sequence, 1);

    let (mut publisher, mut rx) = self::publisher(1, 1);
    let permit = publisher.reserve(&next).await.unwrap();
    rx.close();
    assert!(matches!(
        permit.send(next),
        Err(Qos1SubmitError::Rejected { .. })
    ));
    assert_eq!(publisher.last_sequence(), 0);

    let (mut publisher, rx) = self::publisher(1, 1);
    publisher.try_publish(command()).unwrap();
    let status = publisher.status();
    drop(rx);
    assert_eq!(status.failed().await.sequence, 1);
}

#[tokio::test]
async fn limits_and_reserved_command_replacement_cannot_bypass_accounting() {
    let (mut publisher, mut rx) = publisher(4, 4);
    let mut invalid_command = command();
    invalid_command.qos = 0;
    assert!(matches!(
        publisher.try_publish(invalid_command),
        Err(Qos1SubmitError::Rejected { .. })
    ));
    let small = command();
    let permit = publisher.reserve(&small).await.unwrap();
    let mut large = command();
    large.topic_name.push_str("larger");
    assert!(matches!(
        permit.send(large),
        Err(Qos1SubmitError::Rejected { .. })
    ));
    assert_eq!(publisher.last_sequence(), 0);
    assert!(rx.try_recv().is_err());
    assert!(publisher.drain_acked(1, deadline()).await.is_err());
    publisher.submitted = u64::MAX;
    assert!(matches!(
        publisher.try_publish(command()),
        Err(Qos1SubmitError::Rejected { .. })
    ));
    for window in [0, 65536] {
        assert!(Qos1Publisher::new(
            mpsc::channel(1).0,
            Qos1PublisherConfig {
                max_pending_messages: window,
                max_pending_bytes: 1,
            }
        )
        .is_err());
    }
}

#[tokio::test]
async fn byte_credit_and_publisher_lifetime_are_independent_of_command_queue() {
    let size = admission::command_bytes(&command()).unwrap();
    let (tx, mut rx) = mpsc::channel(4);
    let mut publisher = Qos1Publisher::new(
        tx,
        Qos1PublisherConfig {
            max_pending_messages: 4,
            max_pending_bytes: size,
        },
    )
    .unwrap();
    publisher.try_publish(command()).unwrap();
    let first = token(&mut rx).await;
    assert!(matches!(
        publisher.try_publish(command()),
        Err(Qos1SubmitError::Full(_))
    ));
    let next = command();
    let permit = {
        let reserve = publisher.reserve(&next);
        tokio::pin!(reserve);
        assert!(futures::poll!(&mut reserve).is_pending());
        first.complete(Ok(()));
        reserve.await.unwrap()
    };
    permit.send(next).unwrap();
    let second = token(&mut rx).await;
    drop(second);
    // The returned token remains responsible even after the producer is gone.
    let (mut publisher, mut rx) = self::publisher(1, 1);
    let status = publisher.status();
    publisher.try_publish(command()).unwrap();
    let outstanding = token(&mut rx).await;
    drop(publisher);
    outstanding.complete(Ok(()));
    assert!(status.failure().is_none());
    assert_eq!(status.0.acked.load(Ordering::Acquire), 1);
}
