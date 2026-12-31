//! Connects the clipboard and file sharing engine to the service.

use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::{Arc, RwLock};

use input_capture::file_drag::{self, FileDrag};
use lan_mouse_ipc::{ClientConfig, ClientState, FrontendEvent, ShareStatus, Transfer, TransferState};
use mwb_share::{Engine, Identity, Peer, Update};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use webrtc_dtls::crypto::Certificate;

use crate::config::Config;

pub(crate) enum ShareEvent {
    /// an unknown device wants to connect
    Unauthorized(String),
    Update(Update),
    /// files are dragged over the edge of the screen
    Drag(FileDrag),
}

pub(crate) struct Share {
    engine: Option<Engine>,
    events: UnboundedReceiver<ShareEvent>,
    // keeps `events` open if there is no engine
    _events_tx: UnboundedSender<ShareEvent>,
    listening: bool,
    authorized: Arc<RwLock<HashMap<String, String>>>,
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
        let (events_tx, events) = unbounded_channel();
        let mut share = Self {
            engine: None,
            events,
            _events_tx: events_tx.clone(),
            listening: false,
            authorized: authorized.clone(),
            connected: HashMap::new(),
            peers: vec![],
        };
        if !config.share_enabled() {
            log::info!("clipboard and file sharing is disabled");
            return share;
        }
        let engine = Identity::from_pem(&cert.serialize_pem())
            .map_err(std::io::Error::other)
            .and_then(|identity| {
                let attempts = events_tx.clone();
                let authorize = Arc::new(move |fp: &str| {
                    let authorized = authorized.read().expect("lock").contains_key(fp);
                    if !authorized {
                        let _ = attempts.send(ShareEvent::Unauthorized(fp.to_owned()));
                    }
                    authorized
                });
                let (updates_tx, mut updates) = unbounded_channel();
                tokio::task::spawn_local(async move {
                    while let Some(update) = updates.recv().await {
                        let _ = events_tx.send(ShareEvent::Update(update));
                    }
                });
                let settings = config.share_settings(config.port());
                Engine::start(identity, authorize, settings, updates_tx)
            });
        match engine {
            Ok(engine) => {
                share.engine = Some(engine);
                let (drags_tx, mut drags) = unbounded_channel();
                file_drag::enable(drags_tx);
                let events = share._events_tx.clone();
                tokio::task::spawn_local(async move {
                    while let Some(drag) = drags.recv().await {
                        let _ = events.send(ShareEvent::Drag(drag));
                    }
                });
            }
            Err(e) => log::error!("clipboard and file sharing is not available: {e}"),
        }
        share
    }

    pub(crate) async fn event(&mut self) -> ShareEvent {
        self.events.recv().await.expect("channel closed")
    }

    pub(crate) fn set_listening(&mut self, listening: bool) {
        self.listening = listening;
    }

    pub(crate) fn status(&self, config: &Config) -> ShareStatus {
        let settings = config.share_settings(0);
        ShareStatus {
            running: self.engine.is_some() && self.listening,
            clipboard: self.engine.is_some() && settings.clipboard,
            download_dir: settings.download_dir,
        }
    }

    pub(crate) fn connected_devices(&self) -> impl Iterator<Item = FrontendEvent> + '_ {
        self.connected
            .iter()
            .map(|(fingerprint, addr)| FrontendEvent::DeviceConnected {
                addr: *addr,
                fingerprint: fingerprint.clone(),
            })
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

    pub(crate) fn drop_on_client(
        &self,
        client: &(ClientConfig, ClientState),
        paths: Vec<PathBuf>,
    ) {
        if let (Some(engine), Some(peer)) = (&self.engine, outgoing(client, &self.connected)) {
            engine.drop_files(peer, paths);
        }
    }

    pub(crate) fn drop_on_incoming(
        &self,
        addr: SocketAddr,
        fingerprint: &str,
        port: u16,
        paths: Vec<PathBuf>,
    ) {
        if let Some(engine) = &self.engine {
            engine.drop_files(self.named_incoming(addr, fingerprint, port), paths);
        }
    }

    fn named_incoming(&self, addr: SocketAddr, fingerprint: &str, port: u16) -> Peer {
        let mut peer = incoming(addr, fingerprint, port);
        peer.name = name_of(fingerprint, &self.authorized.read().expect("lock"));
        peer
    }

    pub(crate) fn crossed_to_incoming(&self, addr: SocketAddr, fingerprint: &str, port: u16) {
        if let Some(engine) = &self.engine {
            engine.crossed(self.named_incoming(addr, fingerprint, port));
        }
    }
}

/// A device this one sends input to. Its port is configured, its fingerprint
/// is only known if it is also connected to this device. Otherwise any
/// authorized device is accepted there, also for dropped files. That gives it nothing new: being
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
        name: config
            .hostname
            .clone()
            .or(state.ips.iter().min().map(|ip| ip.to_string()))
            .unwrap_or_default(),
    })
}

/// Shown until the user picks a better name.
fn name_of(fingerprint: &str, authorized: &HashMap<String, String>) -> String {
    authorized
        .get(fingerprint)
        .filter(|name| !name.trim().is_empty())
        .cloned()
        .unwrap_or_else(|| fingerprint.chars().take(11).collect())
}

pub(crate) fn to_frontend(
    transfer: mwb_share::Transfer,
    authorized: &HashMap<String, String>,
) -> FrontendEvent {
    FrontendEvent::Transfer(Transfer {
        id: transfer.id,
        incoming: transfer.incoming,
        peer: if transfer.incoming {
            name_of(&transfer.peer, authorized)
        } else {
            transfer.peer
        },
        files: transfer.files,
        done_bytes: transfer.done,
        total_bytes: transfer.total,
        state: match transfer.state {
            mwb_share::TransferState::Running => TransferState::Running,
            mwb_share::TransferState::Done(roots) => TransferState::Done(roots),
            mwb_share::TransferState::Failed(error) => TransferState::Failed(error),
        },
    })
}

/// A device that sends input to this one. It connects from a random port,
/// so it is expected to listen on the same port as this device.
fn incoming(addr: SocketAddr, fingerprint: &str, port: u16) -> Peer {
    Peer {
        addrs: vec![SocketAddr::new(addr.ip(), port)],
        fingerprint: Some(fingerprint.to_owned()),
        name: addr.ip().to_string(),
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
                    name: "10.0.0.2".into(),
                },
                Peer {
                    addrs: vec!["10.0.0.9:4242".parse().unwrap()],
                    fingerprint: Some("bb".into()),
                    name: "10.0.0.9".into(),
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
