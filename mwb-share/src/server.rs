//! TCP listener that accepts authorized peers only.

use std::io;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use tokio::net::TcpListener;
use tokio::sync::{mpsc::UnboundedSender, Semaphore};
use tokio::task::JoinHandle;
use tokio::time::timeout;
use tokio_rustls::TlsAcceptor;

use crate::receive::{handle, ShareEvent};
use crate::tls::{self, Authorize, Identity};

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_CONNECTIONS: usize = 4;

pub struct ShareServer {
    pub local_addr: SocketAddr,
    task: JoinHandle<()>,
}

impl ShareServer {
    pub async fn bind(
        addr: SocketAddr,
        identity: &Identity,
        authorize: Authorize,
        download_dir: PathBuf,
        events: UnboundedSender<ShareEvent>,
    ) -> io::Result<Self> {
        let config = tls::server_config(identity, authorize).map_err(io::Error::other)?;
        let acceptor = TlsAcceptor::from(config);
        let listener = TcpListener::bind(addr).await?;
        let local_addr = listener.local_addr()?;
        let limit = Arc::new(Semaphore::new(MAX_CONNECTIONS));
        let task = tokio::spawn(async move {
            loop {
                let (tcp, peer) = match listener.accept().await {
                    Ok(x) => x,
                    Err(e) => {
                        log::warn!("share accept failed: {e}");
                        tokio::time::sleep(Duration::from_millis(200)).await;
                        continue;
                    }
                };
                let Ok(permit) = limit.clone().try_acquire_owned() else {
                    log::warn!("share: too many connections, dropping {peer}");
                    continue;
                };
                let acceptor = acceptor.clone();
                let dir = download_dir.clone();
                let events = events.clone();
                tokio::spawn(async move {
                    let _permit = permit;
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
                    if let Err(e) = handle(tls, from, dir, events).await {
                        log::warn!("share from {peer}: {e}");
                    }
                });
            }
        });
        Ok(Self { local_addr, task })
    }

    pub fn stop(&self) {
        self.task.abort();
    }
}

impl Drop for ShareServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}
