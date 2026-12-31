//! What the user interface knows about the service, built from its events.

use std::collections::{BTreeMap, HashMap};
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;

use lan_mouse_ipc::{
    ClientConfig, ClientHandle, ClientState, FrontendEvent, Position, ShareStatus, Status,
    Transfer, TransferState,
};

/// Anyone in the network can cause these, do not let them pile up.
const MAX_PENDING: usize = 5;
const MAX_TRANSFERS: usize = 5;

#[derive(Default)]
pub struct Model {
    pub connected: bool,
    pub clients: BTreeMap<ClientHandle, (ClientConfig, ClientState)>,
    /// fingerprint => name
    pub authorized: BTreeMap<String, String>,
    /// devices that control this one right now
    pub incoming: HashMap<SocketAddr, String>,
    /// fingerprints that wait for a decision, oldest first
    pub pending: Vec<String>,
    pub fingerprint: String,
    pub share: Option<ShareStatus>,
    /// oldest first
    pub transfers: Vec<Transfer>,
    pub capture: Option<Status>,
    pub emulation: Option<Status>,
    pub error: Option<String>,
}

/// Something the user should be told about.
#[derive(Debug, PartialEq, Eq)]
pub enum Notice {
    Received {
        peer: String,
        files: u32,
        roots: Vec<PathBuf>,
    },
    TransferFailed {
        peer: String,
        incoming: bool,
    },
    /// a device that is not authorized wants to connect
    Attempt,
}

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum Link {
    Off,
    NoAddress,
    NotYet,
    Connected,
}

impl Model {
    pub fn disconnected(&mut self) {
        *self = Self::default();
    }

    pub fn apply(&mut self, event: FrontendEvent) -> Option<Notice> {
        self.connected = true;
        match event {
            FrontendEvent::Created(handle, config, state)
            | FrontendEvent::State(handle, config, state) => {
                self.clients.insert(handle, (config, state));
            }
            FrontendEvent::Deleted(handle) | FrontendEvent::NoSuchClient(handle) => {
                self.clients.remove(&handle);
            }
            FrontendEvent::Enumerate(clients) => {
                self.clients = clients.into_iter().map(|(h, c, s)| (h, (c, s))).collect();
            }
            FrontendEvent::AuthorizedUpdated(keys) => {
                self.pending.retain(|fp| !keys.contains_key(fp));
                self.authorized = keys.into_iter().collect();
            }
            FrontendEvent::PublicKeyFingerprint(fingerprint) => self.fingerprint = fingerprint,
            FrontendEvent::DeviceConnected { addr, fingerprint } => {
                self.incoming.retain(|_, fp| *fp != fingerprint);
                self.incoming.insert(addr, fingerprint);
            }
            FrontendEvent::IncomingDisconnected(addr) => {
                self.incoming.remove(&addr);
            }
            FrontendEvent::ConnectionAttempt { fingerprint } => {
                let known = self.authorized.contains_key(&fingerprint)
                    || self.pending.contains(&fingerprint)
                    || fingerprint == self.fingerprint;
                if !known && self.pending.len() < MAX_PENDING {
                    self.pending.push(fingerprint);
                    return Some(Notice::Attempt);
                }
            }
            FrontendEvent::ShareStatus(status) => self.share = Some(status),
            FrontendEvent::Transfer(transfer) => return self.transfer(transfer),
            FrontendEvent::CaptureStatus(status) => self.capture = Some(status),
            FrontendEvent::EmulationStatus(status) => self.emulation = Some(status),
            FrontendEvent::PortChanged(_, error) => {
                if error.is_some() {
                    self.error = error;
                }
            }
            FrontendEvent::Error(error) => self.error = Some(error),
            FrontendEvent::DeviceEntered { .. } => {}
        }
        None
    }

    fn transfer(&mut self, transfer: Transfer) -> Option<Notice> {
        let notice = match &transfer.state {
            TransferState::Running => None,
            TransferState::Done(roots) => transfer.incoming.then(|| Notice::Received {
                peer: transfer.peer.clone(),
                files: transfer.files,
                roots: roots.clone(),
            }),
            TransferState::Failed(_) => Some(Notice::TransferFailed {
                peer: transfer.peer.clone(),
                incoming: transfer.incoming,
            }),
        };
        match self.transfers.iter_mut().find(|t| t.id == transfer.id) {
            Some(known) => *known = transfer,
            None => self.transfers.push(transfer),
        }
        // forget old ones, but never one that is still running
        while self.transfers.len() > MAX_TRANSFERS {
            let ended = |t: &Transfer| t.state != TransferState::Running;
            match self.transfers.iter().position(ended) {
                Some(i) => self.transfers.remove(i),
                None => break,
            };
        }
        notice
    }

    pub fn running_transfer(&self) -> Option<&Transfer> {
        self.transfers
            .iter()
            .rev()
            .find(|t| t.state == TransferState::Running)
    }

    /// Names of the devices this one is connected to, in either direction.
    pub fn connected_names(&self) -> Vec<String> {
        let mut ips: Vec<IpAddr> = vec![];
        let mut names = vec![];
        for client in self.clients.values().filter(|c| link(&c.1) == Link::Connected) {
            ips.extend(client.1.ips.iter());
            ips.extend(client.1.active_addr.map(|a| a.ip()));
            names.push(client_name(client));
        }
        for (addr, fingerprint) in &self.incoming {
            if !ips.contains(&addr.ip()) {
                names.push(self.device_name(fingerprint));
            }
        }
        names.sort();
        names.dedup();
        names
    }

    pub fn device_name(&self, fingerprint: &str) -> String {
        match self.authorized.get(fingerprint).map(|n| n.trim()) {
            Some(name) if !name.is_empty() => name.to_owned(),
            _ => short_code(fingerprint),
        }
    }

    /// The device that uses this side of the screen.
    pub fn occupied(&self, pos: Position) -> Option<String> {
        self.clients
            .values()
            .find(|(c, s)| s.active && c.pos == pos)
            .map(client_name)
    }
}

pub fn client_name((config, state): &(ClientConfig, ClientState)) -> String {
    let ip = || {
        let ips = config.fix_ips.iter().chain(&state.ips);
        ips.min().map(|ip| ip.to_string())
    };
    config
        .hostname
        .clone()
        .filter(|h| !h.is_empty())
        .or_else(ip)
        .unwrap_or_else(|| "?".into())
}

pub fn link(state: &ClientState) -> Link {
    if !state.active {
        Link::Off
    } else if state.active_addr.is_some() && state.alive {
        Link::Connected
    } else if state.ips.is_empty() && !state.resolving {
        Link::NoAddress
    } else {
        Link::NotYet
    }
}

pub fn percent(transfer: &Transfer) -> u8 {
    match transfer.total_bytes {
        0 => 0,
        total => (transfer.done_bytes as u128 * 100 / total as u128).min(100) as u8,
    }
}

/// Enough to recognize a device in a list, not enough to verify it.
pub fn short_code(fingerprint: &str) -> String {
    fingerprint.chars().take(11).collect()
}

/// What the user typed as address of another computer.
pub fn parse_address(input: &str) -> Option<(Option<String>, Vec<IpAddr>)> {
    let input = input.trim().trim_start_matches('\\');
    if let Ok(ip) = input.parse::<IpAddr>() {
        return Some((None, vec![ip]));
    }
    let valid = !input.is_empty()
        && input.len() <= 253
        // most likely an incomplete IP address
        && !input.chars().all(|c| c.is_ascii_digit() || c == '.')
        && input
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '-' | '.' | '_'));
    valid.then(|| (Some(input.to_owned()), vec![]))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn transfer(id: u64, incoming: bool, state: TransferState) -> FrontendEvent {
        FrontendEvent::Transfer(Transfer {
            id,
            incoming,
            peer: "pc".into(),
            files: 2,
            done_bytes: 50,
            total_bytes: 200,
            state,
        })
    }

    fn attempt(fingerprint: &str) -> FrontendEvent {
        FrontendEvent::ConnectionAttempt {
            fingerprint: fingerprint.into(),
        }
    }

    #[test]
    fn attempts_are_reported_once_and_limited() {
        let mut m = Model::default();
        assert_eq!(m.apply(attempt("aa")), Some(Notice::Attempt));
        assert_eq!(m.apply(attempt("aa")), None);
        for i in 0..20 {
            m.apply(attempt(&i.to_string()));
        }
        assert_eq!(m.pending.len(), MAX_PENDING);
        m.apply(FrontendEvent::AuthorizedUpdated(HashMap::from([(
            "aa".into(),
            "pc".into(),
        )])));
        assert!(!m.pending.contains(&"aa".to_owned()));
        assert_eq!(m.apply(attempt("aa")), None);
    }

    #[test]
    fn only_the_receiver_is_notified_about_success() {
        let mut m = Model::default();
        assert_eq!(m.apply(transfer(1, true, TransferState::Running)), None);
        assert_eq!(percent(m.running_transfer().unwrap()), 25);
        let done = m.apply(transfer(1, true, TransferState::Done(vec!["a".into()])));
        assert!(matches!(done, Some(Notice::Received { files: 2, .. })));
        assert!(m.running_transfer().is_none());
        assert_eq!(m.apply(transfer(2, false, TransferState::Done(vec![]))), None);
        let failed = m.apply(transfer(3, false, TransferState::Failed("x".into())));
        assert!(matches!(failed, Some(Notice::TransferFailed { .. })));
        assert_eq!(m.transfers.len(), 3);
    }

    #[test]
    fn running_transfers_are_not_forgotten() {
        let mut m = Model::default();
        m.apply(transfer(0, true, TransferState::Running));
        for id in 1..20 {
            m.apply(transfer(id, true, TransferState::Done(vec![])));
        }
        assert_eq!(m.transfers.len(), MAX_TRANSFERS);
        assert_eq!(m.running_transfer().unwrap().id, 0);
    }

    #[test]
    fn a_device_connected_both_ways_is_listed_once() {
        let mut m = Model::default();
        let config = ClientConfig {
            hostname: Some("OFIS".into()),
            ..Default::default()
        };
        let state = ClientState {
            active: true,
            alive: true,
            active_addr: Some("10.0.0.2:4242".parse().unwrap()),
            ..Default::default()
        };
        m.apply(FrontendEvent::Created(1, config, state));
        for (addr, fp) in [("10.0.0.2:50000", "aa"), ("10.0.0.3:50000", "bb:cc:dd:ee:ff")] {
            m.apply(FrontendEvent::DeviceConnected {
                addr: addr.parse().unwrap(),
                fingerprint: fp.into(),
            });
        }
        assert_eq!(m.connected_names(), ["OFIS", "bb:cc:dd:ee"]);
        assert_eq!(m.occupied(Position::Left), Some("OFIS".into()));
        assert_eq!(m.occupied(Position::Right), None);
    }

    #[test]
    fn addresses() {
        assert_eq!(
            parse_address(" 192.168.1.20 "),
            Some((None, vec!["192.168.1.20".parse().unwrap()]))
        );
        assert_eq!(parse_address("OFIS-PC"), Some((Some("OFIS-PC".into()), vec![])));
        assert_eq!(parse_address("\\\\OFIS-PC"), Some((Some("OFIS-PC".into()), vec![])));
        for bad in ["", "  ", "192.168.1", "300.1.1.1", "a b", "http://x"] {
            assert_eq!(parse_address(bad), None, "{bad:?}");
        }
    }
}
