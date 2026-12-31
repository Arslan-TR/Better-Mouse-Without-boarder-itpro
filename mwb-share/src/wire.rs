//! Wire format. One TLS connection carries exactly one message:
//!
//! ```text
//! "MWB1" | kind:u8 | body
//!   kind 1 Text   : len:u32 | utf8
//!   kind 2 Image  : width:u32 | height:u32 | len:u64 | rgba (len == width*height*4)
//!   kind 3 Files  : count:u32 | { name_len:u16 | name (utf8, '/' separated) | size:u64 }*count
//!                   then for each file: size raw bytes | sha256:[u8;32]
//! receiver replies: status:u8 (0 = ok, 1 = refused/failed)
//! ```
//! All integers are big endian. Every length is bounded before anything is allocated.

use std::io;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub const MAGIC: &[u8; 4] = b"MWB1";
pub const KIND_TEXT: u8 = 1;
pub const KIND_IMAGE: u8 = 2;
pub const KIND_FILES: u8 = 3;
/// files that were dropped, the clipboard is left alone
pub const KIND_DROPPED: u8 = 4;

pub const MAX_TEXT: u32 = 16 * 1024 * 1024;
pub const MAX_IMAGE: u64 = 128 * 1024 * 1024;
pub const MAX_FILES: u32 = 10_000;
pub const MAX_TOTAL_BYTES: u64 = 64 * 1024 * 1024 * 1024;
pub const CHUNK: usize = 256 * 1024;

pub const STATUS_OK: u8 = 0;
pub const STATUS_FAILED: u8 = 1;

pub fn invalid(msg: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg.into())
}

pub async fn read_u8<R: AsyncRead + Unpin>(r: &mut R) -> io::Result<u8> {
    r.read_u8().await
}

pub async fn read_header<R: AsyncRead + Unpin>(r: &mut R) -> io::Result<u8> {
    let mut magic = [0u8; 4];
    r.read_exact(&mut magic).await?;
    if &magic != MAGIC {
        return Err(invalid("bad magic"));
    }
    r.read_u8().await
}

pub async fn write_header<W: AsyncWrite + Unpin>(w: &mut W, kind: u8) -> io::Result<()> {
    w.write_all(MAGIC).await?;
    w.write_u8(kind).await
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileEntry {
    pub name: String,
    pub size: u64,
}

pub async fn write_manifest<W: AsyncWrite + Unpin>(w: &mut W, files: &[FileEntry]) -> io::Result<()> {
    w.write_u32(files.len() as u32).await?;
    for f in files {
        let name = f.name.as_bytes();
        let len = u16::try_from(name.len()).map_err(|_| invalid("name too long"))?;
        w.write_u16(len).await?;
        w.write_all(name).await?;
        w.write_u64(f.size).await?;
    }
    Ok(())
}

pub async fn read_manifest<R: AsyncRead + Unpin>(r: &mut R) -> io::Result<Vec<FileEntry>> {
    let count = r.read_u32().await?;
    if count == 0 || count > MAX_FILES {
        return Err(invalid("bad file count"));
    }
    let mut files = Vec::with_capacity(count as usize);
    let mut total: u64 = 0;
    for _ in 0..count {
        let len = r.read_u16().await? as usize;
        if len == 0 || len > 1024 {
            return Err(invalid("bad name length"));
        }
        let mut buf = vec![0u8; len];
        r.read_exact(&mut buf).await?;
        let name = String::from_utf8(buf).map_err(|_| invalid("name is not utf8"))?;
        let size = r.read_u64().await?;
        total = total.checked_add(size).ok_or_else(|| invalid("size overflow"))?;
        if total > MAX_TOTAL_BYTES {
            return Err(invalid("transfer too large"));
        }
        files.push(FileEntry { name, size });
    }
    Ok(files)
}
