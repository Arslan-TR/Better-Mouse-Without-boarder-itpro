//! Sending side: connects to a peer (mutual TLS, fingerprint pinned) and sends one message.

use std::io;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use rustls::pki_types::ServerName;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::timeout;
use tokio_rustls::TlsConnector;

use crate::tls::{self, Authorize, Identity};
use crate::wire::*;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone)]
pub struct Sender {
    connector: TlsConnector,
    authorize: Authorize,
}

impl Sender {
    pub fn new(identity: &Identity, authorize: Authorize) -> Result<Self, rustls::Error> {
        Ok(Self {
            connector: TlsConnector::from(tls::client_config(identity, authorize.clone())?),
            authorize,
        })
    }

    /// Connect and verify the peer: it must be authorized, and exactly
    /// `peer_fp` if the caller knows who is supposed to be at `addr`.
    async fn connect(
        &self,
        addr: SocketAddr,
        peer_fp: Option<&str>,
    ) -> io::Result<tokio_rustls::client::TlsStream<TcpStream>> {
        let tcp = timeout(CONNECT_TIMEOUT, TcpStream::connect(addr))
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "connect timed out"))??;
        tcp.set_nodelay(true).ok();
        let name = ServerName::try_from(tls::SERVER_NAME).expect("static name");
        let stream = self.connector.connect(name, tcp).await?;
        let got = tls::peer_fingerprint(stream.get_ref().1.peer_certificates())
            .ok_or_else(|| io::Error::other("peer sent no certificate"))?;
        if !(self.authorize)(&got) || peer_fp.is_some_and(|expected| expected != got) {
            return Err(io::Error::other(format!("unexpected peer {got}")));
        }
        Ok(stream)
    }

    pub async fn send_text(&self, addr: SocketAddr, peer_fp: Option<&str>, text: &str) -> io::Result<()> {
        let mut s = self.connect(addr, peer_fp).await?;
        write_text(&mut s, text).await?;
        finish(&mut s).await
    }

    pub async fn send_image(&self, addr: SocketAddr, peer_fp: Option<&str>, width: u32, height: u32, rgba: &[u8]) -> io::Result<()> {
        let mut s = self.connect(addr, peer_fp).await?;
        write_image(&mut s, width, height, rgba).await?;
        finish(&mut s).await
    }

    /// Send files and folders. `progress(files, done, total)` is called as bytes go out.
    pub async fn send_files(
        &self,
        addr: SocketAddr,
        peer_fp: Option<&str>,
        paths: Vec<PathBuf>,
        dropped: bool,
        mut progress: impl FnMut(u32, u64, u64) + Send,
    ) -> io::Result<()> {
        let list = tokio::task::spawn_blocking(move || collect(&paths))
            .await
            .map_err(io::Error::other)??;
        let mut s = self.connect(addr, peer_fp).await?;
        let files = list.len() as u32;
        progress(files, 0, list.iter().map(|f| f.size).sum());
        let kind = if dropped { KIND_DROPPED } else { KIND_FILES };
        write_files(&mut s, kind, &list, |done, total| progress(files, done, total)).await?;
        finish(&mut s).await
    }
}

async fn finish<S: AsyncRead + AsyncWrite + Unpin>(s: &mut S) -> io::Result<()> {
    s.flush().await?;
    let status = timeout(Duration::from_secs(60), s.read_u8())
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "no reply"))??;
    let _ = s.shutdown().await;
    if status == STATUS_OK {
        Ok(())
    } else {
        Err(io::Error::other("peer refused or failed to store the data"))
    }
}

pub async fn write_text<W: AsyncWrite + Unpin>(w: &mut W, text: &str) -> io::Result<()> {
    let bytes = text.as_bytes();
    if bytes.len() as u64 > MAX_TEXT as u64 {
        return Err(invalid("text too large"));
    }
    write_header(w, KIND_TEXT).await?;
    w.write_u32(bytes.len() as u32).await?;
    w.write_all(bytes).await
}

pub async fn write_image<W: AsyncWrite + Unpin>(w: &mut W, width: u32, height: u32, rgba: &[u8]) -> io::Result<()> {
    if width == 0 || height == 0 || rgba.len() as u64 != width as u64 * height as u64 * 4 || rgba.len() as u64 > MAX_IMAGE {
        return Err(invalid("bad image"));
    }
    write_header(w, KIND_IMAGE).await?;
    w.write_u32(width).await?;
    w.write_u32(height).await?;
    w.write_u64(rgba.len() as u64).await?;
    w.write_all(rgba).await
}

/// A file to send: where it is on disk and the name the receiver will see.
#[derive(Debug, Clone)]
pub struct Outgoing {
    pub disk: PathBuf,
    pub name: String,
    pub size: u64,
}

/// Expand files and folders into a flat list. Symlinks and special files are skipped.
pub fn collect(paths: &[PathBuf]) -> io::Result<Vec<Outgoing>> {
    fn walk(disk: &Path, name: String, out: &mut Vec<Outgoing>, depth: usize) -> io::Result<()> {
        let meta = std::fs::symlink_metadata(disk)?;
        if meta.file_type().is_symlink() {
            return Ok(());
        }
        if meta.is_file() {
            out.push(Outgoing { disk: disk.to_path_buf(), name, size: meta.len() });
        } else if meta.is_dir() && depth < crate::paths::MAX_DEPTH {
            let mut entries: Vec<_> = std::fs::read_dir(disk)?.collect::<Result<_, _>>()?;
            entries.sort_by_key(|e| e.file_name());
            for e in entries {
                let child = e.file_name().to_string_lossy().into_owned();
                walk(&e.path(), format!("{name}/{child}"), out, depth + 1)?;
                if out.len() as u32 > MAX_FILES {
                    return Err(invalid("too many files"));
                }
            }
        }
        Ok(())
    }
    let mut out = Vec::new();
    for p in paths {
        let name = p
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .ok_or_else(|| invalid("path has no name"))?;
        walk(p, name, &mut out, 0)?;
    }
    if out.is_empty() {
        return Err(invalid("nothing to send"));
    }
    if out.len() as u32 > MAX_FILES {
        return Err(invalid("too many files"));
    }
    let total: u64 = out.iter().map(|f| f.size).sum();
    if total > MAX_TOTAL_BYTES {
        return Err(invalid("transfer too large"));
    }
    Ok(out)
}

pub async fn write_files<W: AsyncWrite + Unpin>(
    w: &mut W,
    kind: u8,
    files: &[Outgoing],
    mut progress: impl FnMut(u64, u64),
) -> io::Result<()> {
    let entries: Vec<FileEntry> = files
        .iter()
        .map(|f| FileEntry { name: f.name.clone(), size: f.size })
        .collect();
    let total: u64 = files.iter().map(|f| f.size).sum();
    write_header(w, kind).await?;
    write_manifest(w, &entries).await?;
    let mut done = 0u64;
    let mut buf = vec![0u8; CHUNK];
    for f in files {
        let mut file = tokio::fs::File::open(&f.disk).await?;
        let mut hasher = Sha256::new();
        let mut remaining = f.size;
        while remaining > 0 {
            let want = remaining.min(CHUNK as u64) as usize;
            let n = file.read(&mut buf[..want]).await?;
            if n == 0 {
                return Err(invalid(format!("{} changed while sending", f.name)));
            }
            hasher.update(&buf[..n]);
            w.write_all(&buf[..n]).await?;
            remaining -= n as u64;
            done += n as u64;
            progress(done, total);
        }
        let digest: [u8; 32] = hasher.finalize().into();
        w.write_all(&digest).await?;
    }
    Ok(())
}

#[cfg(test)]
impl Sender {
    pub(crate) async fn connect_for_test(
        &self,
        addr: SocketAddr,
        peer_fp: Option<&str>,
    ) -> io::Result<tokio_rustls::client::TlsStream<TcpStream>> {
        self.connect(addr, peer_fp).await
    }
}
