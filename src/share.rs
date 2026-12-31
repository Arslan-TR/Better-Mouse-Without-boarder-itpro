//! Connects the clipboard and file sharing engine to the service.

use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, RwLock};

use lan_mouse_ipc::{ClientConfig, ClientState};
use mwb_share::{Engine, Identity, Peer};
use webrtc_dtls::crypto::Certificate;

use crate::config::Config;

#[derive(Default)]
pub(crate) struct Share {
    engine: Option<Engine>,
    /// fingerprint => address of the devices that are connected to this one
    connected: HashMap<String, SocketAddr>,
    peers: Vec<Peer>,
}

impl Share {
    /// Mouse and keyboard keep working if this fails.
    pub(crate) fn start(
        config: &Config,
        cert: &Certificate,
        authorized: Arc<RwLock<HashMap<String, String>>>,
    ) -> Self {
        if !config.share_enabled() {
            log::info!("clipboard and file sharing is disabled");
            return Self::default();
        }
        let engine = Identity::from_pem(&cert.serialize_pem())
            .map_err(std::io::Error::other)
            .and_then(|identity| {
                let authorize =
                    Arc::new(move |fp: &str| authorized.read().expect("lock").contains_key(fp));
                Engine::start(identity, authorize, config.share_settings(config.port()))
            });
        match engine {
            Ok(engine) => Self {
                engine: Some(engine),
                ..Default::default()
            },
            Err(e) => {
                log::error!("clipboard and file sharing is not available: {e}");
                Self::default()
            }
        }
    }

    pub(crate) fn update_settings(&self, config: &Config, port: u16) {
        if let Some(engine) = &self.engine {
            engine.set_settings(config.share_settings(port));
        }
    }

    pub(crate) fn connected(&mut self, addr: SocketAddr, fingerprint: String) {
        self.connected.insert(fingerprint, addr);
    }

    pub(crate) fn disconnected(&mut self, addr: SocketAddr) {
        self.connected.retain(|_, a| *a != addr);
    }

    /// Tell the engine who to share with. Cheap if nothing changed.
    pub(crate) fn update_peers<'a>(
        &mut self,
        clients: impl Iterator<Item = &'a (ClientConfig, ClientState)>,
        port: u16,
    ) {
        let Some(engine) = &self.engine else { return };
        let peers = peers(clients, &self.connected, port);
        if peers != self.peers {
            engine.set_peers(peers.clone());
            self.peers = peers;
        }
    }

    pub(crate) fn crossed_to_client(&self, client: &(ClientConfig, ClientState)) {
        if let (Some(engine), Some(peer)) = (&self.engine, outgoing(client, &self.connected)) {
            engine.crossed(peer);
        }
    }

    pub(crate) fn crossed_to_incoming(&self, addr: SocketAddr, fingerprint: &str, port: u16) {
        if let Some(engine) = &self.engine {
            engine.crossed(incoming(addr, fingerprint, port));
        }
    }
}

/// A device this one sends input to. Its port is configured, its fingerprint
/// is only known if it is also connected to this device. Otherwise any
/// authorized device is accepted there. That gives it nothing new: being
/// authorized already means full control over mouse and keyboard here.
fn outgoing(
    (config, state): &(ClientConfig, ClientState),
    connected: &HashMap<String, SocketAddr>,
) -> Option<Peer> {
    let mut ips: Vec<IpAddr> = state.ips.iter().copied().collect();
    // the address in use comes first
    let active = state.active_addr.map(|a| a.ip());
    ips.sort_by_key(|ip| (Some(*ip) != active, *ip));
    let fingerprint = connected
        .iter()
        .find(|(_, addr)| ips.contains(&addr.ip()))
        .map(|(fingerprint, _)| fingerprint.clone());
    (!ips.is_empty()).then(|| Peer {
        addrs: ips
            .into_iter()
            .map(|ip| SocketAddr::new(ip, config.port))
            .collect(),
        fingerprint,
    })
}

/// A device that sends input to this one. It connects from a random port,
/// so it is expected to listen on the same port as this device.
fn incoming(addr: SocketAddr, fingerprint: &str, port: u16) -> Peer {
    Peer {
        addrs: vec![SocketAddr::new(addr.ip(), port)],
        fingerprint: Some(fingerprint.to_owned()),
    }
}

fn peers<'a>(
    clients: impl Iterator<Item = &'a (ClientConfig, ClientState)>,
    connected: &HashMap<String, SocketAddr>,
    port: u16,
) -> Vec<Peer> {
    let mut peers: Vec<Peer> = clients
        .filter(|(_, state)| state.active)
        .filter_map(|client| outgoing(client, connected))
        .collect();
    let known: HashSet<IpAddr> = peers
        .iter()
        .flat_map(|p| p.addrs.iter().map(|a| a.ip()))
        .collect();
    let mut others: Vec<_> = connected
        .iter()
        .filter(|(_, addr)| !known.contains(&addr.ip()))
        .map(|(fingerprint, addr)| incoming(*addr, fingerprint, port))
        .collect();
    others.sort_by_key(|p| p.addrs[0]);
    peers.extend(others);
    peers
}

#[cfg(test)]
mod tests {
    use super::*;

    fn client(ips: &[&str], port: u16, active: bool) -> (ClientConfig, ClientState) {
        let config = ClientConfig {
            port,
            ..Default::default()
        };
        let state = ClientState {
            active,
            ips: ips.iter().map(|ip| ip.parse().unwrap()).collect(),
            ..Default::default()
        };
        (config, state)
    }

    #[test]
    fn configured_and_connected_devices_are_merged() {
        let clients = [
            client(&["10.0.0.2"], 5000, true),
            client(&["10.0.0.3"], 4242, false),
            client(&[], 4242, true),
        ];
        let connected = HashMap::from([
            ("aa".to_owned(), "10.0.0.2:61000".parse().unwrap()),
            ("bb".to_owned(), "10.0.0.9:61001".parse().unwrap()),
        ]);
        let peers = peers(clients.iter(), &connected, 4242);
        assert_eq!(
            peers,
            [
                Peer {
                    addrs: vec!["10.0.0.2:5000".parse().unwrap()],
                    fingerprint: Some("aa".into()),
                },
                Peer {
                    addrs: vec!["10.0.0.9:4242".parse().unwrap()],
                    fingerprint: Some("bb".into()),
                },
            ]
        );
    }

    #[test]
    fn active_address_is_tried_first() {
        let mut c = client(&["10.0.0.2", "10.0.0.3", "10.0.0.4"], 4242, true);
        c.1.active_addr = Some("10.0.0.3:4242".parse().unwrap());
        let peer = outgoing(&c, &HashMap::new()).unwrap();
        assert_eq!(peer.addrs[0].to_string(), "10.0.0.3:4242");
        assert_eq!(peer.fingerprint, None);
    }

    /// The certificate lan-mouse generates has to work for the engine.
    #[test]
    fn dtls_certificate_is_usable() {
        let cert = Certificate::generate_self_signed(["ignored".to_owned()]).unwrap();
        let identity = Identity::from_pem(&cert.serialize_pem()).unwrap();
        assert_eq!(
            identity.fingerprint(),
            crate::crypto::certificate_fingerprint(&cert)
        );
    }
}
