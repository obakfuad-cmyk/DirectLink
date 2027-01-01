use std::path::{Component, Path, PathBuf};

use crate::error::FileError;

const RESERVED_WINDOWS_NAMES: &[&str] = &[
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

/// Validate a peer-supplied relative path and resolve it strictly inside `jail_root`.
///
/// Rejects:
/// - empty paths, `..`, `.`, absolute paths, Windows drive prefixes (`C:`), UNC (`\\server\share`)
/// - NTFS Alternate Data Streams (`:`), control chars, trailing dots/spaces
/// - Windows reserved device names (`CON`, `NUL`, `COM1..9`, `LPT1..9`, with or without extension)
/// - symlink / NTFS junction escapes outside the canonicalized `jail_root`
pub fn sanitize_jailed_path(jail_root: &Path, untrusted_rel: &str) -> Result<PathBuf, FileError> {
    if untrusted_rel.is_empty() {
        return Err(FileError::UnsafePath("empty path".into()));
    }
    if untrusted_rel.starts_with('/') || untrusted_rel.starts_with('\\') {
        return Err(FileError::UnsafePath("absolute or UNC path rejected".into()));
    }
    if untrusted_rel.contains(':') {
        return Err(FileError::UnsafePath("drive prefix or NTFS ADS ':' rejected".into()));
    }
    if untrusted_rel.chars().any(|c| c.is_control() || matches!(c, '*' | '?' | '"' | '<' | '>' | '|')) {
        return Err(FileError::UnsafePath("illegal path character rejected".into()));
    }

    let mut clean_rel = PathBuf::new();
    for raw_part in untrusted_rel.split(['/', '\\']) {
        if raw_part.is_empty() || raw_part == "." {
            return Err(FileError::UnsafePath(format!("invalid path segment '{raw_part}'")));
        }
        if raw_part == ".." {
            return Err(FileError::UnsafePath("parent traversal '..' rejected".into()));
        }
        if raw_part.ends_with('.') || raw_part.ends_with(' ') {
            return Err(FileError::UnsafePath(format!(
                "trailing dot/space in segment '{raw_part}'"
            )));
        }
        let stem = raw_part.split('.').next().unwrap_or(raw_part).to_ascii_uppercase();
        if RESERVED_WINDOWS_NAMES.contains(&stem.as_str()) {
            return Err(FileError::UnsafePath(format!(
                "reserved Windows device name '{raw_part}'"
            )));
        }
        clean_rel.push(raw_part);
    }

    // Double-check normalized Path components.
    for comp in clean_rel.components() {
        if !matches!(comp, Component::Normal(_)) {
            return Err(FileError::UnsafePath("non-normal path component rejected".into()));
        }
    }

    let canon_root = std::fs::canonicalize(jail_root)?;
    let candidate = canon_root.join(&clean_rel);

    // If the target or any existing ancestor is a symlink/junction escaping root, block it.
    let mut probe = candidate.as_path();
    while probe != canon_root {
        if probe.exists() {
            let meta = std::fs::symlink_metadata(probe)?;
            if meta.file_type().is_symlink() {
                return Err(FileError::UnsafePath("symlink escape rejected".into()));
            }
            let canon_existing = std::fs::canonicalize(probe)?;
            if !canon_existing.starts_with(&canon_root) {
                return Err(FileError::UnsafePath("junction/root escape rejected".into()));
            }
            break;
        }
        match probe.parent() {
            Some(parent) => probe = parent,
            None => break,
        }
    }

    if !candidate.starts_with(&canon_root) {
        return Err(FileError::UnsafePath("resolved path escapes jail root".into()));
    }
    Ok(candidate)
}
