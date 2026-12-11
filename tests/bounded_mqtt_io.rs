// SPDX-License-Identifier: Apache-2.0
use flowsdk::mqtt_client::{
    MqttClientError, MqttClientOptions, MqttEvent, PortableNoIoMqttClient, PublishCommand,
};
use flowsdk::time::Timestamp;

const NOW: Timestamp = Timestamp::ZERO;

#[test]
fn transport_reset_discards_partial_input_and_the_unread_output_tail() {
    let options = MqttClientOptions::builder()
        .client_id("bounded-io")
        .max_incoming_buffer_bytes(5)
        .build();
    let mut client = PortableNoIoMqttClient::new_at(options, NOW);
    client.connect_at(NOW).unwrap();
    let prefix = client.take_outgoing_bounded_at(2, NOW).unwrap();
    assert_eq!(
        client.handle_incoming_prefix_at(&[0x20, 3], NOW).unwrap().0,
        2
    );
    assert_eq!(client.incoming_capacity(), 3);

    client.reset_for_new_transport_at(NOW).unwrap();
    assert!(client.take_outgoing_at(NOW).unwrap().is_empty());
    client.connect_at(NOW).unwrap();
    assert_eq!(client.incoming_capacity(), 5);
    assert!(client.take_outgoing_at(NOW).unwrap().starts_with(&prefix));
    let (_, events) = client
        .handle_incoming_prefix_at(&[0x20, 3, 0, 0, 0], NOW)
        .unwrap();
    assert!(events.iter().any(|e| matches!(e, MqttEvent::Connected(_))));
}

#[test]
fn a_full_buffer_waiting_for_a_response_can_resume_without_more_input() {
    let publish = [0x32, 7, 0, 1, b'a', 0, 1, 0, 42];
    let options = MqttClientOptions::builder()
        .max_incoming_buffer_bytes(publish.len())
        .max_outgoing_packet_count(1)
        .build();
    let mut client = PortableNoIoMqttClient::new_at(options, NOW);
    client.connect_at(NOW).unwrap();
    // Leave CONNECT in the single output slot, so the first PUBACK must wait.
    client
        .handle_incoming_prefix_at(&[0x20, 3, 0, 0, 0], NOW)
        .unwrap();
    client.handle_incoming_prefix_at(&publish, NOW).unwrap();
    let mut next = publish;
    next[6] = 2;
    let (used, events) = client.handle_incoming_prefix_at(&next, NOW).unwrap();
    assert_eq!(used, next.len());
    assert!(events.is_empty());
    assert_eq!(client.incoming_capacity(), 0);
    let (used, events) = client.handle_incoming_prefix_at(&next, NOW).unwrap();
    assert_eq!(used, 0);
    assert!(events.is_empty());

    client.take_outgoing_at(NOW).unwrap();
    let (used, events) = client.handle_incoming_prefix_at(&[], NOW).unwrap();
    assert_eq!(used, 0);
    assert!(events.iter().any(|e| matches!(
        e,
        MqttEvent::PublishReceived {
            packet_id: Some(2),
            ..
        }
    )));
    assert_eq!(client.incoming_capacity(), next.len());
}

#[test]
fn whole_input_still_rejects_an_oversized_read_before_processing_any_packet() {
    let options = MqttClientOptions::builder()
        .max_incoming_buffer_bytes(5)
        .build();
    let mut client = PortableNoIoMqttClient::new_at(options, NOW);
    client.connect_at(NOW).unwrap();
    let events = client
        .handle_incoming_at(&[0x20, 3, 0, 0, 0, 0xe0, 0], NOW)
        .unwrap();
    assert!(events.iter().any(|e| matches!(
        e,
        MqttEvent::Error(MqttClientError::BufferFull { capacity: 5, .. })
    )));
    assert!(!events.iter().any(|e| matches!(e, MqttEvent::Connected(_))));
}

#[test]
fn a_packet_that_cannot_fit_is_reported_instead_of_waiting_for_more_capacity() {
    let options = MqttClientOptions::builder()
        .max_incoming_buffer_bytes(4)
        .build();
    let mut client = PortableNoIoMqttClient::new_at(options, NOW);
    client.connect_at(NOW).unwrap();
    let (used, events) = client
        .handle_incoming_prefix_at(&[0x20, 3, 0, 0], NOW)
        .unwrap();
    assert_eq!(used, 4);
    assert!(events.iter().any(|e| matches!(
        e,
        MqttEvent::Error(MqttClientError::BufferFull { capacity: 4, .. })
    )));
    assert_eq!(client.incoming_capacity(), 0);
    assert!(client
        .handle_incoming_prefix_at(&[], NOW)
        .unwrap()
        .1
        .is_empty());
}

#[test]
fn a_coalesced_read_can_be_retried_from_the_accepted_prefix() {
    let options = MqttClientOptions::builder()
        .max_incoming_buffer_bytes(5)
        .build();
    let mut client = PortableNoIoMqttClient::new_at(options, NOW);
    client.connect_at(NOW).unwrap();
    client.take_outgoing_at(NOW).unwrap();

    let input = [0x20, 3, 0, 0, 0, 0xe0, 0]; // CONNACK then DISCONNECT
    let (used, events) = client.handle_incoming_prefix_at(&input, NOW).unwrap();
    assert_eq!(used, 5);
    assert!(matches!(events.as_slice(), [MqttEvent::Connected(_)]));
    let (used, events) = client
        .handle_incoming_prefix_at(&input[used..], NOW)
        .unwrap();
    assert_eq!(used, 2);
    assert!(events
        .iter()
        .any(|e| matches!(e, MqttEvent::DisconnectReceived { reason_code: 0, .. })));
    assert_eq!(client.handle_incoming_prefix_at(&input, NOW).unwrap().0, 0);
}

#[test]
fn connect_bytes_can_be_drained_one_at_a_time_or_with_the_original_api() {
    let options = || MqttClientOptions::builder().client_id("bounded-io").build();
    let mut client = PortableNoIoMqttClient::new_at(options(), NOW);
    client.connect_at(NOW).unwrap();
    let mut reference = PortableNoIoMqttClient::new_at(options(), NOW);
    reference.connect_at(NOW).unwrap();
    let expected = reference.take_outgoing_at(NOW).unwrap();

    assert!(client.take_outgoing_bounded_at(0, NOW).unwrap().is_empty());
    for &byte in &expected[..expected.len() - 1] {
        assert!(client.has_pending_output());
        assert_eq!(client.take_outgoing_bounded_at(1, NOW).unwrap(), [byte]);
    }
    assert_eq!(
        client.take_outgoing_at(NOW).unwrap(),
        expected[expected.len() - 1..]
    );
    assert!(!client.has_pending_output());
}

#[test]
fn short_io_preserves_mqtt3_and_mqtt5_bytes_and_event_order() {
    for version in [4, 5] {
        let mut input = if version == 5 {
            vec![0x20, 3, 0, 0, 0]
        } else {
            vec![0x20, 2, 0, 0]
        };
        for id in 1..=4 {
            // QoS 1 PUBLISH to "a", with the packet identifier as its payload.
            if version == 5 {
                input.extend([0x32, 7, 0, 1, b'a', 0, id, 0, id]);
            } else {
                input.extend([0x32, 6, 0, 1, b'a', 0, id, id]);
            }
        }
        let run = |read_size: usize, write_budget: Option<usize>, queue_publish: bool| {
            let options = MqttClientOptions::builder()
                .client_id("bounded-io")
                .mqtt_version(version)
                .max_event_count(2)
                .max_outgoing_packet_count(1)
                .build();
            let mut client = PortableNoIoMqttClient::new_at(options, NOW);
            let take_bytes = |client: &mut PortableNoIoMqttClient| match write_budget {
                Some(limit) => {
                    let bytes = client.take_outgoing_bounded_at(limit, NOW).unwrap();
                    assert!(bytes.len() <= limit);
                    bytes
                }
                None => client.take_outgoing_at(NOW).unwrap(),
            };
            client.connect_at(NOW).unwrap();
            let mut wire = Vec::new();
            while client.has_pending_output() {
                let bytes = take_bytes(&mut client);
                assert!(!bytes.is_empty());
                wire.extend(bytes);
            }
            assert_eq!(wire.first(), Some(&0x10));
            if queue_publish {
                client
                    .publish_at(PublishCommand::simple("queued", vec![42], 0, false), NOW)
                    .unwrap();
            }
            let mut events = Vec::new();
            for chunk in input.chunks(read_size) {
                if write_budget.is_some() {
                    let (used, batch) = client.handle_incoming_prefix_at(chunk, NOW).unwrap();
                    assert_eq!(used, chunk.len());
                    events.extend(batch);
                } else {
                    events.extend(client.handle_incoming_at(chunk, NOW).unwrap());
                }
            }
            loop {
                events.extend(client.handle_incoming_at(&[], NOW).unwrap());
                let bytes = take_bytes(&mut client);
                events.extend(client.take_events());
                if bytes.is_empty() {
                    break;
                }
                wire.extend(bytes);
            }
            let ids: Vec<_> = events
                .iter()
                .filter_map(|event| match event {
                    MqttEvent::PublishReceived { packet_id, .. } => *packet_id,
                    _ => None,
                })
                .collect();
            assert_eq!(ids, [1, 2, 3, 4]);
            (wire, serde_json::to_value(events).unwrap())
        };
        let expected = run(input.len(), None, false);
        for budget in [1, 3, 9] {
            assert_eq!(run(budget, Some(budget), false), expected);
            // CONNACK can release an application PUBLISH before the next inbound
            // PUBLISH arrives. Compare the APIs with the same arrival schedule.
            assert_eq!(run(budget, Some(budget), true), run(budget, None, true));
        }
    }
}
