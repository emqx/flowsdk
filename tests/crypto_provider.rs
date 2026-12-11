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

    #[test]
    #[allow(deprecated, reason = "ring is an explicitly supported provider")]
    fn caller_drives_mqtt_over_tls_with_either_provider() {
        for provider in [
            rustls::crypto::ring::default_provider(),
            rustls_openssl::default_provider(),
        ] {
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
    fn authenticated_records_carry_arbitrary_plaintext_in_both_directions() {
        let (mut config, mut server) = configs(rustls_openssl::default_provider(), true);
        config.alpn_protocols = vec![b"http/1.1".to_vec(), b"h2".to_vec()];
        server.alpn_protocols = vec![b"h2".to_vec()];
        let mut server = ServerConnection::new(Arc::new(server)).unwrap();
        let mut client =
            TlsRecordEngine::new("127.0.0.1".try_into().unwrap(), Arc::new(config)).unwrap();
        assert_eq!(client.alpn_protocol(), None);
        for _ in 0..10 {
            let flight = client.take_socket_data();
            let mut input = flight.as_slice();
            while !input.is_empty() {
                assert!(server.read_tls(&mut input).unwrap() > 0);
                server.process_new_packets().unwrap();
            }
            let mut flight = Vec::new();
            server.write_tls(&mut flight).unwrap();
            let mut input = flight.as_slice();
            while !input.is_empty() {
                let used = client.handle_socket_data(input).unwrap();
                assert!(used > 0);
                input = &input[used..];
            }
            if !client.is_handshaking() && !server.is_handshaking() {
                break;
            }
        }
        assert!(!client.is_handshaking() && !server.is_handshaking());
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
        server.send_close_notify();
        reply.clear();
        server.write_tls(&mut reply).unwrap();
        assert_eq!(client.handle_socket_data(&reply).unwrap(), reply.len());
        assert_eq!(client.read_plaintext(&mut greeting).unwrap(), 0);
    }

    #[test]
    fn record_engine_rejects_an_untrusted_peer_before_releasing_plaintext() {
        let (config, server) = configs(rustls_openssl::default_provider(), false);
        let mut server = ServerConnection::new(Arc::new(server)).unwrap();
        let mut client =
            TlsRecordEngine::new("localhost".try_into().unwrap(), Arc::new(config)).unwrap();
        server
            .read_tls(&mut client.take_socket_data().as_slice())
            .unwrap();
        server.process_new_packets().unwrap();
        server.writer().write_all(b"application data").unwrap();
        let mut reply = Vec::new();
        server.write_tls(&mut reply).unwrap();
        let error = client.handle_socket_data(&reply).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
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
