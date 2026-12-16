// SPDX-License-Identifier: Apache-2.0
#![cfg(any(feature = "tls", feature = "tls-proto", feature = "quic"))]

fn identity() -> (
    openssl::pkey::PKey<openssl::pkey::Private>,
    openssl::x509::X509,
) {
    use openssl::{
        asn1::Asn1Time,
        ec::{EcGroup, EcKey},
        hash::MessageDigest,
        nid::Nid,
        pkey::PKey,
        x509::{
            extension::{ExtendedKeyUsage, KeyUsage, SubjectAlternativeName},
            X509NameBuilder, X509,
        },
    };
    let key = PKey::from_ec_key(
        EcKey::generate(&EcGroup::from_curve_name(Nid::X9_62_PRIME256V1).unwrap()).unwrap(),
    )
    .unwrap();
    let mut name = X509NameBuilder::new().unwrap();
    name.append_entry_by_text("CN", "localhost").unwrap();
    let name = name.build();
    let mut cert = X509::builder().unwrap();
    cert.set_version(2).unwrap();
    cert.set_subject_name(&name).unwrap();
    cert.set_issuer_name(&name).unwrap();
    cert.set_pubkey(&key).unwrap();
    cert.set_not_before(&Asn1Time::days_from_now(0).unwrap())
        .unwrap();
    cert.set_not_after(&Asn1Time::days_from_now(1).unwrap())
        .unwrap();
    cert.append_extension(KeyUsage::new().digital_signature().build().unwrap())
        .unwrap();
    cert.append_extension(ExtendedKeyUsage::new().server_auth().build().unwrap())
        .unwrap();
    let san = SubjectAlternativeName::new()
        .dns("localhost")
        .ip("127.0.0.1")
        .build(&cert.x509v3_context(None, None))
        .unwrap();
    cert.append_extension(san).unwrap();
    cert.sign(&key, MessageDigest::sha256()).unwrap();
    (key, cert.build())
}

#[cfg(feature = "tls-proto")]
mod sans_io {
    use flowsdk::mqtt_client::{
        MqttClientError, MqttClientOptions, MqttEvent, PublishCommand, SubscribeCommand,
        TlsMqttEngine, TlsRecordEngine, UnsubscribeCommand,
    };
    use flowsdk::mqtt_serde::{control_packet::MqttPacket, parser::ParseOk};
    use rustls::{
        crypto::CryptoProvider, ClientConfig, RootCertStore, ServerConfig, ServerConnection,
    };
    use std::{
        io::{Read, Write},
        sync::Arc,
        time::Instant,
    };

    fn configs(provider: CryptoProvider, trust_server: bool) -> (ClientConfig, ServerConfig) {
        let (key, cert) = super::identity();
        let cert = rustls::pki_types::CertificateDer::from(cert.to_der().unwrap());
        let key = rustls::pki_types::PrivatePkcs8KeyDer::from(key.private_key_to_pkcs8().unwrap());
        let provider = Arc::new(provider);
        let mut roots = RootCertStore::empty();
        if trust_server {
            roots.add(cert.clone()).unwrap();
        }
        let client = ClientConfig::builder_with_provider(provider.clone())
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
        let server = ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![cert], key.into())
            .unwrap();
        (client, server)
    }

    fn connected_mqtt_pair(provider: CryptoProvider) -> (TlsMqttEngine, ServerConnection, Instant) {
        let (config, server) = configs(provider, true);
        let mut server = ServerConnection::new(Arc::new(server)).unwrap();
        let now = Instant::now() - std::time::Duration::from_secs(1);
        let mut client = TlsMqttEngine::new_at(
            MqttClientOptions::default(),
            "localhost",
            Arc::new(config),
            now,
        )
        .unwrap();
        client.connect_at(now).unwrap();
        let mut connected = 0;
        let mut received_connect = false;
        for _ in 0..10 {
            connected += client
                .handle_tick_at(now)
                .unwrap()
                .iter()
                .filter(|e| matches!(e, MqttEvent::Connected(_)))
                .count();
            for mut fragment in client.take_socket_data().chunks(31) {
                server.read_tls(&mut fragment).unwrap();
                server.process_new_packets().unwrap();
            }
            let mut mqtt = [0; 1024];
            if let Ok(n) = server.reader().read(&mut mqtt) {
                assert!(matches!(MqttPacket::from_bytes_with_version(&mqtt[..n], 5),
                    Ok(ParseOk::Packet(MqttPacket::Connect5(_), consumed)) if consumed == n));
                assert!(!received_connect);
                received_connect = true;
                server.writer().write_all(&[0x20, 3, 0, 0, 0]).unwrap();
            }
            let mut wire = Vec::new();
            server.write_tls(&mut wire).unwrap();
            if !wire.is_empty() {
                let stale = now - std::time::Duration::from_secs(1);
                assert!(matches!(
                    client.handle_socket_data_at(&wire, stale),
                    Err(MqttClientError::InvalidConfiguration { .. })
                ));
            }
            for fragment in wire.chunks(17) {
                client.handle_socket_data_at(fragment, now).unwrap();
            }
        }
        assert!(received_connect && client.is_connected());
        assert_eq!(connected, 1);
        (client, server, now)
    }

    #[test]
    #[allow(deprecated, reason = "ring is an explicitly supported provider")]
    fn caller_drives_mqtt_over_tls_with_either_provider() {
        for provider in [
            rustls::crypto::ring::default_provider(),
            rustls_openssl::default_provider(),
        ] {
            let (mut client, _server, now) = connected_mqtt_pair(provider);
            client
                .publish_at(PublishCommand::simple("clock", vec![42], 0, false), now)
                .unwrap();
            client
                .subscribe_at(SubscribeCommand::single("clock", 0), now)
                .unwrap();
            client
                .unsubscribe_at(UnsubscribeCommand::from_topics(vec!["clock".into()]), now)
                .unwrap();
            client.try_send_ping_at(now).unwrap();
            client.handle_tick_at(now).unwrap();
            client.handle_connection_lost_at(now).unwrap();
            client.handle_tick_at(now).unwrap();
            assert!(!client.is_connected());
        }
    }

    #[test]
    #[allow(deprecated, reason = "ring is an explicitly supported provider")]
    fn disconnect_and_close_drains_plaintext_before_the_tls_alert() {
        for provider in [
            rustls::crypto::ring::default_provider(),
            rustls_openssl::default_provider(),
        ] {
            let (mut client, mut server, now) = connected_mqtt_pair(provider);
            let payload = vec![0x5a; 192 * 1024];
            client
                .publish_at(
                    PublishCommand::simple("large", payload.clone(), 0, false),
                    now,
                )
                .unwrap();
            // Part of the publish is already buffered in TLS. The rest is
            // still in the wrapper when DISCONNECT enters the MQTT queue.
            client.handle_tick_at(now).unwrap();
            client.disconnect_and_close_at(now).unwrap();
            client.disconnect_and_close_at(now).unwrap();
            assert!(!client.disconnect_complete());
            assert!(matches!(
                client.try_send_ping_at(now),
                Err(MqttClientError::InvalidState { .. })
            ));

            let mut received = Vec::new();
            let mut closed = false;
            for _ in 0..16 {
                client.handle_tick_at(now).unwrap();
                assert!(!client.disconnect_complete());
                let wire = client.take_socket_data();
                assert!(!wire.is_empty());
                for mut fragment in wire.chunks(997) {
                    server.read_tls(&mut fragment).unwrap();
                    assert!(fragment.is_empty());
                    let state = server.process_new_packets().unwrap();
                    let offset = received.len();
                    received.resize(offset + state.plaintext_bytes_to_read(), 0);
                    server.reader().read_exact(&mut received[offset..]).unwrap();
                    closed = state.peer_has_closed();
                }
                assert_eq!(client.disconnect_complete(), closed);
                if closed {
                    break;
                }
            }
            assert!(closed);
            let ParseOk::Packet(MqttPacket::Publish5(packet), used) =
                MqttPacket::from_bytes_with_version(&received, 5).unwrap()
            else {
                panic!("expected PUBLISH");
            };
            assert_eq!(packet.payload, payload);
            assert!(matches!(
                MqttPacket::from_bytes_with_version(&received[used..], 5).unwrap(),
                ParseOk::Packet(MqttPacket::Disconnect5(_), len) if used + len == received.len()
            ));
            client.handle_tick_at(now).unwrap();
            assert!(client.take_socket_data().is_empty());
            client.reset_for_new_transport_at(now).unwrap();
            client.connect_at(now).unwrap();
            assert!(!client.disconnect_complete());
        }
    }

    #[test]
    fn rejected_disconnect_leaves_tls_open() {
        let (mut client, mut server, now) = connected_mqtt_pair(rustls_openssl::default_provider());
        for _ in 0..client.engine().options().max_outgoing_packet_count {
            client.try_send_ping_at(now).unwrap();
        }
        assert!(matches!(
            client.disconnect_and_close_at(now),
            Err(MqttClientError::BufferFull { .. })
        ));
        client.handle_tick_at(now).unwrap();
        let wire = client.take_socket_data();
        assert_eq!(server.read_tls(&mut wire.as_slice()).unwrap(), wire.len());
        assert!(!server.process_new_packets().unwrap().peer_has_closed());
        assert!(client.is_connected());
        client.try_send_ping_at(now).unwrap();
        client.disconnect_and_close().unwrap();
    }

    #[test]
    fn disconnect_only_sends_mqtt_disconnect() {
        let (mut client, mut server, now) = connected_mqtt_pair(rustls_openssl::default_provider());
        client.disconnect_at(now).unwrap();
        client.handle_tick_at(now).unwrap();
        let wire = client.take_socket_data();
        assert_eq!(server.read_tls(&mut wire.as_slice()).unwrap(), wire.len());
        let state = server.process_new_packets().unwrap();
        assert!(!state.peer_has_closed());
        assert!(state.plaintext_bytes_to_read() > 0);
        assert!(client.disconnect_complete());
    }

    #[test]
    #[allow(deprecated, reason = "ring is an explicitly supported provider")]
    fn force_close_discards_queued_mqtt_output_and_sends_only_the_tls_close() {
        for provider in [
            rustls::crypto::ring::default_provider(),
            rustls_openssl::default_provider(),
        ] {
            let (mut client, mut server, now) = connected_mqtt_pair(provider);
            client
                .publish_at(PublishCommand::simple("discard", vec![42], 0, false), now)
                .unwrap();
            assert!(client.engine().has_pending_output());
            let close = client.force_close(&[]).unwrap();
            assert_eq!(server.read_tls(&mut close.as_slice()).unwrap(), close.len());
            let state = server.process_new_packets().unwrap();
            assert!(state.peer_has_closed());
            assert_eq!(state.plaintext_bytes_to_read(), 0);
        }
    }

    #[test]
    fn force_close_skips_the_alert_when_ciphertext_is_pending() {
        for partial_write in [false, true] {
            let (mut client, mut server, now) =
                connected_mqtt_pair(rustls_openssl::default_provider());
            client.try_send_ping_at(now).unwrap();
            client.handle_tick_at(now).unwrap();
            if partial_write {
                let wire = client.take_socket_data();
                assert!(wire.len() > 3);
                assert_eq!(server.read_tls(&mut &wire[..3]).unwrap(), 3);
                assert!(client.force_close(&wire[3..]).is_none());
            } else {
                assert!(client.force_close(&[]).is_none());
            }
        }
    }

    #[test]
    fn force_close_during_handshake_discards_buffered_plaintext() {
        let (config, _) = configs(rustls_openssl::default_provider(), true);
        let mut client =
            TlsRecordEngine::new("localhost".try_into().unwrap(), Arc::new(config)).unwrap();
        assert_eq!(client.write_plaintext(b"discard").unwrap(), 7);
        assert!(!client.take_socket_data().is_empty());
        assert!(!client.has_pending_output());
        assert!(client.force_close(&[]).is_none());
    }

    fn drive_handshake(
        client: &mut TlsRecordEngine,
        server: &mut ServerConnection,
    ) -> std::io::Result<()> {
        // A HelloRetryRequest can precede the flight carrying the certificate.
        for _ in 0..10 {
            deliver_client_records(client, server);
            let mut flight = Vec::new();
            server.write_tls(&mut flight).unwrap();
            let mut input = flight.as_slice();
            while !input.is_empty() {
                let used = client.handle_socket_data(input)?;
                assert!(used > 0);
                input = &input[used..];
            }
            if !client.is_handshaking() && !server.is_handshaking() {
                return Ok(());
            }
        }
        panic!("TLS handshake did not finish in ten exchanges");
    }

    #[test]
    fn authenticated_records_carry_arbitrary_plaintext_in_both_directions() {
        let (mut config, mut server) = configs(rustls_openssl::default_provider(), true);
        config.alpn_protocols = vec![b"http/1.1".to_vec(), b"h2".to_vec()];
        server.alpn_protocols = vec![b"h2".to_vec()];
        let mut server = ServerConnection::new(Arc::new(server)).unwrap();
        let mut client =
            TlsRecordEngine::new("127.0.0.1".try_into().unwrap(), Arc::new(config)).unwrap();
        assert_eq!(client.alpn_protocol(), None);
        drive_handshake(&mut client, &mut server).unwrap();
        assert_eq!(client.alpn_protocol(), Some(b"h2".as_slice()));

        assert_eq!(client.write_plaintext(b"hello").unwrap(), 5);
        server
            .read_tls(&mut client.take_socket_data().as_slice())
            .unwrap();
        server.process_new_packets().unwrap();
        let mut greeting = [0; 5];
        server.reader().read_exact(&mut greeting).unwrap();
        assert_eq!(&greeting, b"hello");
        server.writer().write_all(b"world").unwrap();
        let mut reply = Vec::new();
        server.write_tls(&mut reply).unwrap();
        assert_eq!(client.handle_socket_data(&reply).unwrap(), reply.len());
        assert_eq!(client.read_plaintext(&mut greeting[..2]).unwrap(), 2);
        assert_eq!(client.handle_socket_data(&[]).unwrap(), 0);
        assert_eq!(client.read_plaintext(&mut greeting[2..]).unwrap(), 3);
        assert_eq!(&greeting, b"world");
        assert_eq!(
            client.read_plaintext(&mut greeting).unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
        assert_eq!(client.write_plaintext(b"done").unwrap(), 4);
        client.send_close_notify().unwrap();
        deliver_client_records(&mut client, &mut server);
        // The socket closes after the caller has written the last ciphertext byte.
        server.read_tls(&mut &[][..]).unwrap();
        let mut last_message = Vec::new();
        server.reader().read_to_end(&mut last_message).unwrap();
        assert_eq!(last_message, b"done");
        client.send_close_notify().unwrap();
        assert!(!client.has_pending_output());

        server.send_close_notify();
        reply.clear();
        server.write_tls(&mut reply).unwrap();
        assert_eq!(client.handle_socket_data(&reply).unwrap(), reply.len());
        assert_eq!(client.read_plaintext(&mut greeting).unwrap(), 0);
    }

    fn deliver_client_records(client: &mut TlsRecordEngine, server: &mut ServerConnection) {
        while client.has_pending_output() {
            let wire = client.take_socket_data();
            assert!(!wire.is_empty());
            for mut fragment in wire.chunks(3) {
                server.read_tls(&mut fragment).unwrap();
                assert!(fragment.is_empty());
                server.process_new_packets().unwrap();
            }
        }
    }

    #[test]
    #[allow(deprecated, reason = "ring is an explicitly supported provider")]
    fn graceful_close_preserves_plaintext_accepted_during_the_handshake() {
        for provider in [
            rustls::crypto::ring::default_provider(),
            rustls_openssl::default_provider(),
        ] {
            let (config, server) = configs(provider, true);
            let mut server = ServerConnection::new(Arc::new(server)).unwrap();
            let mut client =
                TlsRecordEngine::new("localhost".try_into().unwrap(), Arc::new(config)).unwrap();
            let message = b"queued before handshake completion";
            assert!(client.is_handshaking());
            assert_eq!(client.write_plaintext(message).unwrap(), message.len());

            while client.is_handshaking() {
                deliver_client_records(&mut client, &mut server);
                assert_eq!(
                    client.send_close_notify().unwrap_err().kind(),
                    std::io::ErrorKind::WouldBlock
                );
                assert!(!client.has_pending_output());
                let mut reply = Vec::new();
                assert!(server.write_tls(&mut reply).unwrap() > 0);
                assert_eq!(client.handle_socket_data(&reply).unwrap(), reply.len());
            }

            client.send_close_notify().unwrap();
            deliver_client_records(&mut client, &mut server);
            server.read_tls(&mut &[][..]).unwrap();
            let mut received = Vec::new();
            server.reader().read_to_end(&mut received).unwrap();
            assert_eq!(received, message);
        }
    }

    #[test]
    fn queued_close_waits_for_the_handshake_and_seals_the_write_side() {
        let (config, server) = configs(rustls_openssl::default_provider(), true);
        let mut server = ServerConnection::new(Arc::new(server)).unwrap();
        let mut client =
            TlsRecordEngine::new("localhost".try_into().unwrap(), Arc::new(config)).unwrap();
        assert_eq!(client.write_plaintext(b"last").unwrap(), 4);
        client.queue_close_notify();
        assert_eq!(
            client.write_plaintext(b"late").unwrap_err().kind(),
            std::io::ErrorKind::BrokenPipe
        );
        while client.is_handshaking() {
            deliver_client_records(&mut client, &mut server);
            assert!(!client.close_complete());
            let mut reply = Vec::new();
            assert!(server.write_tls(&mut reply).unwrap() > 0);
            assert_eq!(client.handle_socket_data(&reply).unwrap(), reply.len());
        }
        assert!(!client.close_complete());
        deliver_client_records(&mut client, &mut server);
        assert!(client.close_complete());
        let mut received = Vec::new();
        server.reader().read_to_end(&mut received).unwrap();
        assert_eq!(received, b"last");

        client.reset_for_new_transport().unwrap();
        assert!(!client.close_complete());
        assert_eq!(client.write_plaintext(b"next").unwrap(), 4);
    }

    #[test]
    fn record_engine_rejects_an_untrusted_peer_before_releasing_plaintext() {
        let (config, server) = configs(rustls_openssl::default_provider(), false);
        let mut server = ServerConnection::new(Arc::new(server)).unwrap();
        let mut client =
            TlsRecordEngine::new("localhost".try_into().unwrap(), Arc::new(config)).unwrap();
        server.writer().write_all(b"application data").unwrap();
        let error = drive_handshake(&mut client, &mut server).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
        assert!(matches!(
            error.get_ref().unwrap().downcast_ref::<rustls::Error>(),
            Some(rustls::Error::InvalidCertificate(
                rustls::CertificateError::UnknownIssuer
            ))
        ));
        assert!(client.read_plaintext(&mut [0; 16]).is_err());
        client.reset_for_new_transport().unwrap();
        assert!(client.is_handshaking() && client.has_pending_output());
    }
}

// This integration-test executable never installs a global provider. Keep it
// separate from tests that do, so feature unification cannot hide initialization
// failures when ring and OpenSSL are both enabled.
#[cfg(feature = "rustls-tls")]
#[test]
fn rustls_config_works_without_a_global_provider() {
    use flowsdk::mqtt_client::transport::RustlsTlsConfig;
    assert!(rustls::crypto::CryptoProvider::get_default().is_none());
    let config = RustlsTlsConfig::builder().build().to_client_config();
    assert!(config.is_ok(), "{config:?}");
    assert!(rustls::crypto::CryptoProvider::get_default().is_none());
}

#[cfg(any(feature = "tls", feature = "rustls-tls"))]
#[tokio::test]
async fn enabled_tls_backends_exchange_data_with_a_local_server() {
    use flowsdk::mqtt_client::transport::Transport;
    use openssl::ssl::{SslAcceptor, SslMethod, SslVersion};
    use std::{
        io::{Read, Write},
        net::TcpListener,
        time::Duration,
    };
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let workflow = async {
        let (key, cert) = identity();
        let mut acceptor = SslAcceptor::mozilla_intermediate_v5(SslMethod::tls_server()).unwrap();
        // Also exercise TLS 1.2 interoperability when QUIC enables another
        // provider. The QUIC backend must not change the TCP TLS provider.
        acceptor
            .set_min_proto_version(Some(SslVersion::TLS1_2))
            .unwrap();
        acceptor
            .set_max_proto_version(Some(SslVersion::TLS1_2))
            .unwrap();
        acceptor
            .set_cipher_list("ECDHE-ECDSA-AES256-GCM-SHA384")
            .unwrap();
        acceptor.set_private_key(&key).unwrap();
        acceptor.set_certificate(&cert).unwrap();
        let acceptor = acceptor.build();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let count = usize::from(cfg!(feature = "tls")) + usize::from(cfg!(feature = "rustls-tls"));
        let server = std::thread::spawn(move || {
            for _ in 0..count {
                let (socket, _) = listener.accept().unwrap();
                socket
                    .set_read_timeout(Some(Duration::from_secs(10)))
                    .unwrap();
                let mut stream = acceptor.accept(socket).unwrap();
                let mut bytes = [0; 4];
                stream.read_exact(&mut bytes).unwrap();
                assert_eq!(&bytes, b"ping");
                stream.write_all(&bytes).unwrap();
                stream.flush().unwrap();
                let _ = stream.shutdown();
            }
        });
        async fn exchange(mut client: impl Transport) {
            client.write_all(b"ping").await.unwrap();
            client.flush().await.unwrap();
            let mut reply = [0; 4];
            client.read_exact(&mut reply).await.unwrap();
            assert_eq!(&reply, b"ping");
            client.close().await.unwrap();
        }
        #[cfg(feature = "tls")]
        {
            use flowsdk::mqtt_client::transport::{tls::TlsConfig, TlsTransport};
            let config = TlsConfig::builder()
                .add_root_certificate(
                    native_tls::Certificate::from_der(&cert.to_der().unwrap()).unwrap(),
                )
                .build();
            exchange(
                TlsTransport::connect_with_config(&address, &config)
                    .await
                    .unwrap(),
            )
            .await;
        }
        #[cfg(feature = "rustls-tls")]
        {
            use flowsdk::mqtt_client::transport::{RustlsTlsConfig, RustlsTlsTransport};
            let config = RustlsTlsConfig::builder()
                .use_system_roots(false)
                .add_roots_from_pem(&cert.to_pem().unwrap())
                .unwrap()
                .build();
            exchange(
                RustlsTlsTransport::connect_with_config(&address, config)
                    .await
                    .unwrap(),
            )
            .await;
        }
        server.join().unwrap();
    };
    tokio::time::timeout(Duration::from_secs(15), workflow)
        .await
        .unwrap();
    #[cfg(feature = "rustls-tls")]
    assert!(rustls::crypto::CryptoProvider::get_default().is_none());
}

#[cfg(feature = "quic")]
#[tokio::test]
async fn quic_handshake_works_without_a_global_provider() {
    use flowsdk::mqtt_client::transport::{
        quic::{QuicConfig, QuicTransport},
        Transport,
    };
    #[cfg(feature = "quic-openssl")]
    use quinn_openssl as quinn;
    use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
    use std::{sync::Arc, time::Duration};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    assert!(rustls::crypto::CryptoProvider::get_default().is_none());
    let workflow = async {
        let (key, cert) = identity();
        #[cfg(feature = "quic-proto-openssl")]
        let provider = rustls_openssl::default_provider();
        #[cfg(not(feature = "quic-proto-openssl"))]
        // Keep the ring backend; rustls deprecates it for lacking post-quantum support.
        #[allow(deprecated)]
        let provider = rustls::crypto::ring::default_provider();
        let mut tls = rustls::ServerConfig::builder_with_provider(Arc::new(provider))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(
                vec![CertificateDer::from(cert.to_der().unwrap())],
                PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(
                    key.private_key_to_pkcs8().unwrap(),
                )),
            )
            .unwrap();
        tls.alpn_protocols = vec![b"mqtt".to_vec()];
        let crypto = quinn::crypto::rustls::QuicServerConfig::try_from(tls).unwrap();
        let endpoint = quinn::Endpoint::new(
            quinn::EndpointConfig::default(),
            Some(quinn::ServerConfig::with_crypto(Arc::new(crypto))),
            std::net::UdpSocket::bind("127.0.0.1:0").unwrap(),
            quinn::default_runtime().unwrap(),
        )
        .unwrap();
        let address = endpoint.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let connection = endpoint.accept().await.unwrap().await.unwrap();
            let (mut send, mut recv) = connection.accept_bi().await.unwrap();
            let mut bytes = [0; 4];
            recv.read_exact(&mut bytes).await.unwrap();
            send.write_all(&bytes).await.unwrap();
            // Retain the connection until the client acknowledges the reply.
            let mut ack = [0; 1];
            recv.read_exact(&mut ack).await.unwrap();
            assert_eq!(ack, [1]);
        });
        let mut transport = QuicTransport::connect_with_config(
            &address.to_string(),
            QuicConfig::builder()
                .custom_roots(vec![cert.to_der().unwrap()])
                .alpn(b"mqtt")
                .build(),
        )
        .await
        .unwrap();
        transport.write_all(b"ping").await.unwrap();
        transport.flush().await.unwrap();
        let mut reply = [0; 4];
        transport.read_exact(&mut reply).await.unwrap();
        assert_eq!(&reply, b"ping");
        transport.write_all(&[1]).await.unwrap();
        transport.flush().await.unwrap();
        server.await.unwrap();
        transport.close().await.unwrap();
    };
    tokio::time::timeout(Duration::from_secs(15), workflow)
        .await
        .unwrap();
    assert!(rustls::crypto::CryptoProvider::get_default().is_none());
}
