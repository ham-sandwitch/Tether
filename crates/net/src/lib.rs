//! Networking for Tether: device identity, peer store, pairing, QUIC
//! transport with pinned certificates, and mDNS discovery.

pub mod discovery;
pub mod identity;
pub mod pairing;
pub mod store;
pub mod tls;
pub mod transport;

pub use discovery::{local_ipv4s, Discovery, DiscoveryConfig, DiscoveryEvent, DiscoveredPeer, BEACON_PORT};
pub use identity::Identity;
pub use store::{LinkStats, PairedPeer, PeerStore, Permissions, RemotePolicy, Layout, Shortcuts, ViewSize};
pub use transport::{Connector, LanConnector, Node};
