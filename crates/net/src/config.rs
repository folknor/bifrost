//! Configuration for the shared `Net` HTTP transport.

use std::time::Duration;

/// Default ceiling on a buffered response body: 64 MiB. Chosen to be
/// far above any JSON envelope the protocol crates exchange (the
/// largest realistic one is a JMAP `Email/get` batch with full bodies)
/// and far below a size that threatens the process.
pub const DEFAULT_MAX_BUFFERED_RESPONSE: usize = 64 * 1024 * 1024;

/// Process-wide pool, routing and trust settings.
#[derive(Clone)]
#[non_exhaustive]
pub struct NetConfig {
    /// Optional recorder shared by exchanges on the Net built from this config.
    pub trace_recorder: Option<std::sync::Arc<dyn crate::trace::TraceRecorder>>,
    /// Proxy overrides. None reads the environment at construction
    /// and caches system settings on first use.
    /// Some with empty fields disables proxies.
    pub proxy: Option<crate::proxy::ProxyConfig>,
    /// Deadline for DNS resolution and establishing the TCP/TLS
    /// connection. The driver reports expiry before any
    /// target-request bytes were transmitted.
    pub connect_timeout: Option<Duration>,
    /// Idle eviction timeout for pooled connections. The 60s default keeps
    /// connections warm across a burst of mail opens while releasing sockets
    /// between infrequent background polls, even across many account hosts.
    pub pool_idle_timeout: Duration,
    /// Maximum idle connections kept per host.
    pub pool_max_idle_per_host: usize,
    /// HTTP/2 PING frame interval for keepalive on long-lived
    /// connections.
    pub http2_keep_alive_interval: Duration,
    /// HTTP/2 PING ack timeout before the connection is closed.
    pub http2_keep_alive_timeout: Duration,
    /// TCP-level keepalive probe interval.
    pub tcp_keepalive: Duration,
    /// Extra trusted root certificates added to the platform
    /// trust store. Empty in the default; populated by callers that
    /// pin a private CA.
    pub root_certs: Vec<crate::tls::RootCertificate>,
    /// Test-fixture escape hatch. Production callers must never set
    /// this true.
    pub dangerous_accept_invalid_certs: bool,
    /// Require RFC 7627 for TLS 1.2. Disable only for legacy deployments.
    pub require_extended_master_secret: bool,
}

impl Default for NetConfig {
    fn default() -> Self {
        Self {
            trace_recorder: None,
            proxy: None,
            connect_timeout: Some(Duration::from_secs(10)),
            pool_idle_timeout: Duration::from_secs(60),
            pool_max_idle_per_host: 8,
            http2_keep_alive_interval: Duration::from_secs(30),
            http2_keep_alive_timeout: Duration::from_secs(10),
            tcp_keepalive: Duration::from_secs(60),
            root_certs: Vec::new(),
            dangerous_accept_invalid_certs: false,
            require_extended_master_secret: true,
        }
    }
}

impl NetConfig {
    /// Construct a `NetConfig` with all defaults.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Add a root certificate to the trust store. Returns
    /// `self` for chaining.
    #[must_use]
    pub fn with_root_cert(mut self, cert: crate::tls::RootCertificate) -> Self {
        self.root_certs.push(cert);
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_safe_for_production() {
        let config = NetConfig::default();
        assert!(
            !config.dangerous_accept_invalid_certs,
            "the invalid-cert escape hatch must never default on"
        );
        assert!(config.root_certs.is_empty());
        assert!(config.require_extended_master_secret);
        assert!(
            config.http2_keep_alive_timeout < config.http2_keep_alive_interval,
            "the PING ack deadline must be shorter than the PING interval"
        );
    }
}
