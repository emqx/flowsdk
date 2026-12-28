// SPDX-License-Identifier: Apache-2.0

use flowsdk::{
    mqtt_client::{MqttClientOptions, PortableMqttEngine, SharedMqttEngine},
    mqtt_serde::{
        control_packet::MqttPacket,
        mqttv5::{common::properties::Property, connackv5::MqttConnAck},
    },
    time::Timestamp,
};
use std::sync::Arc;

const NOW: Timestamp = Timestamp::ZERO;

#[test]
fn shared_and_owned_options_produce_identical_connect_packets() {
    for version in [3, 4, 5] {
        let options = || MqttClientOptions {
            mqtt_version: version,
            username: Some("user".into()),
            password: Some(b"password".to_vec()),
            keep_alive: 30,
            ..Default::default()
        };
        let mut owned = PortableMqttEngine::try_new_at(options().client_id("client"), NOW).unwrap();
        let mut shared: SharedMqttEngine<Timestamp> =
            PortableMqttEngine::try_new_shared_at(Arc::new(options()), "client", NOW).unwrap();
        assert!(size_of_val(&shared) < size_of_val(&owned));
        owned.connect_at(NOW).unwrap();
        shared.connect_at(NOW).unwrap();
        assert_eq!(
            owned.take_outgoing_at(NOW).unwrap(),
            shared.take_outgoing_at(NOW).unwrap()
        );
    }
}

#[test]
fn assigned_ids_and_reconnect_policy_stay_local() {
    let template = Arc::new(MqttClientOptions::builder().client_id("template").build());
    let mut first = PortableMqttEngine::try_new_shared_at(template.clone(), "", NOW).unwrap();
    let second = PortableMqttEngine::try_new_shared_at(template.clone(), "second", NOW).unwrap();
    first.connect_at(NOW).unwrap();
    first.take_outgoing_at(NOW).unwrap();
    let ack = MqttPacket::ConnAck5(MqttConnAck::new(
        false,
        0,
        Some(vec![Property::AssignedClientIdentifier("assigned".into())]),
    ));
    first
        .handle_incoming_at(&ack.to_bytes().unwrap(), NOW)
        .unwrap();
    assert!(first.is_connected());
    first.set_reconnect(true);
    first.handle_connection_lost_at(NOW).unwrap();
    assert!(first.next_tick_at().is_some());
    first.connect_at(NOW).unwrap();
    assert!(first.take_outgoing_at(NOW).unwrap().ends_with(b"assigned"));
    assert_eq!(first.options().client_id, "assigned");
    assert_eq!(second.options().client_id, "second");
    assert!(!second.options().reconnect);
    assert_eq!(template.client_id, "template");
    assert!(std::ptr::eq(
        first.options().template(),
        second.options().template()
    ));
}

#[test]
fn shared_options_validate_limits_and_clock_before_construction() {
    let invalid = MqttClientOptions::builder().parser_buffer_size(0).build();
    assert!(PortableMqttEngine::try_new_shared_at(Arc::new(invalid), "id", NOW).is_err());
    let late = Timestamp::from_nanos(u64::MAX);
    assert!(PortableMqttEngine::try_new_shared_at(Arc::default(), "id", late).is_err());
}

#[cfg(feature = "durable-session")]
#[test]
fn checkpoint_identity_uses_the_individual_client_id() {
    let template = Arc::new(MqttClientOptions::builder().clean_start(false).build());
    let client = |id| PortableMqttEngine::try_new_shared_at(template.clone(), id, NOW).unwrap();
    let saved = client("a").snapshot_session().unwrap();
    assert_eq!(saved.client_id(), "a");
    assert!(client("b").restore_session_state(saved.clone()).is_err());
    client("a").restore_session_state(saved).unwrap();
}
