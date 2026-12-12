//! Networking for Tether: device identity, peer store, pairing, QUIC
//! transport with pinned certificates, and mDNS discovery.

pub mod discovery;
pub mod identity;
pub mod pairing;
pub mod store;
pub mod tls;
pub mod transport;

pub use discovery::{Discovery, DiscoveryEvent, DiscoveredPeer};
pub use identity::Identity;
pub use store::{PairedPeer, PeerStore, Permissions, RemotePolicy};
pub use transport::{Connector, LanConnector, Node};
