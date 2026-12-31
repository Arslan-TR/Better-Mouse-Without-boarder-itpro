//! Path safety for incoming files. Everything a peer sends is untrusted.

use std::ffi::OsStr;
use std::fs::{File, OpenOptions};
use std::io;
use std::path::{Component, Path, PathBuf};

pub const MAX_NAME_BYTES: usize = 200;
pub const MAX_DEPTH: usize = 16;

const RESERVED: &[&str] = &[
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9", "COM\u{b9}",
    "COM\u{b2}", "COM\u{b3}", "LPT\u{b9}", "LPT\u{b2}", "LPT\u{b3}", "CONIN$", "CONOUT$",
];

fn component_ok(part: &str) -> bool {
    if part.is_empty() || part == "." || part == ".." || part.len() > MAX_NAME_BYTES {
        return false;
    }
    if part.ends_with('.') || part.ends_with(' ') {
        return false;
    }
    if part
        .chars()
        .any(|c| c.is_control() || matches!(c, '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|'))
    {
        return false;
    }
    let stem = part
        .split('.')
        .next()
        .unwrap_or(part)
        .trim_end_matches(' ')
        .to_ascii_uppercase();
    !RESERVED.contains(&stem.as_str())
}

/// Turn a peer-supplied name (`a/b/c.txt`, `/` separated) into a safe relative path.
/// Rejects absolute paths, `..`, drive letters, device names and control characters.
pub fn sanitize_relative(name: &str) -> Option<PathBuf> {
    if name.is_empty() || name.starts_with('/') {
        return None;
    }
    let parts: Vec<&str> = name.split('/').collect();
    if parts.len() > MAX_DEPTH || !parts.iter().all(|p| component_ok(p)) {
        return None;
    }
    let path: PathBuf = parts.iter().collect();
    // belt and braces: only normal components may remain
    if path.components().all(|c| matches!(c, Component::Normal(_))) {
        Some(path)
    } else {
        None
    }
}

/// Create `dir/rel` without ever overwriting: `a.txt`, `a (1).txt`, `a (2).txt`, ...
/// The file is opened with `create_new`, so a race cannot clobber an existing file.
pub fn create_unique(dir: &Path, rel: &Path) -> io::Result<(PathBuf, File)> {
    let full = dir.join(rel);
    if let Some(parent) = full.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let stem = full
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let ext = full
        .extension()
        .map(|e| format!(".{}", e.to_string_lossy()))
        .unwrap_or_default();
    let parent = full.parent().unwrap_or(dir).to_path_buf();
    for n in 0..10_000u32 {
        let candidate = if n == 0 {
            full.clone()
        } else {
            parent.join(format!("{stem} ({n}){ext}"))
        };
        match OpenOptions::new().write(true).create_new(true).open(&candidate) {
            Ok(f) => return Ok((candidate, f)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "no free file name",
    ))
}

/// Create a new folder in `dir`: `name`, `name (1)`, `name (2)`, ...
/// Never returns a folder that already existed.
pub fn create_unique_dir(dir: &Path, name: &OsStr) -> io::Result<PathBuf> {
    let name = name.to_string_lossy();
    for n in 0..10_000u32 {
        let candidate = if n == 0 {
            dir.join(&*name)
        } else {
            dir.join(format!("{name} ({n})"))
        };
        match std::fs::create_dir(&candidate) {
            Ok(()) => return Ok(candidate),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "no free folder name",
    ))
}

/// Remove `dir` and its subfolders as far as they are empty. Files are kept.
pub fn remove_empty_tree(dir: &Path) {
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            // `file_type` does not follow links
            if entry.file_type().is_ok_and(|t| t.is_dir()) {
                remove_empty_tree(&entry.path());
            }
        }
    }
    let _ = std::fs::remove_dir(dir);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_plain_and_nested() {
        assert_eq!(sanitize_relative("a.txt"), Some(PathBuf::from("a.txt")));
        assert_eq!(
            sanitize_relative("dir/sub/a.txt"),
            Some(PathBuf::from("dir").join("sub").join("a.txt"))
        );
        assert!(sanitize_relative("Türkçe ğüşiöç.txt").is_some());
    }

    #[test]
    fn rejects_traversal_and_absolute() {
        for bad in [
            "",
            "/etc/passwd",
            "../x",
            "a/../x",
            "a/./x",
            "..",
            "C:/x",
            "C:x",
            "a\\b",
            "\\\\server\\share",
            "a//b",
        ] {
            assert!(sanitize_relative(bad).is_none(), "{bad:?} must be rejected");
        }
    }

    #[test]
    fn rejects_windows_traps() {
        for bad in ["NUL", "nul.txt", "COM1", "a/LPT1.log", "trail.", "trail ", "NUL .txt", "COM\u{b9}", "lpt\u{b2}.log", "CONIN$", "conout$.x", "a:stream", "q?.txt", "x\u{0}y", "x\ny"] {
            assert!(sanitize_relative(bad).is_none(), "{bad:?} must be rejected");
        }
    }

    #[test]
    fn rejects_too_deep_or_long() {
        let deep = vec!["d"; MAX_DEPTH + 1].join("/");
        assert!(sanitize_relative(&deep).is_none());
        let long = "a".repeat(MAX_NAME_BYTES + 1);
        assert!(sanitize_relative(&long).is_none());
    }

    #[test]
    fn never_overwrites() {
        let dir = tempfile::tempdir().unwrap();
        let (p0, _f0) = create_unique(dir.path(), Path::new("a.txt")).unwrap();
        let (p1, _f1) = create_unique(dir.path(), Path::new("a.txt")).unwrap();
        let (p2, _f2) = create_unique(dir.path(), Path::new("a.txt")).unwrap();
        assert_eq!(p0.file_name().unwrap(), "a.txt");
        assert_eq!(p1.file_name().unwrap(), "a (1).txt");
        assert_eq!(p2.file_name().unwrap(), "a (2).txt");
    }
}
