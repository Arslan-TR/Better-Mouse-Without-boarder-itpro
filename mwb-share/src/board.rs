//! Clipboard access. One OS thread owns the clipboard: it watches for local
//! changes and applies what peers sent, without echoing it back to them.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::Duration;

use sha2::{Digest, Sha256};
use tokio::sync::mpsc::UnboundedSender;

const POLL: Duration = Duration::from_millis(200);

#[derive(Clone, PartialEq, Eq)]
pub enum Content {
    Text(String),
    Image { width: u32, height: u32, rgba: Vec<u8> },
    Files(Vec<PathBuf>),
}

/// Never print clipboard contents, they end up in log files.
impl std::fmt::Debug for Content {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Content::Text(t) => write!(f, "text ({} bytes)", t.len()),
            Content::Image { width, height, .. } => write!(f, "image ({width}x{height})"),
            Content::Files(p) => write!(f, "{} file(s)", p.len()),
        }
    }
}

impl Content {
    fn digest(&self) -> [u8; 32] {
        let mut h = Sha256::new();
        match self {
            Content::Text(t) => {
                h.update([1]);
                h.update(t);
            }
            Content::Image { width, height, rgba } => {
                h.update([2]);
                h.update(width.to_be_bytes());
                h.update(height.to_be_bytes());
                h.update(rgba);
            }
            Content::Files(paths) => {
                h.update([3]);
                for p in paths {
                    h.update(p.as_os_str().as_encoded_bytes());
                    h.update([0]);
                }
            }
        }
        h.finalize().into()
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum ReadError {
    /// another program has the clipboard open, try again
    Busy,
    /// nothing that can or may be shared
    Nothing,
}

pub trait Board {
    /// Changes whenever the clipboard does. `None` if the platform can not tell.
    fn sequence(&mut self) -> Option<u64>;
    fn read(&mut self) -> Result<Content, ReadError>;
    fn write(&mut self, content: &Content) -> Result<(), String>;
}

pub enum BoardCommand {
    Write(Content),
    /// a file transfer started
    TransferStarted(u64),
    /// ... and finished: offer the files, unless the clipboard was used meanwhile
    TransferDone(u64, Vec<PathBuf>),
    /// ... or failed
    TransferFailed(u64),
}

struct Watcher<B> {
    board: B,
    sequence: Option<u64>,
    /// digest of what is known to be on the clipboard
    known: Option<[u8; 32]>,
    /// counts clipboard changes, local and remote
    changes: u64,
    /// id => value of `changes` when it started
    transfers: HashMap<u64, u64>,
}

impl<B: Board> Watcher<B> {
    fn new(mut board: B) -> Self {
        // what is on the clipboard at startup is not shared
        let sequence = board.sequence();
        let known = match sequence {
            Some(_) => None,
            None => board.read().ok().map(|c| c.digest()),
        };
        Self {
            board,
            sequence,
            known,
            changes: 0,
            transfers: HashMap::new(),
        }
    }

    /// Returns the new content if the user copied something.
    fn poll(&mut self) -> Option<Content> {
        let sequence = self.board.sequence();
        if sequence.is_some() && sequence == self.sequence {
            return None;
        }
        let content = match self.board.read() {
            Err(ReadError::Busy) => return None, // sequence unchanged => retried
            Err(ReadError::Nothing) => {
                if sequence.is_some() {
                    self.sequence = sequence;
                    self.known = None;
                    self.changes += 1;
                }
                return None;
            }
            Ok(content) => content,
        };
        self.sequence = sequence;
        let digest = content.digest();
        if self.known == Some(digest) {
            return None; // the same content was set again
        }
        self.known = Some(digest);
        self.changes += 1;
        Some(content)
    }

    fn write(&mut self, content: &Content) {
        match self.board.write(content) {
            Ok(()) => {
                self.sequence = self.board.sequence();
                self.known = Some(content.digest());
                self.changes += 1;
            }
            Err(e) => log::warn!("could not set the clipboard to {content:?}: {e}"),
        }
    }

    fn command(&mut self, command: BoardCommand) {
        match command {
            BoardCommand::Write(content) => self.write(&content),
            BoardCommand::TransferStarted(id) => {
                self.transfers.insert(id, self.changes);
            }
            BoardCommand::TransferFailed(id) => {
                self.transfers.remove(&id);
            }
            BoardCommand::TransferDone(id, roots) => {
                if self.transfers.remove(&id) == Some(self.changes) {
                    self.write(&Content::Files(roots));
                }
            }
        }
    }
}

/// Runs until the command channel closes.
pub fn run<B: Board>(board: B, commands: Receiver<BoardCommand>, changed: UnboundedSender<Content>) {
    let mut watcher = Watcher::new(board);
    loop {
        let command = match commands.recv_timeout(POLL) {
            Ok(command) => Some(command),
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => return,
        };
        // look for local changes first, so none is mistaken for our own write
        if let Some(content) = watcher.poll() {
            if changed.send(content).is_err() {
                return;
            }
        }
        if let Some(command) = command {
            watcher.command(command);
        }
    }
}

/// The clipboard of this computer.
pub struct SystemBoard {
    inner: arboard::Clipboard,
}

impl SystemBoard {
    pub fn new() -> Result<Self, String> {
        let inner = arboard::Clipboard::new().map_err(|e| e.to_string())?;
        Ok(Self { inner })
    }
}

fn found<T>(result: Result<T, arboard::Error>) -> Result<Option<T>, ReadError> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(arboard::Error::ClipboardOccupied) => Err(ReadError::Busy),
        Err(_) => Ok(None),
    }
}

impl Board for SystemBoard {
    #[cfg(windows)]
    fn sequence(&mut self) -> Option<u64> {
        // SAFETY: no preconditions
        let n = unsafe { windows::Win32::System::DataExchange::GetClipboardSequenceNumber() };
        // 0: no access to the clipboard of this window station
        (n != 0).then_some(n as u64)
    }

    #[cfg(not(windows))]
    fn sequence(&mut self) -> Option<u64> {
        None
    }

    fn read(&mut self) -> Result<Content, ReadError> {
        if private::is_private()? {
            log::debug!("clipboard content is marked private, not shared");
            return Err(ReadError::Nothing);
        }
        // Files first: Explorer also offers other formats for them. Text
        // before images: office programs offer a picture of copied text.
        let content = if let Some(files) = found(self.inner.get().file_list())?.filter(|f| !f.is_empty()) {
            Content::Files(files)
        } else if let Some(text) = found(self.inner.get_text())?.filter(|t| !t.is_empty()) {
            Content::Text(text)
        } else if let Some(image) = found(self.inner.get_image())? {
            Content::Image {
                width: image.width as u32,
                height: image.height as u32,
                rgba: image.bytes.into_owned(),
            }
        } else {
            return Err(ReadError::Nothing);
        };
        // the clipboard may have been replaced while it was read
        if private::is_private()? {
            return Err(ReadError::Nothing);
        }
        Ok(content)
    }

    fn write(&mut self, content: &Content) -> Result<(), String> {
        match content {
            Content::Text(text) => self.inner.set_text(text.as_str()),
            Content::Image { width, height, rgba } => self.inner.set_image(arboard::ImageData {
                width: *width as usize,
                height: *height as usize,
                bytes: rgba.as_slice().into(),
            }),
            Content::Files(paths) => self.inner.set().file_list(paths),
        }
        .map_err(|e| e.to_string())
    }
}

/// Password managers and browsers mark secrets, so that clipboard histories
/// and the cloud clipboard skip them. They must not be sent to a peer either.
#[cfg(windows)]
mod private {
    use super::ReadError;
    use windows::core::{w, PCWSTR};
    use windows::Win32::Foundation::HGLOBAL;
    use windows::Win32::System::DataExchange::{
        CloseClipboard, GetClipboardData, IsClipboardFormatAvailable, OpenClipboard,
        RegisterClipboardFormatW,
    };
    use windows::Win32::System::Memory::{GlobalLock, GlobalSize, GlobalUnlock};

    /// private if present
    const MARKERS: [PCWSTR; 2] = [
        w!("ExcludeClipboardContentFromMonitorProcessing"),
        w!("Clipboard Viewer Ignore"),
    ];
    /// private if present with the value 0
    const FLAGS: [PCWSTR; 2] = [
        w!("CanIncludeInClipboardHistory"),
        w!("CanUploadToCloudClipboard"),
    ];

    fn available(name: PCWSTR) -> Option<u32> {
        // SAFETY: `name` is a static, null terminated string
        unsafe {
            let format = RegisterClipboardFormatW(name);
            (format != 0 && IsClipboardFormatAvailable(format).is_ok()).then_some(format)
        }
    }

    struct Open;
    impl Drop for Open {
        fn drop(&mut self) {
            // SAFETY: only constructed after `OpenClipboard` succeeded
            let _ = unsafe { CloseClipboard() };
        }
    }

    pub fn is_private() -> Result<bool, ReadError> {
        if MARKERS.into_iter().any(|m| available(m).is_some()) {
            return Ok(true);
        }
        let flags: Vec<u32> = FLAGS.into_iter().filter_map(available).collect();
        if flags.is_empty() {
            return Ok(false);
        }
        // SAFETY: the clipboard stays open while its memory is read, the
        // block is locked and checked to hold at least 4 bytes
        unsafe {
            OpenClipboard(None).map_err(|_| ReadError::Busy)?;
            let _open = Open;
            for format in flags {
                let Ok(handle) = GetClipboardData(format) else {
                    continue;
                };
                let memory = HGLOBAL(handle.0);
                if GlobalSize(memory) < size_of::<u32>() {
                    continue;
                }
                let data = GlobalLock(memory) as *const u32;
                if data.is_null() {
                    continue;
                }
                let value = data.read_unaligned();
                let _ = GlobalUnlock(memory);
                if value == 0 {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }
}

#[cfg(not(windows))]
mod private {
    /// Not implemented: callers must not share the clipboard by default here.
    pub fn is_private() -> Result<bool, super::ReadError> {
        Ok(false)
    }
}

/// An in-memory clipboard, so that tests never touch the real one.
#[cfg(test)]
pub(crate) mod fake {
    use super::*;
    use std::sync::{Arc, Mutex};

    #[derive(Default)]
    pub struct State {
        pub sequence: u64,
        pub content: Option<Content>,
        pub busy: bool,
    }

    #[derive(Clone, Default)]
    pub struct FakeBoard(pub Arc<Mutex<State>>);

    impl FakeBoard {
        pub fn copy(&self, content: Content) {
            let mut s = self.0.lock().unwrap();
            s.sequence += 1;
            s.content = Some(content);
        }
        pub fn content(&self) -> Option<Content> {
            self.0.lock().unwrap().content.clone()
        }
    }

    impl Board for FakeBoard {
        fn sequence(&mut self) -> Option<u64> {
            Some(self.0.lock().unwrap().sequence)
        }
        fn read(&mut self) -> Result<Content, ReadError> {
            let s = self.0.lock().unwrap();
            if s.busy {
                return Err(ReadError::Busy);
            }
            s.content.clone().ok_or(ReadError::Nothing)
        }
        fn write(&mut self, content: &Content) -> Result<(), String> {
            self.copy(content.clone());
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::fake::FakeBoard;
    use super::*;

    fn text(s: &str) -> Content {
        Content::Text(s.into())
    }

    #[test]
    fn reports_local_changes_once_and_not_the_initial_content() {
        let board = FakeBoard::default();
        board.copy(text("before start"));
        let mut w = Watcher::new(board.clone());
        assert_eq!(w.poll(), None);
        board.copy(text("a"));
        assert_eq!(w.poll(), Some(text("a")));
        assert_eq!(w.poll(), None);
        // a clipboard manager setting the same text again is no change
        board.copy(text("a"));
        assert_eq!(w.poll(), None);
    }

    #[test]
    fn remote_content_is_not_echoed() {
        let board = FakeBoard::default();
        let mut w = Watcher::new(board.clone());
        w.command(BoardCommand::Write(text("remote")));
        assert_eq!(board.content(), Some(text("remote")));
        assert_eq!(w.poll(), None);
        board.copy(text("remote"));
        assert_eq!(w.poll(), None);
    }

    #[test]
    fn busy_clipboard_is_retried() {
        let board = FakeBoard::default();
        let mut w = Watcher::new(board.clone());
        board.copy(text("a"));
        board.0.lock().unwrap().busy = true;
        assert_eq!(w.poll(), None);
        board.0.lock().unwrap().busy = false;
        assert_eq!(w.poll(), Some(text("a")));
    }

    #[test]
    fn received_files_do_not_replace_a_newer_copy() {
        let board = FakeBoard::default();
        let mut w = Watcher::new(board.clone());
        let files = vec![PathBuf::from("x")];
        w.command(BoardCommand::TransferStarted(1));
        w.command(BoardCommand::TransferDone(1, files.clone()));
        assert_eq!(board.content(), Some(Content::Files(files.clone())));

        w.command(BoardCommand::TransferStarted(1));
        board.copy(text("newer"));
        assert!(w.poll().is_some());
        w.command(BoardCommand::TransferDone(1, files));
        assert_eq!(board.content(), Some(text("newer")));
    }

    #[test]
    fn contents_are_not_printed() {
        assert!(!format!("{:?}", text("hunter2")).contains("hunter2"));
    }
}
