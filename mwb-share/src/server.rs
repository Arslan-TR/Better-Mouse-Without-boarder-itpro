//! TCP listener that accepts authorized peers only.

use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::net::TcpListener;
use tokio::sync::{mpsc::UnboundedSender, Semaphore};
use tokio::task::{JoinHandle, JoinSet};
use tokio::time::timeout;
use tokio_rustls::TlsAcceptor;

use crate::receive::{handle, ShareEvent};
use crate::tls::{self, Authorize, Identity};

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
/// Connections that are still in the TLS handshake (not yet authorized).
const MAX_PENDING: usize = 64;
/// Pending handshakes per source address.
const MAX_PENDING_PER_IP: usize = 4;
/// Authorized transfers running at the same time.
const MAX_TRANSFERS: usize = 4;

pub struct ShareServer {
    pub local_addr: SocketAddr,
    task: JoinHandle<()>,
}

/// Releases a per-IP pending slot when dropped.
struct PendingGuard {
    ip: IpAddr,
    map: Arc<Mutex<HashMap<IpAddr, usize>>>,
}

impl PendingGuard {
    fn acquire(map: &Arc<Mutex<HashMap<IpAddr, usize>>>, ip: IpAddr) -> Option<Self> {
        let mut m = map.lock().expect("lock");
        let n = m.entry(ip).or_insert(0);
        if *n >= MAX_PENDING_PER_IP {
            return None;
        }
        *n += 1;
        Some(Self { ip, map: map.clone() })
    }
}

impl Drop for PendingGuard {
    fn drop(&mut self) {
        let mut m = self.map.lock().expect("lock");
        if let Some(n) = m.get_mut(&self.ip) {
            *n -= 1;
            if *n == 0 {
                m.remove(&self.ip);
            }
        }
    }
}

impl ShareServer {
    pub async fn bind(
        addr: SocketAddr,
        identity: &Identity,
        authorize: Authorize,
        download_dir: PathBuf,
        events: UnboundedSender<ShareEvent>,
    ) -> io::Result<Self> {
        let config = tls::server_config(identity, authorize.clone()).map_err(io::Error::other)?;
        let acceptor = TlsAcceptor::from(config);
        let listener = TcpListener::bind(addr).await?;
        let local_addr = listener.local_addr()?;
        let pending = Arc::new(Semaphore::new(MAX_PENDING));
        let transfers = Arc::new(Semaphore::new(MAX_TRANSFERS));
        let per_ip: Arc<Mutex<HashMap<IpAddr, usize>>> = Default::default();

        let task = tokio::spawn(async move {
            // Connection tasks live in this set: aborting the accept task
            // (stop / drop) drops the set, which aborts every connection.
            let mut conns: JoinSet<()> = JoinSet::new();
            loop {
                let (tcp, peer) = tokio::select! {
                    accepted = listener.accept() => match accepted {
                        Ok(x) => x,
                        Err(e) => {
                            log::warn!("share accept failed: {e}");
                            tokio::time::sleep(Duration::from_millis(200)).await;
                            continue;
                        }
                    },
                    Some(_) = conns.join_next(), if !conns.is_empty() => continue,
                };
                let Ok(pending_permit) = pending.clone().try_acquire_owned() else {
                    log::warn!("share: too many pending connections, dropping {peer}");
                    continue;
                };
                let Some(ip_guard) = PendingGuard::acquire(&per_ip, peer.ip()) else {
                    log::warn!("share: too many pending connections from {}", peer.ip());
                    continue;
                };
                let acceptor = acceptor.clone();
                let dir = download_dir.clone();
                let events = events.clone();
                let transfers = transfers.clone();
                let authorize = authorize.clone();
                conns.spawn(async move {
                    tcp.set_nodelay(true).ok();
                    let tls = match timeout(HANDSHAKE_TIMEOUT, acceptor.accept(tcp)).await {
                        Ok(Ok(s)) => s,
                        Ok(Err(e)) => {
                            log::warn!("share handshake with {peer} failed: {e}");
                            return;
                        }
                        Err(_) => {
                            log::warn!("share handshake with {peer} timed out");
                            return;
                        }
                    };
                    let Some(from) = tls::peer_fingerprint(tls.get_ref().1.peer_certificates()) else {
                        return;
                    };
                    // Defense in depth: check again right before any data is read.
                    if !authorize(&from) {
                        log::warn!("share: {from} is no longer authorized");
                        return;
                    }
                    // Handshake done: free the pre-auth slots, take a transfer slot.
                    drop(ip_guard);
                    drop(pending_permit);
                    let Ok(_slot) = transfers.try_acquire_owned() else {
                        log::warn!("share: too many running transfers, dropping {peer}");
                        return;
                    };
                    if let Err(e) = handle(tls, from, dir, events).await {
                        log::warn!("share from {peer}: {e}");
                    }
                });
            }
        });
        Ok(Self { local_addr, task })
    }

    /// Stops accepting and aborts all running transfers.
    pub fn stop(&self) {
        self.task.abort();
    }
}

impl Drop for ShareServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}
