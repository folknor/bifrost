use super::*;
use std::error::Error as _;
use straumr_tls::{
    ec::{BoxedEcdsaPrivateKey, CurveId},
    x509::{CertSigner, DistinguishedName, Time, Validity},
};
use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream, duplex};

fn leaf(seed: u8, until: u64) -> (BoxedEcdsaPrivateKey, Certificate) {
    let key = BoxedEcdsaPrivateKey::from_bytes(CurveId::P256, &[seed; 32]).unwrap();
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

fn server(until: u64) -> (Config, Certificate) {
    let (key, cert) = leaf(1, until);
    let config = Config::builder()
        .os_rng()
        .identity(vec![cert.to_der().to_vec()], SigningKey::Ecdsa(key))
        .build()
        .unwrap();
    (config, cert)
}

fn private() -> TlsConnectorBuilder {
    TlsConnector::builder().platform_roots(false)
}

fn trusted(cert: &Certificate) -> TlsConnectorBuilder {
    private().add_root_certificate(RootCertificate::from_der(cert.to_der()).unwrap())
}

async fn pair(
    config: &Config,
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
        straumr_tls::TlsStream::new_async(server, Connection::server(config).unwrap())
    );
    Ok((client?, server.expect("server handshake")))
}

#[cfg(not(any(windows, target_os = "macos")))]
#[test]
fn platform_roots_allow_a_missing_bundle_but_not_an_unreadable_override() {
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
        .verify_server_path(&[cert.to_der().to_vec()])
        .unwrap();

    for source in ["SSL_CERT_FILE", "SSL_CERT_DIR"] {
        let error = builder
            .clone()
            .build_with_native_roots(|roots| {
                let mut report = empty(roots);
                report.source_error = Some(format!("unreadable {source}"));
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
}

#[tokio::test]
async fn tls13_minimum_refuses_tls12_and_default_accepts_it() {
    let (server, cert) = server(2099);
    let legacy = server
        .to_builder()
        .max_version(ProtocolVersion::TLSv1_2)
        .build()
        .unwrap();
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
    let ca_key = BoxedEcdsaPrivateKey::from_bytes(CurveId::P256, &[2; 32]).unwrap();
    let signer = CertSigner::Ecdsa(&ca_key);
    let ca = Certificate::self_signed_general(&signer, &issuer, &validity, 2, true, &[]).unwrap();
    let key = BoxedEcdsaPrivateKey::from_bytes(CurveId::P256, &[3; 32]).unwrap();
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
        .client_auth(tls::ClientAuth::new(roots, true))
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
            straumr_tls::TlsStream::new(Blocking::new(peer), Connection::server(&server).unwrap())
                .unwrap();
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
