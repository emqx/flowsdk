# Rust sans-I/O MQTT client

`NoIoMqttClient` handles MQTT 3.1.1 (protocol selection 3 or 4) and MQTT 5
(selection 5). It owns protocol/session state and performs no socket I/O.
`TlsMqttEngine` adds rustls encryption; `QuicMqttEngine` adds QUIC and stream routing.
All use the shared MQTT engine. Applications can persist and restore its state
across process restarts using `ClientSessionStore` checkpoints with the opt-in
`durable-session` Cargo feature (disabled by default). Ordinary reconnect and
in-memory session resumption do not require it; see the
[durable session example](../examples/durable_session.rs).

To build the protocol core without optional runtimes or transports while retaining
strict packet validation:

```sh
cargo build --no-default-features --features std,strict-protocol-compliance
```

## Driving the engine

1. Establish your transport and call `connect()?`.
2. Feed received bytes to `handle_incoming()` and process **its returned events**.
3. Call `handle_tick(now)` at `next_tick_at()` and process its returned events.
4. Drain `take_outgoing()`. Keep an offset into the returned bytes until every byte
   is written; `WouldBlock` does not transfer ownership back to the engine.
5. Drain `take_events()` after commands/output draining. `handle_incoming()` and
   `handle_tick()` already drain their events; do not discard their return values.

Output draining also progresses buffered protocol responses and queued publications.
If application-event capacity pauses parsing, consume the events and call
`handle_incoming(&[])` to process buffered input without waiting for another read.

For budgeted I/O, call `handle_incoming_prefix_at(bytes, now)` and advance your
read offset by the returned byte count. Process the events returned alongside it.
`incoming_capacity()` reports room for additional input. If capacity reaches
zero while connected, drain pending output and process buffered input with an
empty slice before reading again. A packet that needs more room than the
configured input limit produces a `BufferFull` error and a disconnect.
A zero input limit reports this error even on an empty prefix call.

`take_outgoing_bounded_at(max_bytes, now)` returns at most that many wire bytes.
It can split one packet or combine several. A zero budget leaves output pending.
Keep the returned bytes and a write offset across short writes or `WouldBlock`.
As with `take_outgoing_at`, collect events generated during the drain with
`take_events()`. Both bounded methods accept the caller’s monotonic clock.
Read boundaries can affect when work becomes eligible. For example, when
CONNACK arrives in its own read, a queued PUBLISH can enter the output stream
before an acknowledgement for a later inbound PUBLISH. Both APIs follow the
same scheduling rules.

EOF is a lost connection. Discard the transport's unwritten tail and call
`handle_connection_lost()`. The engine discards old wire bytes, partial input and
connection-scoped aliases, while retaining accepted queued publications and eligible
QoS state. With `reconnect(true)`, it schedules a backoff and emits `ReconnectNeeded`
when the deadline expires. Create a fresh transport, call `reset_for_new_transport()`,
then `connect()?`. Explicit `schedule_reconnect(now)` is idempotent while a retry is
pending. Intentional `disconnect()?` cancels retries; flush its bytes before closing.

A successful CONNACK with Session Present resumes QoS state subject to the new
broker limits. Session Present without locally established session state is rejected
with an error and `Disconnected`; the transport owner must close the connection.
Pending replay survives interrupted CONNECT attempts until CONNACK resolves the
session. Packets incompatible with the new broker limits emit `OperationFailed`
and are removed so compatible replay can continue, including on QUIC streams.
In MQTT 5, without a resumed session, outstanding operations emit
`OperationFailed`; the application decides whether to publish again. In MQTT 3.1.1,
`clean_start(false)` retains and retries unacknowledged QoS 1/2 publications and
PUBREL with their original identifiers even when Session Present is zero. Only the
configured `subscription_topics` are automatically restored. Runtime subscriptions
are not stored as a durable subscription registry.

## Configuration and delivery

Dedicated MQTT 5 CONNECT options are merged with `connect_properties`. Equal
singleton values are deduplicated; conflicts, invalid values and wrong-context
properties return errors. User properties may repeat. `receive_maximum` limits
outgoing QoS publications locally; `incoming_receive_maximum` advertises the receive
limit to the broker. The engine honors negotiated keep-alive, packet-size, QoS,
retain and subscription capabilities. Topic aliases are scoped to the connection;
resumed publications carry their full topic names.

On an active connection, a QoS 2 PUBLISH holds its send quota until PUBCOMP.
After session resumption, pending PUBREL packets are replayed with their original
identifiers ahead of PUBLISH replay and do not consume the new connection's
PUBLISH quota. Transport buffer limits still apply to replay output.
QUIC data-stream input waits for CONNACK on the control stream, so early responses
to 0-RTT operations cannot overtake MQTT session establishment.
Incoming receive quota also resets on each connection, independently of retained
QoS 2 state. A resumed PUBLISH consumes quota; a resumed PUBREL does not.

The following stream routing applies only to `QuicMqttEngine` (QUIC).
Its **default subscription data stream** is a bidirectional QUIC stream opened
automatically on the first call to `subscribe(command)` or `unsubscribe(command)`.
Both methods reuse that stream for later commands; callers do not need to open or
select it themselves. To choose a data stream explicitly, use
`subscribe_on(stream, command)` or `unsubscribe_on(stream, command)`.
SUBACK and UNSUBACK arrive on the stream used for the corresponding command.

The control stream is a separate QUIC stream carrying CONNECT and MQTT keep-alive
traffic. Use `subscribe_on_control(command)` and `unsubscribe_on_control(command)`
to send stateful subscription commands on that stream. These methods are also
QUIC-only. They allocate or validate packet identifiers, track inflight operations
and timeouts, and emit the normal
`Subscribed` and `Unsubscribed` events when matching acknowledgments arrive.
They preserve outgoing-buffer backpressure and reject writes after the control
stream starts closing. `send_packet_on` remains a raw packet API without packet-ID
allocation or inflight tracking.

With `auto_ack(false)`, use `puback(id, reason, properties)`,
`pubrec(id, reason, properties)` and `pubcomp(id, reason, properties)` after accepting
or persisting a message. Wait for `PubRelReceived` before PUBCOMP. Failed ACK commands
leave the receive state available for retry. MQTT 3 acknowledgments require reason
zero and no properties. Incoming QoS 2 duplicates are suppressed until the exchange
completes; this does not make external application side effects transactional.

`OperationTimeouts::default()` disables operation deadlines. Opt in with
`.operation_timeouts(OperationTimeouts::cloud())` for 30-second CONNECT and
10-second publish/SUBSCRIBE/UNSUBSCRIBE deadlines, or supply individual durations.
Deadlines begin when CONNECT is queued or the operation enters outgoing protocol
processing, not when the socket reports a completed write. A timeout emits one
`OperationFailed` event, but an ACK timeout does not cancel the MQTT exchange or
release its packet ID. A late valid acknowledgment can still complete it. MQTT 5
publications are not retransmitted on the same live connection.

A CONNECT deadline ends that connection attempt. Late CONNACK packets cannot
revive it. After local DISCONNECT, refused CONNACK, peer DISCONNECT, or a terminal
protocol error, buffered and later input is ignored until a new CONNECT is queued.
The transport owner must close the old connection and establish a new transport
before reconnecting. Duplicate or unsolicited CONNACK packets and mismatched
SUBACK result counts terminate the connection.

Enhanced authentication accepts AUTH continuation during the initial handshake;
CONNACK completes that handshake. After connection, AUTH replies require an active
client-initiated re-authentication. Every server AUTH must include the negotiated
method, including success. Invalid AUTH state or method closes the connection under
the engine's strict validation policy. Ordinary publications can continue during
valid re-authentication.

Packet-count limits still apply. Optional `max_incoming_packet_size`,
`max_incoming_buffer_bytes`, and `max_outgoing_buffer_bytes` add byte limits;
`parser_buffer_size` is only initial allocation. The examples select 1 MiB incoming
packet/buffer limits and 8 MiB outgoing capacity. Limits should reflect your payloads
and transport. Publish admission reserves space for protocol responses, CONNECT and
the largest outstanding publication, so queued data cannot block session recovery.
The CONNECT reserve is refreshed when the broker assigns a client identifier. An
assigned identifier that makes CONNECT exceed the byte limit produces a configuration
error and closes the MQTT connection.
The publication reserve is released once all tracked operations complete.
Input that cannot be retained within the configured limit terminates
that connection with an error. Applications must also bound their own extracted
wire buffers and event queues.

## Breaking API migration

- `MqttEngine` and `NoIoMqttClient` CONNECT, PING, AUTH and DISCONNECT commands return
  `Result`; use `?` or explicitly handle errors. TLS/QUIC delegation propagates them.
- Use `disconnect_with(reason, properties)` on `NoIoMqttClient` for MQTT 5 properties;
  existing engine `try_*` methods remain checked aliases.
- Handle `MqttEvent::OperationFailed { operation, packet_id, error }`. An operation
  timeout means acknowledgment is unknown, not that the broker rejected the message.
- AUTH requires the CONNECT authentication method and a client AUTH reason (0x18
  or 0x19). A broker-sent successful AUTH uses reason zero.
- `NoIoMqttClient` is `Send + Sync`; mutations still require exclusive access.

## Caller-driven TLS

Enable `tls-proto` with default features disabled to use Rustls on `std` with
your own I/O loop. Supply an `Arc<rustls::ClientConfig>` built with your trust
roots and explicit crypto provider (for example, ring or rustls-openssl), and
the expected server name. The `rustls-tls` feature also exposes the Tokio client.

Construct `TlsMqttEngine::new_at(options, server_name, config, now)`. Call
`connect_at(now)` to start MQTT. Feed ciphertext through
`handle_socket_data_at`, drive pending work and MQTT deadlines with
`handle_tick_at`, and write bytes from `take_socket_data`. Keep any unwritten
tail across short socket writes. Process the events returned by each tick;
`take_events` can also collect events immediately after a read. A successful
CONNACK marks the MQTT connection established. With a caller-owned clock, use
the `_at` methods for MQTT commands and lifecycle changes as well. For example,
`publish_at(command, now)`, `subscribe_at(command, now)`, and
`handle_connection_lost_at(now)` can all use the same paused timestamp as the
next tick. The convenience methods `publish`, `subscribe`, and
`handle_connection_lost` sample the host clock. For commands accessed through
`engine_mut()`, use their `_at` forms too. Rustls uses the time provider in
`ClientConfig` for certificate validation.

`TlsMqttEngine::disconnect()` requests an MQTT-only disconnect. To close TLS
as well, call `disconnect_and_close()` or `disconnect_and_close_at(now)`.
If DISCONNECT cannot be queued, handle the error and retry after draining
output. On success, stop issuing commands and continue driving ticks and TLS
input. The engine passes the remaining MQTT bytes, including DISCONNECT on
an established session, to Rustls before queuing `close_notify`. Close the
socket's write side once `disconnect_complete()` is true and every byte
returned by `take_socket_data()` has been written. Use
`reset_for_new_transport_at(now)` before starting a new connection.

For a protocol that owns its own plaintext framing, use `TlsRecordEngine`.
Advance the encrypted input by the count returned by `handle_socket_data`,
drain `read_plaintext` into a nonempty buffer, and retry the remaining ciphertext.
`WouldBlock` means more records are needed. `Ok(0)` means the peer sent
`close_notify`; stop reading. A TLS processing error ends the connection attempt.
Wait for `is_handshaking()` to become false before starting an authenticated
application handshake, then check `alpn_protocol()` if the protocol uses ALPN.
`write_plaintext` returns the number of bytes accepted.

Once `write_plaintext` has accepted the final byte, call `queue_close_notify()`
to stop further writes and schedule the alert. Keep driving the handshake
even when `has_pending_output()` is false and the client is waiting for input.
Rustls encrypts the buffered plaintext before the engine queues the alert.
For explicit retry control, `send_close_notify()` returns `WouldBlock` during
the handshake and requires a retry after it completes.

Drain ciphertext with `take_socket_data()` while `has_pending_output()` is true.
Keep any unwritten tail across short socket writes or `WouldBlock`. Close the
socket's write side once `close_complete()` is true and the caller's write
buffer is empty.

For a forceful close, `TlsMqttEngine::force_close` and
`TlsRecordEngine::force_close` consume the engine and discard pending work.
`TlsMqttEngine` drops the local session and skips MQTT DISCONNECT. Pass the
unwritten tail of any previously extracted ciphertext, or `&[]` if all bytes
have been written. On a nonblocking socket, try the returned bytes once.

```rust
use std::io::Write;

if let Some(close) = engine.force_close(&pending[offset..]) {
    let _ = socket.write(&close);
}
drop(socket);
```

The peer can authenticate `close_notify` only after all earlier TLS records.
During the handshake, or if Rustls or the caller still holds unwritten
ciphertext, `force_close` returns `None`. Close the socket immediately in
that case, and also after a short write or `WouldBlock`. The peer may
observe an unexpected EOF.

## Examples

For local plain TCP:

```sh
cargo run --example no_io_mqtt_client_example -- localhost:1883
```

For TLS, set `MQTT_PEER=host:8883` and `MQTT_SERVER_NAME=host`, then:

```sh
cargo run --features rustls-tls --example no_io_tls_client_example
```

Optional `MQTT_CA_FILE` supplies a CA bundle. Set both `MQTT_CERT_FILE` and
`MQTT_KEY_FILE` for mutual TLS. `MQTT_CLIENT_ID`, `MQTT_USERNAME`, and `MQTT_PASSWORD`
configure broker identity without embedding credentials in source. Certificates
and hostnames are verified. The examples exchange data for 30 seconds and allow
five seconds to flush a graceful disconnect. Their polling loop can be replaced
by a reactor using socket readiness and engine deadlines.
