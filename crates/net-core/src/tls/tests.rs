use super::*;
use std::error::Error as _;
use straumr_tls::{
    straumr_crypto::ec::{CurveId, EcdsaPrivateKey},
    tls::{CertificateReason, ProtocolVersion, ServerConfig, ServerPolicy},
    x509::{CertSigner, DistinguishedName, Time, Validity},
};
use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream, duplex};

fn leaf(seed: u8, until: u64) -> (EcdsaPrivateKey, Certificate) {
    let key = EcdsaPrivateKey::from_bytes(CurveId::P256, &[seed; 32]).unwrap();
    let cert = Certificate::self_signed_general(
        &CertSigner::Ecdsa(&key),
        &DistinguishedName::common_name("mail.example"),
        &Validity::new(
            Time::utc(2000, 1, 1, 0, 0, 0),
            Time::utc(until, 1, 1, 0, 0, 0),
        ),
        1,
        false,
        &["mail.example"],
    )
    .unwrap();
    (key, cert)
}

fn server_with(until: u64, policy: ServerPolicy) -> (ServerConfig, Certificate) {
    let (key, cert) = leaf(1, until);
    let id = tls::Identity::new(vec![cert.to_der().to_vec()], SigningKey::Ecdsa(key)).unwrap();
    let config = ServerConfig::builder(policy, id).build().unwrap();
    (config, cert)
}

fn server(until: u64) -> (ServerConfig, Certificate) {
    server_with(until, ServerPolicy::public())
}

fn private() -> TlsConnectorBuilder {
    TlsConnector::builder().platform_roots(false)
}

fn trusted(cert: &Certificate) -> TlsConnectorBuilder {
    private().add_root_certificate(RootCertificate::from_der(cert.to_der()).unwrap())
}

async fn pair(
    config: &ServerConfig,
    builder: TlsConnectorBuilder,
    name: &str,
) -> Result<
    (
        TlsStream<DuplexStream>,
        straumr_tls::TlsStream<DuplexStream>,
    ),
    TlsError,
> {
    let (client, server) = duplex(16384);
    let connector = builder.build().unwrap();
    let (client, server) = tokio::join!(
        connector.connect(name, client),
        straumr_tls::TlsStream::new_async(server, Connection::server(config))
    );
    Ok((client?, server.expect("server handshake")))
}

#[cfg(not(any(windows, target_os = "macos")))]
#[test]
fn platform_roots_allow_a_missing_bundle_but_not_an_unreadable_override() {
    use straumr_tls::{RootSetting, RootsError};
    let empty = |_: &mut RootCertStore| straumr_tls::NativeRoots::default();
    let error = TlsConnector::builder()
        .build_with_native_roots(empty)
        .unwrap_err();
    assert!(error.is_configuration());

    let (_, cert) = leaf(1, 2099);
    let builder = TlsConnector::builder()
        .add_root_certificate(RootCertificate::from_der(cert.to_der()).unwrap());
    let connector = builder.clone().build_with_native_roots(empty).unwrap();
    connector
        .client_config("mail.example", &[])
        .unwrap()
        .server_policy()
        .unwrap()
        .verify_server_path(&[cert.to_der().to_vec()], &Time::utc(2026, 1, 1, 0, 0, 0))
        .unwrap();

    for (setting, source) in [
        (RootSetting::EnvFile, "SSL_CERT_FILE"),
        (RootSetting::EnvDirs, "SSL_CERT_DIR"),
    ] {
        let error = builder
            .clone()
            .build_with_native_roots(|roots| {
                let mut report = empty(roots);
                report.source_error = Some(RootsError::Unreadable {
                    setting,
                    source: Arc::new(io::ErrorKind::PermissionDenied.into()),
                });
                report
            })
            .unwrap_err();
        assert!(error.is_configuration());
        assert!(error.to_string().contains(source));
    }
}

#[tokio::test]
async fn verifies_chain_and_name_independently() {
    let (server, cert) = server(2099);
    for (policy, name) in [
        (private(), "mail.example"),
        (trusted(&cert), "other.example"),
        (
            private().danger_accept_invalid_hostnames(true),
            "other.example",
        ),
    ] {
        let error = pair(&server, policy, name).await.unwrap_err();
        assert!(error.is_certificate_error(), "{error}");
        assert!(error.source().unwrap().is::<tls::Error>());
    }
    let (stream, peer) = pair(
        &server,
        trusted(&cert).danger_accept_invalid_hostnames(true),
        "other.example",
    )
    .await
    .unwrap();
    assert_eq!(peer.connection().peer_server_name(), Some("other.example"));
    assert_eq!(stream.peer_certificate_der().unwrap(), cert.to_der());
    for ip in ["::1", "127.0.0.1"] {
        let (_, peer) = pair(&server, private().danger_accept_invalid_certs(true), ip)
            .await
            .unwrap();
        assert_eq!(peer.connection().peer_server_name(), None);
    }
}

#[tokio::test]
async fn hostname_exemption_still_checks_expiry() {
    let (server, cert) = server(2001);
    let error = pair(
        &server,
        trusted(&cert).danger_accept_invalid_hostnames(true),
        "other.example",
    )
    .await
    .unwrap_err();
    assert!(error.is_certificate_error(), "{error}");
    // The exemption keeps the real reason, not a generic refusal.
    let refusal = error.source().unwrap().downcast_ref::<tls::Error>();
    assert_eq!(
        refusal.unwrap().certificate().unwrap().reason(),
        &CertificateReason::Expired
    );
}

#[tokio::test]
async fn tls13_minimum_refuses_tls12_and_default_accepts_it() {
    let (server, cert) = server(2099);
    // The same key and name, so trusting `cert` covers both servers.
    let (legacy, legacy_cert) = server_with(
        2099,
        ServerPolicy::public().versions(&[ProtocolVersion::TLSv1_2]),
    );
    assert_eq!(legacy_cert.to_der(), cert.to_der());
    let strict = trusted(&cert).min_version(TlsVersion::Tlsv13);
    let error = pair(&legacy, strict.clone(), "mail.example")
        .await
        .unwrap_err();
    assert_eq!(error.kind(), TlsErrorKind::Handshake);
    pair(&legacy, trusted(&cert), "mail.example").await.unwrap();
    pair(&server, strict, "mail.example").await.unwrap();
}

#[tokio::test]
async fn mutual_tls_and_channel_binding_use_the_correct_leaf() {
    let (server, cert) = server(2099);
    let validity = cert.validity().unwrap();
    let issuer = DistinguishedName::common_name("Enterprise CA");
    let ca_key = EcdsaPrivateKey::from_bytes(CurveId::P256, &[2; 32]).unwrap();
    let signer = CertSigner::Ecdsa(&ca_key);
    let ca = Certificate::self_signed_general(&signer, &issuer, &validity, 2, true, &[]).unwrap();
    let key = EcdsaPrivateKey::from_bytes(CurveId::P256, &[3; 32]).unwrap();
    let client_cert = Certificate::issue_general(
        &signer,
        &issuer,
        &DistinguishedName::common_name("Employee"),
        &CertSigner::Ecdsa(&key).public_key(),
        &validity,
        3,
        false,
        &[],
    )
    .unwrap();
    let mut roots = RootCertStore::new();
    roots.add_der(ca.to_der().to_vec()).unwrap();
    let server = server
        .to_builder()
        .client_auth(tls::ClientAuth::new(roots, true).unwrap())
        .build()
        .unwrap();
    let id = Identity::from_pem(
        format!("{}{}", client_cert.to_pem(), ca.to_pem()).as_bytes(),
        key.to_pkcs8_pem().as_bytes(),
    )
    .unwrap();
    let builder = private()
        .identity(id)
        .add_root_certificate(RootCertificate::from_pem(cert.to_pem().as_bytes()).unwrap());
    assert!(!format!("{builder:?}").contains("PRIVATE KEY"));
    let (mut client, mut peer) = pair(&server, builder, "mail.example").await.unwrap();
    assert_eq!(
        peer.connection().peer_certificates().unwrap().as_slice(),
        [client_cert.to_der(), ca.to_der()]
    );
    let der = client.peer_certificate_der().unwrap();
    assert_eq!(der, cert.to_der());
    assert_eq!(
        bifrost_sasl::tls_server_end_point(&der).unwrap(),
        cert.sha256_thumbprint()
    );
    client.write_all(b"hello").await.unwrap();
    client.flush().await.unwrap();
    client.shutdown().await.unwrap();
    let mut message = Vec::new();
    peer.read_to_end(&mut message).await.unwrap();
    assert_eq!(message, b"hello");
}

#[test]
fn malformed_material_and_names_are_configuration_failures() {
    let (key, _) = leaf(3, 2099);
    let (_, cert) = leaf(4, 2099);
    let connector = private().build().unwrap();
    for err in [
        RootCertificate::from_der(b"invalid").unwrap_err(),
        RootCertificate::from_pem(b"invalid").unwrap_err(),
        Identity::from_pem(cert.to_pem().as_bytes(), key.to_pkcs8_pem().as_bytes()).unwrap_err(),
        Identity::from_pem(b"", key.to_pkcs8_pem().as_bytes()).unwrap_err(),
        connector.client_config("bad/name", &[]).err().unwrap(),
    ] {
        assert!(err.is_configuration());
        assert!(err.source().is_some());
    }
    let cfg = connector
        .client_config("mail.example", &[b"h2", b"http/1.1"])
        .unwrap();
    assert_eq!(cfg.alpn_protocols(), [b"h2".to_vec(), b"http/1.1".to_vec()]);
    assert!(
        connector
            .client_config("::1", &[])
            .unwrap()
            .alpn_protocols()
            .is_empty()
    );
}

// A Tokio duplex also lets the blocking driver run without sockets.
struct Blocking(DuplexStream, tokio::runtime::Runtime);

impl Blocking {
    fn new(stream: DuplexStream) -> Self {
        Self(
            stream,
            tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap(),
        )
    }
}

impl Read for Blocking {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.1.block_on(self.0.read(buf))
    }
}

impl Write for Blocking {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.1.block_on(self.0.write(buf))
    }
    fn flush(&mut self) -> io::Result<()> {
        self.1.block_on(self.0.flush())
    }
}

#[test]
fn blocking_round_trip_and_clean_close() {
    let (server, cert) = server(2099);
    let (client, peer) = duplex(8192);
    let worker = std::thread::spawn(move || {
        let mut peer =
            straumr_tls::TlsStream::new(Blocking::new(peer), Connection::server(&server)).unwrap();
        peer.write_all(b"220 hello").unwrap();
        let mut buf = Vec::new();
        peer.read_to_end(&mut buf).unwrap();
        assert_eq!(buf, b"QUIT");
    });
    let mut client = trusted(&cert)
        .build()
        .unwrap()
        .connect_blocking("mail.example", Blocking::new(client))
        .unwrap();
    assert_eq!(client.peer_certificate_der().unwrap(), cert.to_der());
    let mut greeting = [0; 9];
    client.read_exact(&mut greeting).unwrap();
    assert_eq!(&greeting, b"220 hello");
    client.write_all(b"QUIT").unwrap();
    client.flush().unwrap();
    client.close().unwrap();
    worker.join().unwrap();
}

/// Takes nothing while `full`, as a socket whose write timeout ran out.
struct Congested {
    inner: Blocking,
    full: Arc<std::sync::atomic::AtomicBool>,
}

impl Read for Congested {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.inner.read(buf)
    }
}

impl Write for Congested {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.full.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        self.inner.write(buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

/// A write that the socket had no room for is owed: a flush delivers it, and
/// giving up on the stream does not.
#[test]
fn output_that_is_owed_goes_out_with_a_flush_but_not_with_giving_up() {
    use std::sync::atomic::Ordering::SeqCst;
    for (give_up, delivered) in [(true, &b""[..]), (false, b"QUIT")] {
        let (server, cert) = server(2099);
        let (client, peer) = duplex(8192);
        let worker = std::thread::spawn(move || {
            let peer = Blocking::new(peer);
            let mut peer = straumr_tls::TlsStream::new(peer, Connection::server(&server)).unwrap();
            let mut heard = Vec::new();
            let end = peer.read_to_end(&mut heard);
            if give_up {
                assert_eq!(end.unwrap_err().kind(), io::ErrorKind::UnexpectedEof);
            } else {
                end.expect("close_notify after flushing the pending record");
            }
            heard
        });
        let full = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stream = Congested {
            inner: Blocking::new(client),
            full: Arc::clone(&full),
        };
        let connector = trusted(&cert).build().unwrap();
        let mut client = connector.connect_blocking("mail.example", stream).unwrap();
        assert!(!client.output_owed());
        full.store(true, SeqCst);
        assert_eq!(client.write(b"QUIT").unwrap(), 4);
        assert!(client.output_owed());
        assert_eq!(
            client.flush().unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        full.store(false, SeqCst);
        if !give_up {
            client.flush().unwrap();
            assert!(!client.output_owed());
        }
        client.close_unless_owed().unwrap();
        drop(client);
        assert_eq!(worker.join().unwrap(), delivered, "give up: {give_up}");
    }
}

#[test]
fn missing_ems_is_distinguishable_and_opt_out_advances_past_server_hello() {
    // TLS 1.2 ServerHello with renegotiation_info and no EMS, then EOF.
    let mut hello = vec![22, 3, 3, 0, 49, 2, 0, 0, 45, 3, 3];
    hello.extend([1; 32]);
    hello.extend([0, 0xc0, 0x2f, 0, 0, 5, 0xff, 1, 0, 1, 0]);
    for required in [true, false] {
        let (client, peer) = duplex(8192);
        let mut peer = Blocking::new(peer);
        peer.write_all(&hello).unwrap();
        peer.1.block_on(peer.0.shutdown()).unwrap();
        let mut builder = private();
        if !required {
            builder = builder.require_extended_master_secret(false);
        }
        let err = builder
            .build()
            .unwrap()
            .connect_blocking("mail.example", Blocking::new(client))
            .unwrap_err();
        assert_eq!(err.is_extended_master_secret_required(), required, "{err}");
        if !required {
            assert_eq!(
                err.source().unwrap().downcast_ref::<tls::Error>(),
                Some(&tls::Error::Truncated)
            );
        }
    }
}

/// Settings can fail on a file that timed out, which says nothing of a peer.
#[test]
fn only_a_handshake_can_have_timed_out() {
    let late = || io::Error::from(io::ErrorKind::TimedOut);
    assert!(TlsError::handshake(late()).is_timeout());
    assert!(!TlsError::config(late()).is_timeout());
    let reset = io::Error::from(io::ErrorKind::ConnectionReset);
    assert!(!TlsError::handshake(reset).is_timeout());
}
