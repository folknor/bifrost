//! Drive the socket upgrade and the real SMTP/LMTP sessions in memory.
use super::*;
use crate::transport::smtp::{Certificate, CertificateStore, TlsVersion};
use bifrost_net_core::{AccountId, BandwidthMeter};
use straumr_tls::{
    straumr_crypto::ec::{CurveId, EcdsaPrivateKey},
    tls::{Connection, Identity, ServerConfig, ServerPolicy, SigningKey},
    x509::{CertSigner, DistinguishedName, Time, Validity},
};
use tokio::io::{AsyncRead, AsyncReadExt, duplex};

const BANNER: &[u8] = b"220 mail.example\r\n";
const BEFORE: &[u8] = b"250-mail.example\r\n250 STARTTLS\r\n";
const AFTER: &[u8] = b"250-mail.example\r\n250 PIPELINING\r\n";
const UPGRADE: &[u8] = b"STARTTLS\r\n";

async fn expect(stream: &mut (impl AsyncRead + Unpin), bytes: &[u8]) {
    let mut buf = vec![0; bytes.len()];
    stream.read_exact(&mut buf).await.unwrap();
    assert_eq!(buf, bytes);
}

fn endpoints() -> (ServerConfig, TlsParameters, straumr_tls::x509::Certificate) {
    let key = EcdsaPrivateKey::from_bytes(CurveId::P256, &[7; 32]).unwrap();
    let cert = straumr_tls::x509::Certificate::self_signed_general(
        &CertSigner::Ecdsa(&key),
        &DistinguishedName::common_name("mail.example"),
        &Validity::new(
            Time::utc(2000, 1, 1, 0, 0, 0),
            Time::utc(2099, 1, 1, 0, 0, 0),
        ),
        1,
        false,
        &["mail.example"],
    )
    .unwrap();
    let identity = Identity::new(vec![cert.to_der().to_vec()], SigningKey::Ecdsa(key)).unwrap();
    let server = ServerConfig::builder(ServerPolicy::public(), identity)
        .build()
        .unwrap();
    let tls = TlsParameters::builder("mail.example".to_owned())
        .certificate_store(CertificateStore::None)
        .add_root_certificate(Certificate::from_der(cert.to_der().to_vec()).unwrap())
        .set_min_tls_version(TlsVersion::Tlsv13)
        .build()
        .unwrap();
    (server, tls, cert)
}

/// The relay stops reading, the write of the body times out with the end of
/// DATA still held by TLS, and the relay reads on only while the client gives
/// up. It must not get the rest: the caller was told that the send failed.
#[tokio::test(start_paused = true)]
async fn giving_up_on_a_stalled_write_does_not_submit_the_message() {
    let (server, tls, _) = endpoints();
    let (stream, peer) = duplex(4096);
    let (failed, stalled) = tokio::sync::oneshot::channel();
    let relay = async {
        let mut peer = straumr_tls::TlsStream::new_async(peer, Connection::server(&server))
            .await
            .unwrap();
        peer.write_all(BANNER).await.unwrap();
        expect(&mut peer, b"EHLO client.example\r\n").await;
        peer.write_all(AFTER).await.unwrap();
        peer.flush().await.unwrap();
        stalled.await.unwrap();
        let (mut heard, mut buf) = (Vec::new(), [0; 1024]);
        while let Ok(n @ 1..) = peer.read(&mut buf).await {
            heard.extend_from_slice(&buf[..n]);
        }
        heard
    };
    let client = async {
        let mut stream = AsyncNetworkStream::from_duplex(stream);
        stream
            .upgrade_tls_until(tls, AsyncDeadline::new(None))
            .await
            .unwrap();
        let mut connection = AsyncSmtpConnection::connect_impl(
            stream,
            &ClientId::Domain("client.example".to_owned()),
            None,
            TimeoutBudget::PerOperation(None),
            Dialect::Smtp,
        )
        .await
        .unwrap();
        connection.timeout = Some(Duration::from_secs(1));
        // One TLS record, longer than the pipe.
        let mut body = vec![b'x'; 8000];
        body.extend_from_slice(b"\r\n.\r\n");
        let error = connection.write(&body).await.unwrap_err();
        assert!(error.is_timeout(), "{error:?}");
        failed.send(()).unwrap();
        connection.abort().await;
        assert!(connection.has_broken());
    };
    let (heard, ()) = tokio::join!(relay, client);
    assert_eq!(heard.len(), 0, "the relay got the message");
}

#[tokio::test]
async fn wrapper_and_starttls_refresh_capabilities_meter_plaintext_and_close() {
    let (server, tls, cert) = endpoints();
    for dialect in [Dialect::Smtp, Dialect::Lmtp] {
        let hello = if dialect == Dialect::Smtp {
            b"EHLO client.example\r\n"
        } else {
            b"LHLO client.example\r\n"
        };
        for implicit in [true, false] {
            let (stream, mut peer) = duplex(4096);
            let relay = async {
                if !implicit {
                    peer.write_all(BANNER).await.unwrap();
                    expect(&mut peer, hello).await;
                    peer.write_all(BEFORE).await.unwrap();
                    expect(&mut peer, UPGRADE).await;
                    peer.write_all(BANNER).await.unwrap();
                }
                let mut peer = straumr_tls::TlsStream::new_async(peer, Connection::server(&server))
                    .await
                    .unwrap();
                if implicit {
                    peer.write_all(BANNER).await.unwrap();
                }
                expect(&mut peer, hello).await;
                peer.write_all(AFTER).await.unwrap();
                peer.flush().await.unwrap();
                assert_eq!(peer.read(&mut [0]).await.unwrap(), 0, "clean close");
            };
            let client = async {
                let mut stream = AsyncNetworkStream::from_duplex(stream);
                let meter = BandwidthMeter::new();
                let id = AccountId("mail".to_owned());
                meter.register_account(id.clone());
                let meter = meter.account(id);
                stream.set_metering(WireMetering::new(Some(meter.sink_handle()), None));
                let name = ClientId::Domain("client.example".to_owned());
                if implicit {
                    stream
                        .upgrade_tls_until(tls.clone(), AsyncDeadline::new(None))
                        .await
                        .unwrap();
                }
                let mut connection = AsyncSmtpConnection::connect_impl(
                    stream,
                    &name,
                    None,
                    TimeoutBudget::PerOperation(None),
                    dialect,
                )
                .await
                .unwrap();
                let mut sent = hello.len();
                let mut received = BANNER.len() + AFTER.len();
                if !implicit {
                    assert!(connection.can_starttls());
                    assert!(!connection.server_info().supports_pipelining());
                    connection.starttls(tls.clone(), &name).await.unwrap();
                    sent += UPGRADE.len() + hello.len();
                    received += BEFORE.len() + BANNER.len();
                }
                assert!(connection.is_encrypted());
                assert!(connection.server_info().supports_pipelining());
                assert_eq!(connection.peer_certificate_der().unwrap(), cert.to_der());
                connection.abort().await;
                assert_eq!(meter.bytes_out(), sent as u64);
                assert_eq!(meter.bytes_in(), received as u64);
            };
            tokio::join!(relay, client);
        }
    }
}

#[tokio::test]
async fn failed_starttls_retires_socket_and_preserves_typed_error_on_clone() {
    let (stream, mut peer) = duplex(8192);
    let relay = async {
        peer.write_all(BANNER).await.unwrap();
        expect(&mut peer, b"EHLO client.example\r\n").await;
        peer.write_all(BEFORE).await.unwrap();
        expect(&mut peer, UPGRADE).await;
        peer.write_all(BANNER).await.unwrap();
        expect(&mut peer, &[22]).await;
        peer.write_all(b"500 no TLS here\r\n").await.unwrap();
        peer.shutdown().await.unwrap();
    };
    let client = async {
        let name = ClientId::Domain("client.example".to_owned());
        let mut connection = AsyncSmtpConnection::connect_impl(
            AsyncNetworkStream::from_duplex(stream),
            &name,
            None,
            TimeoutBudget::PerOperation(None),
            Dialect::Smtp,
        )
        .await
        .unwrap();
        let tls = TlsParameters::builder("mail.example".to_owned())
            .certificate_store(CertificateStore::None)
            .build()
            .unwrap();
        let err = connection.starttls(tls, &name).await.unwrap_err();
        assert!(connection.has_broken());
        assert!(err.is_tls());
        assert_eq!(
            err.clone().tls_error().unwrap().kind(),
            bifrost_net_core::tls::TlsErrorKind::Handshake
        );
    };
    tokio::join!(relay, client);
}
