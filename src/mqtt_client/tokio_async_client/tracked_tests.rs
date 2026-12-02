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
