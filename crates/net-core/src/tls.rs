//! Shared TLS policy and stream adapters for mail and HTTP. The caller
//! owns the handshake deadline and must discard the transport on failure.

use std::{
    fmt,
    io::{self, Read, Write},
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
};

use straumr_tls::{
    tls::{self, Config, Connection, ProtocolVersion, RootCertStore, SigningKey},
    x509::{AnyPrivateKey, Certificate, Pkcs8ReadOptions},
};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

/// Minimum protocol version for new connections.
#[derive(Debug, Copy, Clone, Eq, PartialEq, Default)]
#[non_exhaustive]
pub enum TlsVersion {
    #[default]
    Tlsv12,
    Tlsv13,
}

/// Classification independent of the TLS backend.
#[derive(Debug, Copy, Clone, Eq, PartialEq)]
#[non_exhaustive]
pub enum TlsErrorKind {
    /// Invalid local settings, trust material or reference name.
    Configuration,
    /// The peer certificate failed validation.
    Certificate,
    /// Handshake protocol failure or underlying I/O error.
    Handshake,
    /// The TLS 1.2 peer declined RFC 7627.
    ExtendedMasterSecretRequired,
}

/// TLS failures retain the underlying protocol or transport error.
#[derive(Debug, thiserror::Error)]
#[error("TLS {kind:?}: {source}")]
pub struct TlsError {
    kind: TlsErrorKind,
    #[source]
    source: Box<dyn std::error::Error + Send + Sync>,
}

impl TlsError {
    pub fn kind(&self) -> TlsErrorKind {
        self.kind
    }

    pub fn is_configuration(&self) -> bool {
        self.kind == TlsErrorKind::Configuration
    }

    pub fn is_certificate_error(&self) -> bool {
        self.kind == TlsErrorKind::Certificate
    }

    pub fn is_extended_master_secret_required(&self) -> bool {
        self.kind == TlsErrorKind::ExtendedMasterSecretRequired
    }

    fn config(source: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> Self {
        Self {
            kind: TlsErrorKind::Configuration,
            source: source.into(),
        }
    }

    fn protocol(source: tls::Error) -> Self {
        let kind = match source {
            tls::Error::Config(_) => TlsErrorKind::Configuration,
            tls::Error::ExtendedMasterSecretRequired => TlsErrorKind::ExtendedMasterSecretRequired,
            _ if source.is_certificate_error() => TlsErrorKind::Certificate,
            _ => TlsErrorKind::Handshake,
        };
        Self {
            kind,
            source: Box::new(source),
        }
    }

    fn handshake(source: io::Error) -> Self {
        // io::Error::source skips the payload. Keep the typed TLS error
        // directly, and preserve socket errors (including timeouts) intact.
        if let Some(e) = source
            .get_ref()
            .and_then(|e| e.downcast_ref::<tls::Error>())
        {
            return Self::protocol(e.clone());
        }
        Self {
            kind: TlsErrorKind::Handshake,
            source: Box::new(source),
        }
    }
}

/// One trust anchor, validated on import.
#[derive(Clone)]
pub struct RootCertificate(Vec<u8>);

impl fmt::Debug for RootCertificate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("RootCertificate(..)")
    }
}

impl RootCertificate {
    pub fn from_der(der: &[u8]) -> Result<Self, TlsError> {
        RootCertStore::new()
            .add_der(der.to_vec())
            .map_err(TlsError::config)?;
        Ok(Self(der.to_vec()))
    }

    pub fn from_pem(pem: &[u8]) -> Result<Self, TlsError> {
        let cert = Certificate::from_pem(str::from_utf8(pem).map_err(TlsError::config)?)
            .map_err(TlsError::config)?;
        Self::from_der(cert.to_der())
    }
}

/// Client certificate chain with the private key for its leaf.
#[derive(Clone)]
pub struct Identity(Arc<tls::Identity>);

impl fmt::Debug for Identity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Identity(..)")
    }
}

impl Identity {
    /// Leaf-first certificate chain and matching PKCS#8 private key.
    pub fn from_pem(cert_chain: &[u8], key: &[u8]) -> Result<Self, TlsError> {
        let mut certs = Vec::new();
        let mut rest = str::from_utf8(cert_chain).map_err(TlsError::config)?.trim();
        const END: &str = "-----END CERTIFICATE-----";
        while !rest.is_empty() {
            let index = rest
                .find(END)
                .ok_or_else(|| TlsError::config("incomplete certificate"))?;
            let (pem, tail) = rest.split_at(index + END.len());
            let cert = Certificate::from_pem(pem).map_err(TlsError::config)?;
            certs.push(cert.to_der().to_vec());
            rest = tail.trim_start();
        }
        let key = AnyPrivateKey::from_pkcs8_pem(
            str::from_utf8(key).map_err(TlsError::config)?,
            Pkcs8ReadOptions::new(),
        )
        .map_err(TlsError::config)?;
        let key = match key {
            AnyPrivateKey::Rsa(key) => SigningKey::Rsa(key),
            AnyPrivateKey::Ecdsa(key) => SigningKey::Ecdsa(key),
            AnyPrivateKey::Ed25519(key) => SigningKey::Ed25519(key),
            _ => return Err(TlsError::config("unsupported TLS signing key")),
        };
        let id = tls::Identity::new(certs, key);
        id.check_key_matches_leaf().map_err(TlsError::config)?;
        Ok(Self(Arc::new(id)))
    }
}

// A platform verifier always includes SAN matching. Use the additional
// verifier hook with the built-in path validator for the name exemption.
struct ChainOnly(Config);

impl tls::CertificateVerifier for ChainOnly {
    fn verify(&self, peer: &tls::PeerCertificates<'_>) -> Result<(), tls::AlertDescription> {
        self.0
            .verify_server_path(peer.chain.as_slice())
            .map_err(|_| tls::AlertDescription::BadCertificate)
    }
}

/// Account trust, client authentication and protocol policy.
#[derive(Clone, Debug)]
pub struct TlsConnectorBuilder {
    platform: bool,
    roots: Vec<RootCertificate>,
    identity: Option<Identity>,
    invalid_certs: bool,
    invalid_names: bool,
    min: TlsVersion,
    require_ems: bool,
}

impl TlsConnectorBuilder {
    /// Use the OS store by default. Disable for an explicit trust list.
    pub fn platform_roots(mut self, enabled: bool) -> Self {
        self.platform = enabled;
        self
    }

    /// Add a trust anchor. Windows and macOS system trust require a self-issued root.
    pub fn add_root_certificate(mut self, root: RootCertificate) -> Self {
        self.roots.push(root);
        self
    }

    /// Present this identity when the server requests client authentication.
    pub fn identity(mut self, identity: Identity) -> Self {
        self.identity = Some(identity);
        self
    }

    /// Disables all server authentication, including hostname matching.
    pub fn danger_accept_invalid_certs(mut self, enabled: bool) -> Self {
        self.invalid_certs = enabled;
        self
    }

    /// Any server with a trusted chain could impersonate the intended host.
    /// Windows and macOS system trust enforce names and reject this setting.
    pub fn danger_accept_invalid_hostnames(mut self, enabled: bool) -> Self {
        self.invalid_names = enabled;
        self
    }

    /// Require at least this version. Defaults to TLS 1.2.
    pub fn min_version(mut self, min: TlsVersion) -> Self {
        self.min = min;
        self
    }

    /// Disable only for legacy TLS 1.2 peers without RFC 7627.
    pub fn require_extended_master_secret(mut self, required: bool) -> Self {
        self.require_ems = required;
        self
    }

    /// Read roots and validate policy once, before dialing.
    pub fn build(self) -> Result<TlsConnector, TlsError> {
        self.build_with_native_roots(RootCertStore::add_native_roots_reporting)
    }

    fn build_with_native_roots(
        self,
        load_roots: impl FnOnce(&mut RootCertStore) -> straumr_tls::NativeRoots,
    ) -> Result<TlsConnector, TlsError> {
        let mut builder = Config::builder()
            .os_rng()
            .min_version(match self.min {
                TlsVersion::Tlsv12 => ProtocolVersion::TLSv1_2,
                TlsVersion::Tlsv13 => ProtocolVersion::TLSv1_3,
            })
            .require_extended_master_secret(self.require_ems);
        if let Some(id) = self.identity {
            builder = builder.replace_identity(Arc::unwrap_or_clone(id.0));
        }
        if self.invalid_certs {
            builder = builder.dangerously_accept_invalid_certificates();
        } else if self.platform && cfg!(any(windows, target_os = "macos")) {
            if self.invalid_names {
                // SystemTrust delegates to OS policy and straumr checks SAN
                // before that policy runs. Never silently substitute a file
                // bundle that omits enterprise trust and distrust settings.
                return Err(TlsError::config(
                    "platform trust requires hostname verification",
                ));
            }
            let trust =
                straumr_tls::SystemTrust::with_extra_roots(self.roots.into_iter().map(|r| r.0))
                    .map_err(TlsError::config)?;
            builder = builder.system_trust(&trust);
        } else {
            let mut roots = RootCertStore::new();
            if self.platform {
                let native = load_roots(&mut roots);
                // A minimal container often has no CA bundle and only the
                // caller's private root, which is enough to connect. A source
                // the administrator named explicitly must still be readable.
                if let Some(reason) = native.source_error {
                    return Err(TlsError::config(reason));
                }
                if native.loaded == 0 && self.roots.is_empty() {
                    return Err(TlsError::config("no usable platform root certificate"));
                }
            }
            for root in self.roots {
                roots.add_der(root.0).map_err(TlsError::config)?;
            }
            builder = if self.invalid_names {
                let validator = Config::builder()
                    .os_rng()
                    .roots(roots)
                    .build()
                    .map_err(TlsError::config)?;
                builder
                    .dangerously_accept_invalid_certificates()
                    .certificate_verifier(Arc::new(ChainOnly(validator)))
            } else {
                builder.roots(roots)
            };
        }
        Ok(TlsConnector(Arc::new(
            builder.build().map_err(TlsError::config)?,
        )))
    }
}

/// Shared policy for implicit TLS, STARTTLS and HTTP. Clones share trust and keys.
#[derive(Clone)]
pub struct TlsConnector(Arc<Config>);

impl fmt::Debug for TlsConnector {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("TlsConnector(..)")
    }
}

impl TlsConnector {
    /// Use platform trust, TLS 1.2 or newer and mandatory Extended Master Secret.
    pub fn new() -> Result<Self, TlsError> {
        Self::builder().build()
    }

    pub fn builder() -> TlsConnectorBuilder {
        TlsConnectorBuilder {
            platform: true,
            roots: Vec::new(),
            identity: None,
            invalid_certs: false,
            invalid_names: false,
            min: TlsVersion::Tlsv12,
            require_ems: true,
        }
    }

    /// Apply a DNS name or unbracketed IP and the HTTP driver's ALPN offer.
    pub fn client_config(&self, host: &str, alpn: &[&[u8]]) -> Result<Config, TlsError> {
        let name = tls::ReferenceName::parse(host)
            .ok_or_else(|| TlsError::config(tls::ConfigError::InvalidServerName))?;
        let config = self.0.with_server_name(name);
        if alpn.is_empty() {
            return Ok(config);
        }
        config
            .to_builder()
            .alpn(alpn.iter().map(|p| p.to_vec()).collect())
            .build()
            .map_err(TlsError::config)
    }

    fn connection(&self, host: &str) -> Result<Connection, TlsError> {
        Connection::client(&self.client_config(host, &[])?).map_err(TlsError::protocol)
    }

    /// Upgrade a flushed transport. Discard it on cancellation or failure.
    pub async fn connect<S: AsyncRead + AsyncWrite + Unpin>(
        &self,
        host: &str,
        stream: S,
    ) -> Result<TlsStream<S>, TlsError> {
        straumr_tls::TlsStream::new_async(stream, self.connection(host)?)
            .await
            .map(TlsStream)
            .map_err(TlsError::handshake)
    }

    /// Upgrade a flushed blocking stream. The caller sets socket timeouts.
    pub fn connect_blocking<S: Read + Write>(
        &self,
        host: &str,
        stream: S,
    ) -> Result<TlsStream<S>, TlsError> {
        straumr_tls::TlsStream::new(stream, self.connection(host)?)
            .map(TlsStream)
            .map_err(TlsError::handshake)
    }
}

/// An established TLS session over a blocking or Tokio transport.
pub struct TlsStream<S>(straumr_tls::TlsStream<S>);

impl<S> fmt::Debug for TlsStream<S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("TlsStream(..)")
    }
}

impl<S> TlsStream<S> {
    pub fn get_ref(&self) -> &S {
        self.0.get_ref()
    }

    /// Original leaf bytes for SASL channel binding.
    pub fn peer_certificate_der(&self) -> Option<Vec<u8>> {
        self.0
            .connection()
            .peer_certificates()
            .map(|chain| chain.leaf().to_vec())
    }
}

impl<S: Read + Write> TlsStream<S> {
    /// Flush the closing alert on a blocking stream. For Tokio use `shutdown`.
    pub fn close(&mut self) -> io::Result<()> {
        self.0.close()
    }
}

impl<S: Read + Write> Read for TlsStream<S> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.read(buf)
    }
}

impl<S: Read + Write> Write for TlsStream<S> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.write(buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> AsyncRead for TlsStream<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_read(cx, buf)
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> AsyncWrite for TlsStream<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.0).poll_write(cx, buf)
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests;
