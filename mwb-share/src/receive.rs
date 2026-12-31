//! Receiving side: reads one message from an authenticated stream.

use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::mpsc::UnboundedSender;
use tokio::time::timeout;

use crate::paths::{create_unique, sanitize_relative};
use crate::wire::*;

/// A peer that sends nothing for this long is dropped.
pub const IDLE: Duration = Duration::from_secs(30);

#[derive(Debug, Clone)]
pub enum ShareEvent {
    Text { from: String, text: String },
    Image { from: String, width: u32, height: u32, rgba: Vec<u8> },
    FilesStarted { from: String, count: u32, total_bytes: u64 },
    Progress { from: String, done: u64, total: u64 },
    FilesReceived { from: String, paths: Vec<PathBuf> },
    Failed { from: String, error: String },
}

async fn with_idle<T>(fut: impl std::future::Future<Output = io::Result<T>>) -> io::Result<T> {
    match timeout(IDLE, fut).await {
        Ok(r) => r,
        Err(_) => Err(io::Error::new(io::ErrorKind::TimedOut, "peer idle")),
    }
}

/// Handle one connection. `from` is the already verified peer fingerprint.
pub async fn handle<S>(
    mut stream: S,
    from: String,
    download_dir: PathBuf,
    events: UnboundedSender<ShareEvent>,
) -> io::Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let result = receive(&mut stream, &from, &download_dir, &events).await;
    let status = if result.is_ok() { STATUS_OK } else { STATUS_FAILED };
    let _ = stream.write_u8(status).await;
    let _ = stream.shutdown().await;
    if let Err(e) = &result {
        let _ = events.send(ShareEvent::Failed {
            from,
            error: e.to_string(),
        });
    }
    result
}

async fn receive<S>(
    stream: &mut S,
    from: &str,
    download_dir: &Path,
    events: &UnboundedSender<ShareEvent>,
) -> io::Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    match with_idle(read_header(stream)).await? {
        KIND_TEXT => {
            let len = with_idle(stream.read_u32()).await?;
            if len > MAX_TEXT {
                return Err(invalid("text too large"));
            }
            let mut buf = vec![0u8; len as usize];
            with_idle(stream.read_exact(&mut buf)).await?;
            let text = String::from_utf8(buf).map_err(|_| invalid("text is not utf8"))?;
            let _ = events.send(ShareEvent::Text { from: from.into(), text });
            Ok(())
        }
        KIND_IMAGE => {
            let width = with_idle(stream.read_u32()).await?;
            let height = with_idle(stream.read_u32()).await?;
            let len = with_idle(stream.read_u64()).await?;
            let expected = (width as u64)
                .checked_mul(height as u64)
                .and_then(|p| p.checked_mul(4))
                .ok_or_else(|| invalid("image size overflow"))?;
            if width == 0 || height == 0 || len != expected || len > MAX_IMAGE {
                return Err(invalid("bad image dimensions"));
            }
            let mut rgba = vec![0u8; len as usize];
            with_idle(stream.read_exact(&mut rgba)).await?;
            let _ = events.send(ShareEvent::Image {
                from: from.into(),
                width,
                height,
                rgba,
            });
            Ok(())
        }
        KIND_FILES => receive_files(stream, from, download_dir, events).await,
        other => Err(invalid(format!("unknown message kind {other}"))),
    }
}

async fn receive_files<S>(
    stream: &mut S,
    from: &str,
    download_dir: &Path,
    events: &UnboundedSender<ShareEvent>,
) -> io::Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let manifest = with_idle(read_manifest(stream)).await?;
    // validate every name before touching the disk
    let mut rels = Vec::with_capacity(manifest.len());
    for entry in &manifest {
        rels.push(
            sanitize_relative(&entry.name)
                .ok_or_else(|| invalid(format!("unsafe file name {:?}", entry.name)))?,
        );
    }
    let total: u64 = manifest.iter().map(|f| f.size).sum();
    let _ = events.send(ShareEvent::FilesStarted {
        from: from.into(),
        count: manifest.len() as u32,
        total_bytes: total,
    });
    std::fs::create_dir_all(download_dir)?;

    // All or nothing: the guard removes everything this transfer created
    // unless it completes, also when the task is cancelled mid-transfer.
    let mut created = Cleanup(Vec::new());
    write_all_files(stream, from, download_dir, &manifest, &rels, total, events, &mut created.0).await?;
    let paths = std::mem::take(&mut created.0);
    let _ = events.send(ShareEvent::FilesReceived {
        from: from.into(),
        paths,
    });
    Ok(())
}

struct Cleanup(Vec<PathBuf>);

impl Drop for Cleanup {
    fn drop(&mut self) {
        for p in self.0.iter().rev() {
            let _ = std::fs::remove_file(p);
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn write_all_files<S>(
    stream: &mut S,
    from: &str,
    download_dir: &Path,
    manifest: &[FileEntry],
    rels: &[PathBuf],
    total: u64,
    events: &UnboundedSender<ShareEvent>,
    created: &mut Vec<PathBuf>,
) -> io::Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut done: u64 = 0;
    let mut last = Instant::now();
    let mut buf = vec![0u8; CHUNK];
    for (entry, rel) in manifest.iter().zip(rels) {
        let (path, file) = create_unique(download_dir, rel)?;
        created.push(path);
        let mut file = tokio::fs::File::from_std(file);
        let mut hasher = Sha256::new();
        let mut remaining = entry.size;
        while remaining > 0 {
            let want = remaining.min(CHUNK as u64) as usize;
            with_idle(stream.read_exact(&mut buf[..want])).await?;
            hasher.update(&buf[..want]);
            file.write_all(&buf[..want]).await?;
            remaining -= want as u64;
            done += want as u64;
            if last.elapsed() >= Duration::from_millis(250) {
                last = Instant::now();
                let _ = events.send(ShareEvent::Progress { from: from.into(), done, total });
            }
        }
        file.flush().await?;
        let mut theirs = [0u8; 32];
        with_idle(stream.read_exact(&mut theirs)).await?;
        let ours: [u8; 32] = hasher.finalize().into();
        if theirs != ours {
            return Err(invalid(format!("checksum mismatch for {:?}", entry.name)));
        }
    }
    let _ = events.send(ShareEvent::Progress { from: from.into(), done, total });
    Ok(())
}
