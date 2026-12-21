use crate::connection::{
    ImapConfig, ImapConnection, LeaseHandoff, TlsMode, lifecycle,
    test_support::{read_line, respond, tag_of, tls_peer},
    wire::WireReader,
};
use crate::types::Capability;
use std::time::Duration;

const TIMEOUT: Duration = Duration::from_secs(5);

#[tokio::test]
async fn tls_duplex_starttls_refreshes_capabilities_and_publishes_the_leaf() {
    let (connector, server, der) = tls_peer();
    let (client, mut peer) = tokio::io::duplex(8192);
    let script = async {
        respond(&mut peer, "* OK [CAPABILITY IMAP4rev1 STARTTLS] ready\r\n").await;
        let command = read_line(&mut peer).await;
        assert!(command.ends_with(" STARTTLS\r\n"));
        respond(&mut peer, &format!("{} OK upgrade\r\n", tag_of(&command))).await;
        let mut tls = straumr_tls::TlsStream::new_async(peer, server)
            .await
            .unwrap();
        let command = read_line(&mut tls).await;
        assert!(command.ends_with(" CAPABILITY\r\n"));
        respond(
            &mut tls,
            &format!(
                "* CAPABILITY IMAP4rev1 IDLE\r\n{} OK caps\r\n",
                tag_of(&command)
            ),
        )
        .await;
        tls
    };
    let config = ImapConfig::starttls("mail.test").with_tls_connector(connector.clone());
    let stream = lifecycle::initial_stream(&config, crate::Socket::Right(client))
        .await
        .unwrap();
    let leases = LeaseHandoff::none();
    let setup = ImapConnection::from_wire_reader(
        WireReader::new(stream),
        &config.host,
        config.tls_mode,
        connector,
        TIMEOUT,
        &leases,
    );
    let (result, mut peer) = tokio::join!(setup, script);
    let conn = result.unwrap();
    assert!(conn.is_encrypted());
    assert!(conn.capabilities().contains(&Capability::Idle));
    assert!(!conn.capabilities().contains(&Capability::StartTls));
    let leaf = conn
        .peer_certificate_der(tokio::time::Instant::now() + TIMEOUT)
        .await
        .unwrap();
    assert_eq!(leaf, Some(der));

    let logout = async {
        use tokio::io::AsyncReadExt;

        let command = read_line(&mut peer).await;
        assert!(command.ends_with(" LOGOUT\r\n"));
        respond(
            &mut peer,
            &format!("* BYE bye\r\n{} OK logout\r\n", tag_of(&command)),
        )
        .await;
        // A socket drop without close_notify would be UnexpectedEof.
        assert_eq!(peer.read(&mut [0]).await.unwrap(), 0);
    };
    let (result, ()) = tokio::join!(conn.logout(), logout);
    result.unwrap();
}

#[tokio::test]
async fn tls_duplex_implicit_keeps_the_leaf_and_compressed_io() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let (connector, server, der) = tls_peer();
    let config = ImapConfig::tls("mail.test").with_tls_connector(connector.clone());
    let (client, peer) = tokio::io::duplex(8192);
    let (stream, tls) = tokio::join!(
        lifecycle::initial_stream(&config, crate::Socket::Right(client)),
        straumr_tls::TlsStream::new_async(peer, server)
    );
    let stream = stream.unwrap();
    assert!(stream.written() > 0);
    let mut tls = tls.unwrap();
    respond(
        &mut tls,
        "* PREAUTH [CAPABILITY IMAP4rev1 COMPRESS=DEFLATE] ready\r\n",
    )
    .await;
    let conn = ImapConnection::from_wire_reader(
        WireReader::new(stream),
        &config.host,
        TlsMode::Implicit,
        connector,
        TIMEOUT,
        &LeaseHandoff::none(),
    )
    .await
    .unwrap();
    let script = async {
        let command = read_line(&mut tls).await;
        assert!(command.ends_with(" COMPRESS DEFLATE\r\n"));
        respond(&mut tls, &format!("{} OK compress\r\n", tag_of(&command))).await;
    };
    let (result, ()) = tokio::join!(conn.compress(TIMEOUT), script);
    result.unwrap();
    assert_eq!(
        conn.peer_certificate_der(tokio::time::Instant::now() + TIMEOUT)
            .await
            .unwrap(),
        Some(der)
    );

    let script = async {
        let mut bytes = [0; 128];
        let n = tls.read(&mut bytes).await.unwrap();
        let mut plain = [0; 128];
        let mut inflater = flate2::Decompress::new(false);
        inflater
            .decompress(&bytes[..n], &mut plain, flate2::FlushDecompress::Sync)
            .unwrap();
        let command =
            std::str::from_utf8(&plain[..usize::try_from(inflater.total_out()).unwrap()]).unwrap();
        assert!(command.ends_with(" NOOP\r\n"));
        let response = format!("{} OK noop\r\n", tag_of(command));
        let mut deflater = flate2::Compress::new(flate2::Compression::default(), false);
        deflater
            .compress(response.as_bytes(), &mut bytes, flate2::FlushCompress::Sync)
            .unwrap();
        tls.write_all(&bytes[..usize::try_from(deflater.total_out()).unwrap()])
            .await
            .unwrap();
        tls.flush().await.unwrap();
    };
    let (result, ()) = tokio::join!(conn.noop(TIMEOUT), script);
    result.unwrap();
}

#[tokio::test]
async fn tls_duplex_missing_ems_is_visible_on_the_account_error() {
    use crate::account::error::{ImapErrorContext, into_account_error};
    use bifrost_types::{
        AccountErrorKind, AccountOperation, TransmissionState, TransportErrorKind,
    };
    use tokio::io::AsyncWriteExt;

    // TLS 1.2 ServerHello with renegotiation_info but no RFC 7627 extension.
    let (client, mut peer) = tokio::io::duplex(8192);
    let mut hello = vec![22, 3, 3, 0, 49, 2, 0, 0, 45, 3, 3];
    hello.extend([1; 32]);
    hello.extend([0, 0xc0, 0x2f, 0, 0, 5, 0xff, 1, 0, 1, 0]);
    peer.write_all(&hello).await.unwrap();
    peer.shutdown().await.unwrap();
    let connector = crate::tls::TlsConnector::builder()
        .platform_roots(false)
        .build()
        .unwrap();
    let config = ImapConfig::tls("mail.test").with_tls_connector(connector);
    let Err(err) = lifecycle::initial_stream(&config, crate::Socket::Right(client)).await else {
        panic!("accepted a TLS 1.2 server without extended master secret");
    };
    assert_eq!(err.attempt(), Some(TransmissionState::Unsent));
    let error = into_account_error(
        err,
        ImapErrorContext::operation(AccountOperation::SyncChanges),
    );
    assert_eq!(
        error.kind(),
        &AccountErrorKind::Transport(TransportErrorKind::Network)
    );
    assert!(error.recovery().is_retryable());
    assert_eq!(
        error.telemetry_fields().native_code,
        Some("TLS_EXTENDED_MASTER_SECRET_REQUIRED")
    );
}
