//! Ties clipboard, sender and receiver together.
//!
//! - Copied text and images go to all peers right away.
//! - Copied files go to a peer once the pointer moves over to it, so copying
//!   a large file does not start a transfer nobody asked for.
//!
//! Runs on its own threads: hashing and encrypting a large file must not
//! delay mouse and keyboard events.

use std::collections::{HashMap, HashSet};
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::mpsc as std_mpsc;
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver, UnboundedSender};
use tokio::task::JoinSet;

use crate::board::{self, Board, BoardCommand, Content, SystemBoard};
use crate::receive::{next_id, ShareEvent};
use crate::send::Sender;
use crate::server::ShareServer;
use crate::tls::{Authorize, Identity};
use crate::wire::{MAX_IMAGE, MAX_TEXT};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settings {
    /// TCP port to listen on
    pub port: u16,
    pub download_dir: PathBuf,
    /// share the clipboard; files are received either way
    pub clipboard: bool,
}

/// What the engine is doing, for the user interface.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Update {
    /// whether files can be received
    Listening(bool),
    Transfer(Transfer),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Transfer {
    pub id: u64,
    pub incoming: bool,
    /// name of the peer if this computer sends, its fingerprint otherwise
    pub peer: String,
    pub files: u32,
    pub done: u64,
    pub total: u64,
    pub state: TransferState,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransferState {
    Running,
    /// top level files and folders that were received
    Done(Vec<PathBuf>),
    Failed(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Peer {
    /// for messages
    pub name: String,
    /// tried in order
    pub addrs: Vec<SocketAddr>,
    /// who is expected there; any authorized peer if `None`
    pub fingerprint: Option<String>,
}

impl Peer {
    fn ips(&self) -> impl Iterator<Item = IpAddr> + '_ {
        self.addrs.iter().map(|a| a.ip())
    }
}

enum Command {
    Settings(Settings),
    Peers(Vec<Peer>),
    Crossed(Peer),
    Drop(Peer, Vec<PathBuf>),
}

/// Handle to the running engine. Dropping it stops everything
/// and removes partially received files.
pub struct Engine {
    commands: Option<UnboundedSender<Command>>,
    thread: Option<JoinHandle<()>>,
}

impl Engine {
    pub fn start(
        identity: Identity,
        authorize: Authorize,
        settings: Settings,
        updates: UnboundedSender<Update>,
    ) -> io::Result<Self> {
        Self::start_with(identity, authorize, settings, updates, SystemBoard::new)
    }

    fn start_with<B: Board + 'static>(
        identity: Identity,
        authorize: Authorize,
        settings: Settings,
        updates: UnboundedSender<Update>,
        open_board: impl FnOnce() -> Result<B, String> + Send + 'static,
    ) -> io::Result<Self> {
        let sender = Sender::new(&identity, authorize.clone()).map_err(io::Error::other)?;
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("mwb-share")
            .enable_io()
            .enable_time()
            .build()?;

        let (board_tx, board_rx) = std_mpsc::channel();
        let (changed_tx, changed_rx) = unbounded_channel();
        std::thread::Builder::new()
            .name("mwb-clipboard".into())
            .spawn(move || match open_board() {
                Ok(b) => board::run(b, board_rx, changed_tx),
                Err(e) => log::error!("clipboard is not available: {e}"),
            })?;

        let (commands, command_rx) = unbounded_channel();
        let thread = std::thread::Builder::new()
            .name("mwb-share-main".into())
            .spawn(move || {
                let (events_tx, events_rx) = unbounded_channel();
                let (done_tx, done_rx) = unbounded_channel();
                let state = State {
                    identity,
                    authorize,
                    sender,
                    settings,
                    server: None,
                    events_tx,
                    board: board_tx,
                    peers: Vec::new(),
                    current: None,
                    generation: 0,
                    delivered: HashSet::new(),
                    clips: JoinSet::new(),
                    files: JoinSet::new(),
                    done_tx,
                    updates,
                    incoming: HashMap::new(),
                };
                runtime.block_on(state.run(command_rx, changed_rx, events_rx, done_rx));
                // drops running transfers, which removes their partial files
                runtime.shutdown_timeout(Duration::from_secs(2));
            })?;
        Ok(Self {
            commands: Some(commands),
            thread: Some(thread),
        })
    }

    fn send(&self, command: Command) {
        if let Some(commands) = &self.commands {
            let _ = commands.send(command);
        }
    }

    pub fn set_settings(&self, settings: Settings) {
        self.send(Command::Settings(settings));
    }

    /// Everyone who gets copied text and images.
    pub fn set_peers(&self, peers: Vec<Peer>) {
        self.send(Command::Peers(peers));
    }

    /// The pointer moved over to this peer.
    pub fn crossed(&self, peer: Peer) {
        self.send(Command::Crossed(peer));
    }

    /// Files were dropped on this peer.
    pub fn drop_files(&self, peer: Peer, paths: Vec<PathBuf>) {
        self.send(Command::Drop(peer, paths));
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        self.commands.take();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Result of one delivery: generation of the content, target, success.
type Done = (u64, Vec<IpAddr>, bool);

struct State {
    identity: Identity,
    authorize: Authorize,
    sender: Sender,
    settings: Settings,
    server: Option<ShareServer>,
    events_tx: UnboundedSender<ShareEvent>,
    board: std_mpsc::Sender<BoardCommand>,
    peers: Vec<Peer>,
    /// what the user copied last on this computer
    current: Option<Arc<Content>>,
    generation: u64,
    /// who has `current`, or is getting it right now
    delivered: HashSet<IpAddr>,
    clips: JoinSet<()>,
    files: JoinSet<()>,
    done_tx: UnboundedSender<Done>,
    updates: UnboundedSender<Update>,
    incoming: HashMap<u64, Transfer>,
}

impl State {
    async fn run(
        mut self,
        mut commands: UnboundedReceiver<Command>,
        mut changed: UnboundedReceiver<Content>,
        mut events: UnboundedReceiver<ShareEvent>,
        mut done: UnboundedReceiver<Done>,
    ) {
        self.listen().await;
        loop {
            tokio::select! {
                command = commands.recv() => match command {
                    None => return,
                    Some(Command::Settings(settings)) => self.set_settings(settings).await,
                    Some(Command::Peers(peers)) => self.peers = peers,
                    Some(Command::Crossed(peer)) => self.deliver(&peer),
                    Some(Command::Drop(peer, paths)) => self.drop_files(peer, paths),
                },
                Some(content) = changed.recv() => self.copied(content),
                Some(event) = events.recv() => self.received(event),
                Some((generation, ips, ok)) = done.recv() => {
                    if !ok && generation == self.generation {
                        // try again the next time the pointer moves there
                        for ip in ips {
                            self.delivered.remove(&ip);
                        }
                    }
                }
                Some(_) = self.clips.join_next(), if !self.clips.is_empty() => {}
                Some(_) = self.files.join_next(), if !self.files.is_empty() => {}
            }
        }
    }

    async fn set_settings(&mut self, settings: Settings) {
        let restart = settings.port != self.settings.port
            || settings.download_dir != self.settings.download_dir;
        self.settings = settings;
        if restart {
            self.listen().await;
        }
    }

    async fn listen(&mut self) {
        self.server = None;
        let addr = SocketAddr::from(([0, 0, 0, 0], self.settings.port));
        // the previous listener needs a moment to release the port
        for attempt in 0..10 {
            if attempt > 0 {
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
            let server = ShareServer::bind(
                addr,
                &self.identity,
                self.authorize.clone(),
                self.settings.download_dir.clone(),
                self.events_tx.clone(),
            )
            .await;
            match server {
                Ok(server) => {
                    log::info!(
                        "sharing clipboard and files on TCP port {}, received files go to {:?}",
                        server.local_addr.port(),
                        self.settings.download_dir
                    );
                    self.server = Some(server);
                    let _ = self.updates.send(Update::Listening(true));
                    return;
                }
                Err(e) => log::warn!("could not listen on TCP {addr}: {e}"),
            }
        }
        let _ = self.updates.send(Update::Listening(false));
        log::error!("nothing can be received: TCP {addr} is not available");
    }

    /// The user copied something on this computer.
    fn copied(&mut self, content: Content) {
        if !self.settings.clipboard {
            return;
        }
        // an older text must not arrive after this one
        self.clips.abort_all();
        self.generation += 1;
        self.delivered.clear();
        self.current = None;
        let too_large = match &content {
            Content::Text(text) => text.len() as u64 > MAX_TEXT as u64,
            Content::Image { rgba, .. } => rgba.len() as u64 > MAX_IMAGE,
            Content::Files(_) => false,
        };
        if too_large {
            return log::warn!("{content:?} is too large to share");
        }
        let immediately = !matches!(content, Content::Files(_));
        self.current = Some(Arc::new(content));
        if immediately {
            for peer in self.peers.clone() {
                self.deliver(&peer);
            }
        }
    }

    /// Send the current content to a peer that does not have it yet.
    fn deliver(&mut self, peer: &Peer) {
        let Some(content) = self.current.clone().filter(|_| self.settings.clipboard) else {
            return;
        };
        if peer.addrs.is_empty() || peer.ips().any(|ip| self.delivered.contains(&ip)) {
            return;
        }
        self.delivered.extend(peer.ips());
        let sender = self.sender.clone();
        let peer = peer.clone();
        let done = self.done_tx.clone();
        let generation = self.generation;
        let updates = self.updates.clone();
        let set = match *content {
            Content::Files(_) => &mut self.files,
            _ => &mut self.clips,
        };
        set.spawn(async move {
            let result = send(&sender, &peer, &content, false, &updates).await;
            match &result {
                Ok(addr) => log::info!("sent {content:?} to {addr}"),
                Err(e) => log::warn!("could not send {content:?} to {:?}: {e}", peer.addrs),
            }
            let _ = done.send((generation, peer.ips().collect(), result.is_ok()));
        });
    }

    /// The user asked for this, so it does not depend on the clipboard setting.
    fn drop_files(&mut self, peer: Peer, paths: Vec<PathBuf>) {
        let sender = self.sender.clone();
        let updates = self.updates.clone();
        self.files.spawn(async move {
            let files = Content::Files(paths);
            match send(&sender, &peer, &files, true, &updates).await {
                Ok(addr) => log::info!("dropped {files:?} on {addr}"),
                Err(e) => log::warn!("could not drop {files:?} on {:?}: {e}", peer.addrs),
            }
        });
    }

    fn received(&mut self, event: ShareEvent) {
        match event {
            ShareEvent::Text { text, .. } => self.apply(Content::Text(text)),
            ShareEvent::Image { width, height, rgba, .. } => {
                self.apply(Content::Image { width, height, rgba })
            }
            ShareEvent::FilesStarted { id, from, dropped, count, total_bytes } => {
                log::info!("receiving {count} file(s), {total_bytes} bytes");
                if !dropped {
                    let _ = self.board.send(BoardCommand::TransferStarted(id));
                }
                let transfer = Transfer {
                    id,
                    incoming: true,
                    peer: from,
                    files: count,
                    done: 0,
                    total: total_bytes,
                    state: TransferState::Running,
                };
                self.incoming.insert(id, transfer.clone());
                let _ = self.updates.send(Update::Transfer(transfer));
            }
            ShareEvent::Progress { id, done } => {
                if let Some(transfer) = self.incoming.get_mut(&id) {
                    transfer.done = done;
                    let _ = self.updates.send(Update::Transfer(transfer.clone()));
                }
            }
            ShareEvent::FilesReceived { id, roots, paths } => {
                log::info!("received {} file(s) in {:?}", paths.len(), self.settings.download_dir);
                if self.settings.clipboard {
                    let _ = self.board.send(BoardCommand::TransferDone(id, roots.clone()));
                }
                self.ended(id, TransferState::Done(roots));
            }
            ShareEvent::Failed { id, error } => {
                log::warn!("receiving failed: {error}");
                let _ = self.board.send(BoardCommand::TransferFailed(id));
                self.ended(id, TransferState::Failed(error));
            }
        }
    }

    fn ended(&mut self, id: u64, state: TransferState) {
        if let Some(transfer) = self.incoming.remove(&id) {
            let _ = self.updates.send(Update::Transfer(Transfer { state, ..transfer }));
        }
    }

    /// Put content from a peer on the clipboard.
    fn apply(&mut self, content: Content) {
        if !self.settings.clipboard {
            return;
        }
        log::info!("received {content:?}");
        // it replaces what was copied here, which must not be sent anymore
        self.clips.abort_all();
        self.generation += 1;
        self.current = None;
        let _ = self.board.send(BoardCommand::Write(content));
    }
}

/// Try the addresses of a peer in order, returns the one that worked.
async fn send(
    sender: &Sender,
    peer: &Peer,
    content: &Content,
    dropped: bool,
    updates: &UnboundedSender<Update>,
) -> io::Result<SocketAddr> {
    let fingerprint = peer.fingerprint.as_deref();
    let mut transfer = Transfer {
        id: next_id(),
        incoming: false,
        peer: peer.name.clone(),
        files: 0,
        done: 0,
        total: 0,
        state: TransferState::Running,
    };
    let report = |transfer: &Transfer| {
        if matches!(content, Content::Files(_)) {
            let _ = updates.send(Update::Transfer(transfer.clone()));
        }
    };
    let mut last = io::Error::other("no address");
    for &addr in &peer.addrs {
        let result = match content {
            Content::Text(text) => sender.send_text(addr, fingerprint, text).await,
            Content::Image { width, height, rgba } => {
                sender.send_image(addr, fingerprint, *width, *height, rgba).await
            }
            Content::Files(paths) => {
                let mut last = Instant::now();
                let progress = |files, done, total| {
                    if done == 0 || last.elapsed() >= Duration::from_millis(250) {
                        last = Instant::now();
                        (transfer.files, transfer.done, transfer.total) = (files, done, total);
                        report(&transfer);
                    }
                };
                sender.send_files(addr, fingerprint, paths.clone(), dropped, progress).await
            }
        };
        match result {
            Ok(()) => {
                transfer.done = transfer.total;
                transfer.state = TransferState::Done(vec![]);
                report(&transfer);
                return Ok(addr);
            }
            Err(e) => last = e,
        }
    }
    transfer.state = TransferState::Failed(last.to_string());
    report(&transfer);
    Err(last)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::board::fake::FakeBoard;
    use std::time::Instant;

    struct Computer {
        engine: Engine,
        board: FakeBoard,
        dir: tempfile::TempDir,
        peer: Peer,
        updates: UnboundedReceiver<Update>,
    }

    fn identity() -> Identity {
        let ck = rcgen::generate_simple_self_signed(vec!["ignored".to_string()]).unwrap();
        Identity::from_pem(&format!("{}\n{}", ck.cert.pem(), ck.key_pair.serialize_pem())).unwrap()
    }

    fn free_port() -> u16 {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    }

    fn computer(id: &Identity, trusted: &Identity, clipboard: bool) -> Computer {
        let board = FakeBoard::default();
        let dir = tempfile::tempdir().unwrap();
        let port = free_port();
        let settings = Settings {
            port,
            download_dir: dir.path().join("MouseWithoutBorders"),
            clipboard,
        };
        let fp = trusted.fingerprint();
        let b = board.clone();
        let (updates_tx, updates) = unbounded_channel();
        let engine = Engine::start_with(
            id.clone(),
            Arc::new(move |f: &str| f == fp),
            settings,
            updates_tx,
            move || Ok(b),
        )
        .unwrap();
        let peer = Peer {
            addrs: vec![SocketAddr::from(([127, 0, 0, 1], port))],
            fingerprint: Some(id.fingerprint()),
            name: "pc".into(),
        };
        Computer { engine, board, dir, peer, updates }
    }

    /// Two computers that know and trust each other.
    fn office(clipboard_b: bool) -> (Computer, Computer) {
        let (ia, ib) = (identity(), identity());
        let a = computer(&ia, &ib, true);
        let b = computer(&ib, &ia, clipboard_b);
        a.engine.set_peers(vec![b.peer.clone()]);
        b.engine.set_peers(vec![a.peer.clone()]);
        std::thread::sleep(Duration::from_millis(500));
        (a, b)
    }

    fn eventually(what: &str, mut check: impl FnMut() -> bool) {
        let start = Instant::now();
        while !check() {
            assert!(start.elapsed() < Duration::from_secs(10), "never happened: {what}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn text(s: &str) -> Content {
        Content::Text(s.into())
    }

    #[test]
    fn text_and_images_are_shared_in_both_directions() {
        let (a, b) = office(true);
        a.board.copy(text("merhaba"));
        eventually("text a -> b", || b.board.content() == Some(text("merhaba")));
        b.board.copy(text("selam"));
        eventually("text b -> a", || a.board.content() == Some(text("selam")));
        let image = Content::Image { width: 2, height: 1, rgba: vec![1, 2, 3, 255, 5, 6, 7, 255] };
        a.board.copy(image.clone());
        eventually("image a -> b", || b.board.content() == Some(image.clone()));
        // nothing bounces back and forth
        let before = (a.board.0.lock().unwrap().sequence, b.board.0.lock().unwrap().sequence);
        std::thread::sleep(Duration::from_millis(1000));
        let after = (a.board.0.lock().unwrap().sequence, b.board.0.lock().unwrap().sequence);
        assert_eq!(before, after);
    }

    #[test]
    fn files_wait_for_the_pointer_and_are_sent_once() {
        let (mut a, mut b) = office(true);
        let src = tempfile::tempdir().unwrap();
        let file = src.path().join("rapor.txt");
        std::fs::write(&file, b"icerik").unwrap();
        a.board.copy(Content::Files(vec![file]));
        std::thread::sleep(Duration::from_millis(800));
        let downloads = b.dir.path().join("MouseWithoutBorders");
        assert!(!downloads.exists(), "sent before the pointer moved over");

        a.engine.crossed(b.peer.clone());
        let received = downloads.join("rapor.txt");
        eventually("file on the clipboard of b", || {
            b.board.content() == Some(Content::Files(vec![received.clone()]))
        });
        assert_eq!(std::fs::read(&received).unwrap(), b"icerik");
        let last = |updates: &mut UnboundedReceiver<Update>| {
            let mut last = None;
            eventually("end of the transfer is reported", || {
                while let Ok(update) = updates.try_recv() {
                    if let Update::Transfer(t) = update {
                        last = Some(t);
                    }
                }
                last.as_ref().is_some_and(|t| t.state != TransferState::Running)
            });
            last.unwrap()
        };
        let sent = last(&mut a.updates);
        assert_eq!(sent.state, TransferState::Done(vec![]));
        assert_eq!((sent.incoming, sent.files, sent.done, sent.total), (false, 1, 6, 6));
        assert_eq!(sent.peer, "pc");
        let got = last(&mut b.updates);
        assert_eq!((got.incoming, got.files, got.done, got.total), (true, 1, 6, 6));
        assert_eq!(got.state, TransferState::Done(vec![received.clone()]));

        a.engine.crossed(b.peer.clone());
        std::thread::sleep(Duration::from_millis(500));
        assert_eq!(std::fs::read_dir(&downloads).unwrap().count(), 1, "sent twice");
    }

    #[test]
    fn dropped_files_do_not_touch_the_clipboard() {
        // works without a shared clipboard on either side
        let (mut a, b) = office(true);
        let off = |c: &Computer| {
            c.engine.set_settings(Settings {
                port: c.peer.addrs[0].port(),
                download_dir: c.dir.path().join("MouseWithoutBorders"),
                clipboard: false,
            })
        };
        off(&a);
        b.board.copy(text("mine"));
        let src = tempfile::tempdir().unwrap();
        let file = src.path().join("rapor.txt");
        std::fs::write(&file, b"icerik").unwrap();
        a.engine.drop_files(b.peer.clone(), vec![file.clone()]);
        let mut done = false;
        eventually("drop is finished", || {
            while let Ok(update) = a.updates.try_recv() {
                done |= matches!(update, Update::Transfer(t) if t.state == TransferState::Done(vec![]));
            }
            done
        });
        let received = b.dir.path().join("MouseWithoutBorders").join("rapor.txt");
        assert_eq!(std::fs::read(received).unwrap(), b"icerik");
        assert!(file.exists(), "the original is gone");
        std::thread::sleep(Duration::from_millis(500));
        assert_eq!(b.board.content(), Some(text("mine")));
    }

    #[test]
    fn failed_delivery_is_retried_when_the_pointer_moves_over() {
        let (ia, ib) = (identity(), identity());
        let a = computer(&ia, &ib, true);
        let offline = Peer {
            addrs: vec![SocketAddr::from(([127, 0, 0, 1], free_port()))],
            fingerprint: None,
            name: "offline".into(),
        };
        a.engine.set_peers(vec![offline]);
        std::thread::sleep(Duration::from_millis(500));
        a.board.copy(text("later"));
        std::thread::sleep(Duration::from_secs(3));
        let b = computer(&ib, &ia, true);
        std::thread::sleep(Duration::from_millis(300));
        a.engine.crossed(b.peer.clone());
        eventually("retry", || b.board.content() == Some(text("later")));
    }

    #[test]
    fn disabled_clipboard_is_left_alone() {
        let (a, b) = office(false);
        a.board.copy(text("x"));
        std::thread::sleep(Duration::from_millis(800));
        assert_eq!(b.board.content(), None);
        b.board.copy(text("private"));
        std::thread::sleep(Duration::from_millis(800));
        assert_eq!(a.board.content(), Some(text("x")));
    }

    #[test]
    fn port_and_folder_can_be_changed() {
        let (a, mut b) = office(true);
        let port = free_port();
        b.engine.set_settings(Settings {
            port,
            download_dir: b.dir.path().join("other"),
            clipboard: true,
        });
        b.peer.addrs[0].set_port(port);
        std::thread::sleep(Duration::from_millis(500));
        a.engine.set_peers(vec![b.peer.clone()]);
        std::thread::sleep(Duration::from_millis(100));
        a.board.copy(text("new port"));
        eventually("text on the new port", || b.board.content() == Some(text("new port")));
    }
}
