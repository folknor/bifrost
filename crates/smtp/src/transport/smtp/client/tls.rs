use std::fmt::{self, Debug};

pub use bifrost_net_core::tls::TlsVersion;
use bifrost_net_core::tls::{self, TlsConnector, TlsConnectorBuilder};

use crate::transport::smtp::{Error, error};

/// Specifies how to establish a TLS connection.
///
/// Use [`Tls::Wrapper`] or [`Tls::Required`] when connecting to a remote
/// server, and [`Tls::None`] when connecting to a trusted local server.
#[derive(Clone)]
#[non_exhaustive]
#[allow(missing_copy_implementations)]
// pub: users choose plaintext, STARTTLS, required STARTTLS, or wrapper TLS.
pub enum Tls {
    /// Insecure plaintext connection only.
    ///
    /// This option should only be used for trusted local relays. Remote
    /// servers can reject it, and credentials or messages sent over it are
    /// observable on the network.
    None,
    /// Begin with a plaintext connection and attempt to use `STARTTLS` if
    /// available.
    ///
    /// This is kept for compatibility with servers that advertise STARTTLS
    /// opportunistically. Prefer [`Tls::Required`] or [`Tls::Wrapper`] for
    /// authenticated remote SMTP.
    Opportunistic(TlsParameters),
    /// Begin with a plaintext connection and require `STARTTLS` before
    /// transmitting credentials or messages.
    Required(TlsParameters),
    /// Establish a TLS connection immediately.
    Wrapper(TlsParameters),
}

impl Debug for Tls {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self {
            Self::None => f.pad("None"),
            Self::Opportunistic(_) => f.pad("Opportunistic"),
            Self::Required(_) => f.pad("Required"),
            Self::Wrapper(_) => f.pad("Wrapper"),
        }
    }
}

/// Source for the base set of root certificates to trust.
#[allow(missing_copy_implementations)]
#[derive(Clone, Debug, Default)]
#[non_exhaustive]
// pub: users choose platform roots or an explicit custom root set.
pub enum CertificateStore {
    /// Trust the operating system store plus any supplied roots.
    #[default]
    Default,
    /// Do not use any system certificates.
    None,
}

/// Parameters to use for secure clients.
#[derive(Clone)]
// pub: SMTP owns TLS parameters because STARTTLS upgrades raw TCP, not HTTP.
pub struct TlsParameters {
    pub(crate) connector: TlsConnector,
    /// The domain name expected in the server TLS certificate.
    pub(super) domain: String,
}

/// Builder for [`TlsParameters`].
#[derive(Debug, Clone)]
// pub: users configure TLS roots, identity, and validation policy.
pub struct TlsParametersBuilder {
    domain: String,
    connector: TlsConnectorBuilder,
}

impl TlsParametersBuilder {
    /// Creates a new builder for [`TlsParameters`].
    pub fn new(domain: String) -> Self {
        Self {
            domain,
            connector: TlsConnector::builder(),
        }
    }

    /// Set the source for the base set of root certificates to trust.
    pub fn certificate_store(mut self, cert_store: CertificateStore) -> Self {
        self.connector = self
            .connector
            .platform_roots(matches!(cert_store, CertificateStore::Default));
        self
    }

    /// Add a custom root certificate.
    ///
    /// Can be used to safely connect to a server using a self-signed
    /// certificate, for example.
    pub fn add_root_certificate(mut self, cert: Certificate) -> Self {
        self.connector = self.connector.add_root_certificate(cert.0);
        self
    }

    /// Add a client certificate.
    pub fn identify_with(mut self, identity: Identity) -> Self {
        self.connector = self.connector.identity(identity.0);
        self
    }

    /// Controls whether certificates with an invalid hostname are accepted.
    ///
    /// Defaults to `false`.
    ///
    /// You should think very carefully before using this method. If hostname
    /// verification is disabled, any valid certificate, including those from
    /// other sites, is trusted. Windows and macOS require an explicit
    /// root store for this exemption.
    pub fn dangerous_accept_invalid_hostnames(mut self, accept_invalid_hostnames: bool) -> Self {
        self.connector = self
            .connector
            .danger_accept_invalid_hostnames(accept_invalid_hostnames);
        self
    }

    /// Controls which minimum TLS version is allowed.
    ///
    /// Defaults to [`TlsVersion::Tlsv12`].
    pub fn set_min_tls_version(mut self, min_tls_version: TlsVersion) -> Self {
        self.connector = self.connector.min_version(min_tls_version);
        self
    }

    /// Controls whether invalid certificates are accepted.
    ///
    /// Defaults to `false`.
    ///
    /// This should only be used as a last resort, as it accepts self-signed,
    /// wrong-host, and expired certificates.
    pub fn dangerous_accept_invalid_certs(mut self, accept_invalid_certs: bool) -> Self {
        self.connector = self
            .connector
            .danger_accept_invalid_certs(accept_invalid_certs);
        self
    }

    /// Require RFC 7627 by default. Disable only for a legacy TLS 1.2 relay.
    pub fn require_extended_master_secret(mut self, required: bool) -> Self {
        self.connector = self.connector.require_extended_master_secret(required);
        self
    }

    /// Build the local configuration before opening a connection.
    pub fn build(self) -> Result<TlsParameters, Error> {
        let connector = self.connector.build().map_err(error::invalid_input)?;
        Ok(TlsParameters::from_inner(self.domain, connector))
    }
}

impl TlsParameters {
    /// Use the system trust store and TLS 1.2 or newer.
    pub fn new(domain: String) -> Result<Self, Error> {
        TlsParametersBuilder::new(domain).build()
    }

    /// Creates a new [`TlsParameters`] builder.
    pub fn builder(domain: String) -> TlsParametersBuilder {
        TlsParametersBuilder::new(domain)
    }

    /// Share a connector with other protocols on the account.
    pub fn from_inner(domain: String, connector: TlsConnector) -> Self {
        Self { connector, domain }
    }

    pub fn domain(&self) -> &str {
        &self.domain
    }
}

impl From<(String, TlsConnector)> for TlsParameters {
    fn from((domain, connector): (String, TlsConnector)) -> Self {
        Self::from_inner(domain, connector)
    }
}

/// An additional SMTP trust anchor.
#[derive(Clone, Debug)]
pub struct Certificate(tls::RootCertificate);

impl Certificate {
    pub fn from_der(der: Vec<u8>) -> Result<Self, Error> {
        tls::RootCertificate::from_der(&der)
            .map(Self)
            .map_err(error::invalid_input)
    }

    pub fn from_pem(pem: &[u8]) -> Result<Self, Error> {
        tls::RootCertificate::from_pem(pem)
            .map(Self)
            .map_err(error::invalid_input)
    }
}

impl From<tls::RootCertificate> for Certificate {
    fn from(cert: tls::RootCertificate) -> Self {
        Self(cert)
    }
}

/// A certificate chain and matching client key for mutual TLS.
#[derive(Clone, Debug)]
pub struct Identity(tls::Identity);

impl Identity {
    pub fn from_pem(pem: &[u8], key: &[u8]) -> Result<Self, Error> {
        tls::Identity::from_pem(pem, key)
            .map(Self)
            .map_err(error::invalid_input)
    }
}

impl From<tls::Identity> for Identity {
    fn from(identity: tls::Identity) -> Self {
        Self(identity)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tls_parameters_can_wrap_shared_tls_connector() {
        let connector = TlsConnector::builder()
            .platform_roots(false)
            .build()
            .unwrap();
        let parameters = TlsParameters::from(("smtp.example.com".to_owned(), connector));

        assert_eq!(parameters.domain(), "smtp.example.com");
        let config = parameters
            .connector
            .client_config(parameters.domain(), &[])
            .unwrap();
        assert!(config.requires_extended_master_secret());

        let legacy = TlsParameters::builder(parameters.domain().to_owned())
            .certificate_store(CertificateStore::None)
            .require_extended_master_secret(false)
            .build()
            .unwrap();
        let config = legacy
            .connector
            .client_config(legacy.domain(), &[])
            .unwrap();
        assert!(!config.requires_extended_master_secret());
    }
}

#[cfg(test)]
mod configuration_tests {
    use super::*;

    #[test]
    fn malformed_security_material_is_invalid_input() {
        assert!(
            Certificate::from_der(b"invalid".to_vec())
                .unwrap_err()
                .is_invalid_input()
        );
        assert!(
            Certificate::from_pem(b"invalid")
                .unwrap_err()
                .is_invalid_input()
        );
        assert!(
            Identity::from_pem(b"invalid", b"invalid")
                .unwrap_err()
                .is_invalid_input()
        );
    }
}
