//! Blocking TLS over an in-memory socket with controllable backpressure.
use super::*;
use crate::transport::smtp::{Certificate, CertificateStore, TlsVersion};
use std::sync::{Arc, Mutex};
use straumr_tls::{
    straumr_crypto::ec::{CurveId, EcdsaPrivateKey},
    tls::{Connection, Identity, ServerConfig, ServerPolicy, SigningKey},
    x509::{CertSigner, DistinguishedName, Time, Validity},
};
use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream};

pub(in super::super) fn endpoints() -> (ServerConfig, TlsParameters, straumr_tls::x509::Certificate)
{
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

// Keep the TLS variant and all of its dispatch in NetworkStream. Only the
// socket below TLS changes in unit tests.
pub(super) trait Socket: Read + Write + Send + Sync {
    fn set_read_timeout(&self, timeout: Option<Duration>) -> io::Result<()>;
    fn set_write_timeout(&self, timeout: Option<Duration>) -> io::Result<()>;
    fn set_nonblocking(&self, enabled: bool) -> io::Result<()>;
    fn shutdown(&self, how: Shutdown) -> io::Result<()>;
}

impl Socket for TcpStream {
    fn set_read_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        TcpStream::set_read_timeout(self, timeout)
    }
    fn set_write_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        TcpStream::set_write_timeout(self, timeout)
    }
    fn set_nonblocking(&self, enabled: bool) -> io::Result<()> {
        TcpStream::set_nonblocking(self, enabled)
    }
    fn shutdown(&self, how: Shutdown) -> io::Result<()> {
        TcpStream::shutdown(self, how)
    }
}

#[derive(Default)]
struct State {
    full: bool,
    nonblocking: bool,
    shutdown: Option<Shutdown>,
    arms: Vec<Option<Duration>>,
}

struct Pipe(DuplexStream, Arc<Mutex<State>>);

impl Pipe {
    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.1.lock().expect("test socket state")
    }
}

impl Read for Pipe {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        tokio::runtime::Handle::current().block_on(self.0.read(buf))
    }
}

impl Write for Pipe {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.state().full {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        tokio::runtime::Handle::current().block_on(self.0.write(buf))
    }

    fn flush(&mut self) -> io::Result<()> {
        tokio::runtime::Handle::current().block_on(self.0.flush())
    }
}

impl Socket for Pipe {
    fn set_read_timeout(&self, _: Option<Duration>) -> io::Result<()> {
        Ok(())
    }
    fn set_write_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        self.state().arms.push(timeout);
        Ok(())
    }
    fn set_nonblocking(&self, enabled: bool) -> io::Result<()> {
        self.state().nonblocking = enabled;
        Ok(())
    }
    fn shutdown(&self, how: Shutdown) -> io::Result<()> {
        let mut state = self.state();
        assert!(state.nonblocking);
        state.shutdown = Some(how);
        Ok(())
    }
}

#[tokio::test]
async fn blocking_tls_flush_and_shutdown_respect_pending_output() {
    use ceiling::within_blocking_send_ceiling;
    use std::time::Instant;

    const END: &[u8] = b"\r\n.\r\n";
    for give_up in [true, false] {
        let (server, tls, _) = endpoints();
        let (client, peer) = tokio::io::duplex(8192);
        let worker = tokio::task::spawn_blocking(move || {
            let state = Arc::new(Mutex::new(State::default()));
            let socket: TlsSocket = Box::new(Pipe(client, Arc::clone(&state)));
            let tls = NetworkStream::upgrade_tls_impl(socket, &tls).unwrap();
            let mut stream = NetworkStream::new(InnerNetworkStream::Tls(Box::new(tls)));

            state.lock().unwrap().full = true;
            stream.write_all(END).unwrap();
            assert!(stream.output_owed());
            state.lock().unwrap().full = false;
            let expired = within_blocking_send_ceiling(Some(Instant::now()), || stream.flush());
            assert_eq!(expired.unwrap_err().kind(), io::ErrorKind::TimedOut);

            // The socket has room again. Only an explicit flush may send the
            // end of DATA. Shutdown after a timeout must leave it unsent.
            if !give_up {
                let budget = Duration::from_secs(10);
                within_blocking_send_ceiling(Some(Instant::now() + budget), || stream.flush())
                    .unwrap();
                assert!(!stream.output_owed());
                assert!(matches!(state.lock().unwrap().arms.as_slice(),
                    [Some(left), None] if !left.is_zero() && *left <= budget));
                within_blocking_send_ceiling(Some(Instant::now()), || stream.flush()).unwrap();
            }
            stream.shutdown(Shutdown::Both).unwrap();
            assert_eq!(state.lock().unwrap().shutdown, Some(Shutdown::Both));
        });
        let mut peer = straumr_tls::TlsStream::new_async(peer, Connection::server(&server))
            .await
            .unwrap();
        let mut heard = Vec::new();
        let end = peer.read_to_end(&mut heard).await;
        worker.await.unwrap();
        if give_up {
            assert!(heard.is_empty());
            assert_eq!(end.unwrap_err().kind(), io::ErrorKind::UnexpectedEof);
        } else {
            end.expect("close_notify");
            assert_eq!(heard, END);
        }
    }
}
