//! `iroh` 1.x endpoint builder with QUIC datagram budgets, mDNS LAN discovery,
//! relay fallback and direct-address hints.

use std::net::SocketAddr;
use std::time::Duration;

use iroh::endpoint::{Connection, IdleTimeout, QuicTransportConfig, presets};
use iroh::{Endpoint, EndpointAddr, EndpointId, RelayMode, RelayUrl, SecretKey};
use iroh_mdns_address_lookup::MdnsAddressLookup;

use crate::{SecretStore, TransportError};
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

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum RelayConfig {
    /// n0 production relays (and n0 DNS/pkarr discovery).
    #[default]
    Default,
    /// LAN-only / offline: no relay servers and no DNS lookup.
    Disabled,
    /// Self-hosted `iroh-relay` URLs; no protocol changes required.
    Custom(Vec<String>),
}

const RELAY_SETTING: &str = "rustmote/relay";

pub(crate) fn parse_relay_url(raw: &str) -> Result<RelayUrl, TransportError> {
    let invalid = TransportError::InvalidInput("expected an HTTPS relay URL without credentials, query or fragment");
    if raw.len() > 2048 || !raw.to_ascii_lowercase().starts_with("https://")
        || raw.contains(|c: char| c.is_whitespace() || c.is_control() || c == '\\')
    {
        return Err(invalid);
    }
    let relay = raw.parse::<RelayUrl>().map_err(|_| TransportError::InvalidInput("invalid relay URL"))?;
    if relay.scheme() != "https" || relay.host().is_none() || !relay.username().is_empty()
        || relay.password().is_some() || relay.query().is_some() || relay.fragment().is_some()
    {
        return Err(invalid);
    }
    Ok(relay)
}

impl RelayConfig {
    /// Empty selects the public default. LAN and private modes never fall back
    /// to public discovery, including after restarting the app.
    pub fn from_setting(value: &str) -> Result<Self, TransportError> {
        match value.trim() {
            "" => Ok(Self::Default),
            "lan" => Ok(Self::Disabled),
            raw => {
                let urls: Vec<_> = raw.split(',').map(|url| url.trim().to_owned()).collect();
                Self::parse_custom(&urls)?;
                Ok(Self::Custom(urls))
            }
        }
    }

    pub fn setting(&self) -> String {
        match self {
            Self::Default => String::new(),
            Self::Disabled => "lan".to_owned(),
            Self::Custom(urls) => urls.join(","),
        }
    }

    pub fn load(store: &dyn SecretStore) -> Result<Self, TransportError> {
        let value = store.load(RELAY_SETTING)?.unwrap_or_default();
        Self::from_setting(std::str::from_utf8(&value)
            .map_err(|_| TransportError::InvalidInput("invalid stored relay"))?)
    }

    pub fn save(&self, store: &dyn SecretStore) -> Result<(), TransportError> {
        if let Self::Custom(urls) = self {
            Self::parse_custom(urls)?;
        }
        if *self == Self::Default {
            return store.delete(RELAY_SETTING);
        }
        store.store(RELAY_SETTING, self.setting().as_bytes())
    }

    fn parse_custom(urls: &[String]) -> Result<Vec<RelayUrl>, TransportError> {
        if urls.is_empty() {
            return Err(TransportError::InvalidInput("a custom relay requires at least one URL"));
        }
        urls.iter().map(|raw| parse_relay_url(raw)).collect()
    }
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
    relay: RelayConfig,
}

impl RustmoteEndpoint {
    pub async fn bind(config: TransportConfig) -> Result<Self, TransportError> {
        let mut builder = match &config.relay {
            RelayConfig::Disabled => {
                Endpoint::builder(presets::Minimal).relay_mode(RelayMode::Disabled)
            }
            RelayConfig::Default => Endpoint::builder(presets::N0),
            RelayConfig::Custom(urls) => {
                let parsed = RelayConfig::parse_custom(urls)?;
                Endpoint::builder(presets::Minimal).relay_mode(RelayMode::custom(parsed))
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
        Ok(Self { endpoint, mdns, relay: config.relay })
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

    /// With private discovery there is no public address book. Seed every
    /// dial with the configured relay(s), even when the peer is known by ID
    /// alone. Ignore relay hints from QR codes in LAN/private mode.
    pub fn peer_addr(&self, peer: EndpointId, relay_hint: Option<RelayUrl>, direct: &[SocketAddr]) -> EndpointAddr {
        let mut addr = endpoint_addr_with_hints(peer, None, direct);
        match &self.relay {
            RelayConfig::Default => {
                if let Some(relay) = relay_hint {
                    addr = addr.with_relay_url(relay);
                }
            }
            RelayConfig::Disabled => {}
            RelayConfig::Custom(urls) => {
                for url in urls {
                    if let Ok(relay) = parse_relay_url(url) {
                        addr = addr.with_relay_url(relay);
                    }
                }
            }
        }
        addr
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
        let addr = self.peer_addr(peer, relay_url, direct);
        self.endpoint
            .connect(addr, alpn)
            .await
            .map_err(TransportError::from_display)
    }

    pub async fn close(self) {
        self.endpoint.close().await;
    }
}
