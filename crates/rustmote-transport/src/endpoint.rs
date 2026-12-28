//! `iroh` 1.x endpoint builder with QUIC datagram budgets, mDNS LAN discovery,
//! relay fallback and direct-address hints.

use std::net::SocketAddr;
use std::time::Duration;

use iroh::endpoint::{Connection, IdleTimeout, QuicTransportConfig, presets};
use iroh::{Endpoint, EndpointAddr, EndpointId, RelayMode, RelayUrl, SecretKey};
use iroh_mdns_address_lookup::MdnsAddressLookup;

use crate::TransportError;
use crate::discovery::{attach_mdns, endpoint_addr_with_hints};

pub const DATAGRAM_SEND_BUFFER_BYTES: usize = 512 * 1024;
pub const DATAGRAM_RECEIVE_BUFFER_BYTES: usize = 1024 * 1024;
pub const KEEP_ALIVE_INTERVAL: Duration = Duration::from_secs(2);
pub const IDLE_TIMEOUT: Duration = Duration::from_secs(10);

/// QUIC transport tuned for video datagrams + reliable control streams.
#[must_use]
pub fn quic_transport_config() -> QuicTransportConfig {
    let idle = IdleTimeout::try_from(IDLE_TIMEOUT).expect("10s fits QUIC idle timeout");
    QuicTransportConfig::builder()
        .datagram_send_buffer_size(DATAGRAM_SEND_BUFFER_BYTES)
        .datagram_receive_buffer_size(Some(DATAGRAM_RECEIVE_BUFFER_BYTES))
        .keep_alive_interval(KEEP_ALIVE_INTERVAL)
        .max_idle_timeout(Some(idle))
        .build()
}

#[derive(Debug, Clone, Default)]
pub enum RelayConfig {
    /// n0 production relays (and n0 DNS/pkarr discovery).
    #[default]
    Default,
    /// LAN-only / offline: no relay servers and no DNS lookup.
    Disabled,
    /// Self-hosted `iroh-relay` URLs; no protocol changes required.
    Custom(Vec<String>),
}

#[derive(Debug, Clone)]
pub struct TransportConfig {
    pub secret_key: Option<SecretKey>,
    pub enable_mdns: bool,
    pub relay: RelayConfig,
    pub quic: QuicTransportConfig,
    pub direct_addr_hints: Vec<SocketAddr>,
}

impl Default for TransportConfig {
    fn default() -> Self {
        Self {
            secret_key: None,
            enable_mdns: true,
            relay: RelayConfig::Default,
            quic: quic_transport_config(),
            direct_addr_hints: Vec::new(),
        }
    }
}

impl TransportConfig {
    /// LAN-only configuration for tests/offline operation: no relay, no DNS.
    #[must_use]
    pub fn lan_only(secret_key: Option<SecretKey>) -> Self {
        Self {
            secret_key,
            enable_mdns: false,
            relay: RelayConfig::Disabled,
            quic: quic_transport_config(),
            direct_addr_hints: Vec::new(),
        }
    }
}

pub struct RustmoteEndpoint {
    endpoint: Endpoint,
    mdns: Option<MdnsAddressLookup>,
}

impl RustmoteEndpoint {
    pub async fn bind(config: TransportConfig) -> Result<Self, TransportError> {
        let mut builder = match &config.relay {
            RelayConfig::Disabled => {
                Endpoint::builder(presets::Minimal).relay_mode(RelayMode::Disabled)
            }
            RelayConfig::Default => Endpoint::builder(presets::N0),
            RelayConfig::Custom(urls) => {
                let mut parsed = Vec::with_capacity(urls.len());
                for raw in urls {
                    let relay: RelayUrl = raw
                        .parse()
                        .map_err(|_| TransportError::InvalidInput("invalid relay URL"))?;
                    parsed.push(relay);
                }
                Endpoint::builder(presets::N0).relay_mode(RelayMode::custom(parsed))
            }
        };
        if let Some(secret_key) = config.secret_key {
            builder = builder.secret_key(secret_key);
        }
        builder = builder.transport_config(config.quic);
        let endpoint = builder.bind().await.map_err(TransportError::from_display)?;
        for addr in &config.direct_addr_hints {
            endpoint.add_external_addr(*addr).await;
        }
        let mdns = if config.enable_mdns {
            match attach_mdns(&endpoint) {
                Ok(mdns) => Some(mdns),
                Err(err) => {
                    endpoint.close().await;
                    return Err(err);
                }
            }
        } else {
            None
        };
        Ok(Self { endpoint, mdns })
    }

    #[must_use]
    pub fn endpoint(&self) -> &Endpoint {
        &self.endpoint
    }

    #[must_use]
    pub fn id(&self) -> EndpointId {
        self.endpoint.id()
    }

    #[must_use]
    pub fn addr(&self) -> EndpointAddr {
        self.endpoint.addr()
    }

    #[must_use]
    pub fn mdns(&self) -> Option<&MdnsAddressLookup> {
        self.mdns.as_ref()
    }

    /// Dial a peer with explicit relay/direct hints (empty hints rely on
    /// mDNS / relay address lookup).
    pub async fn connect_with_hints(
        &self,
        peer: EndpointId,
        relay_url: Option<RelayUrl>,
        direct: &[SocketAddr],
        alpn: &[u8],
    ) -> Result<Connection, TransportError> {
        let addr = endpoint_addr_with_hints(peer, relay_url, direct);
        self.endpoint
            .connect(addr, alpn)
            .await
            .map_err(TransportError::from_display)
    }

    pub async fn close(self) {
        self.endpoint.close().await;
    }
}
