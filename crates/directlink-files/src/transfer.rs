use std::fs::{File, OpenOptions};
use std::io::{Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::FileError;
use crate::merkle::{compute_merkle_root, FileMerkleManifest};

/// Chunks written between saves of the resume bitmap (16 MiB at the standard chunk size).
const META_SAVE_INTERVAL: u32 = 64;

fn append_ext(path: &Path, ext: &str) -> PathBuf {
    let mut s = path.as_os_str().to_owned();
    s.push(ext);
    PathBuf::from(s)
}

/// Receives one file in order, straight to disk, checking every chunk and then the whole file.
///
/// Memory use does not depend on what the sender claims about the file. The data sits in a
/// `.dlpart` file until the sender's root hash is confirmed, and existing files are never replaced.
pub struct StreamingFileReceiver {
    final_path: PathBuf,
    part_path: PathBuf,
    file: Option<File>,
    expected_size: u64,
    expected_root: [u8; 32],
    received: u64,
    hashes: Vec<[u8; 32]>,
}

impl StreamingFileReceiver {
    pub fn create(
        final_path: PathBuf,
        expected_size: u64,
        expected_root: [u8; 32],
    ) -> Result<Self, FileError> {
        if let Some(parent) = final_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        // `create_new` so that two transfers of the same name get separate part files.
        let (part_path, file) = (0..1000)
            .find_map(|n| {
                let p = append_ext(&final_path, &format!(".{n}.dlpart"));
                match OpenOptions::new().write(true).create_new(true).open(&p) {
                    Ok(f) => Some(Ok((p, f))),
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => None,
                    Err(e) => Some(Err(e)),
                }
            })
            .unwrap_or_else(|| Err(std::io::ErrorKind::AlreadyExists.into()))?;
        Ok(Self {
            final_path,
            part_path,
            file: Some(file),
            expected_size,
            expected_root,
            received: 0,
            hashes: Vec::new(),
        })
    }

    pub fn received(&self) -> u64 {
        self.received
    }

    pub fn write_chunk(
        &mut self,
        chunk_index: u32,
        declared_hash: &[u8; 32],
        payload: &[u8],
    ) -> Result<(), FileError> {
        let total = self.received + payload.len() as u64;
        if chunk_index as usize != self.hashes.len() || payload.is_empty() || total > self.expected_size {
            return Err(FileError::ChunkOutOfBounds {
                index: chunk_index,
                count: self.hashes.len() as u32,
            });
        }
        let actual = *blake3::hash(payload).as_bytes();
        if &actual != declared_hash {
            return Err(FileError::ChunkHashMismatch { chunk_index });
        }
        if let Some(f) = &mut self.file {
            f.write_all(payload)?;
        }
        self.hashes.push(actual);
        self.received = total;
        Ok(())
    }

    /// Check size and root hash, then move into place. Returns the final path, which has a number
    /// added if the name was taken.
    pub fn finalize(mut self) -> Result<PathBuf, FileError> {
        if self.received != self.expected_size
            || compute_merkle_root(&self.hashes) != self.expected_root
        {
            return Err(FileError::MerkleRootMismatch);
        }
        drop(self.file.take());
        let dest = unused_path(&self.final_path);
        std::fs::rename(&self.part_path, &dest)?;
        Ok(dest)
    }
}

impl Drop for StreamingFileReceiver {
    fn drop(&mut self) {
        drop(self.file.take());
        // Already renamed away after a successful `finalize`.
        let _ = std::fs::remove_file(&self.part_path);
    }
}

/// `report.pdf`, or `report (2).pdf` and so on if that exists.
fn unused_path(path: &Path) -> PathBuf {
    if !path.exists() {
        return path.to_owned();
    }
    let stem = path.file_stem().unwrap_or_default().to_string_lossy();
    let ext = path.extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default();
    (2u32..)
        .map(|n| path.with_file_name(format!("{stem} ({n}){ext}")))
        .find(|p| !p.exists())
        .unwrap_or_else(|| path.to_owned())
}

/// Crash-safe `.dlpart` resume bitmap persisted alongside an in-progress download.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TransferResumeState {
    pub transfer_id: [u8; 16],
    pub total_size: u64,
    pub chunk_size: usize,
    pub expected_root: [u8; 32],
    pub received_bitmap: Vec<bool>,
}

impl TransferResumeState {
    pub fn load_or_new(
        part_meta_path: &Path,
        transfer_id: [u8; 16],
        manifest: &FileMerkleManifest,
    ) -> Result<Self, FileError> {
        if part_meta_path.exists() {
            let raw = std::fs::read(part_meta_path)?;
            let state: Self = serde_json::from_slice(&raw)?;
            if state.expected_root == manifest.merkle_root
                && state.received_bitmap.len() == manifest.chunk_hashes.len()
            {
                return Ok(state);
            }
        }
        Ok(Self {
            transfer_id,
            total_size: manifest.file_size,
            chunk_size: manifest.chunk_size,
            expected_root: manifest.merkle_root,
            received_bitmap: vec![false; manifest.chunk_hashes.len()],
        })
    }

    pub fn save(&self, part_meta_path: &Path) -> Result<(), FileError> {
        let json = serde_json::to_vec(self)?;
        let tmp = append_ext(part_meta_path, ".tmp");
        std::fs::write(&tmp, &json)?;
        std::fs::rename(&tmp, part_meta_path)?;
        Ok(())
    }

    pub fn completed_chunks(&self) -> usize {
        self.received_bitmap.iter().filter(|&&b| b).count()
    }

    pub fn is_complete(&self) -> bool {
        self.received_bitmap.iter().all(|&b| b)
    }

    pub fn missing_chunks(&self) -> Vec<u32> {
        self.received_bitmap
            .iter()
            .enumerate()
            .filter_map(|(i, &done)| if !done { Some(i as u32) } else { None })
            .collect()
    }
}

/// Resumable BLAKE3-verified file receiver writing chunks into a `.dlpart` file
/// and atomically promoting to the final destination only after full Merkle verification.
pub struct ResumableFileReceiver {
    final_path: PathBuf,
    part_path: PathBuf,
    meta_path: PathBuf,
    manifest: FileMerkleManifest,
    state: TransferResumeState,
    file: File,
    paused: bool,
    unsaved_chunks: u32,
}

impl ResumableFileReceiver {
    pub fn open(
        final_path: PathBuf,
        transfer_id: [u8; 16],
        manifest: FileMerkleManifest,
    ) -> Result<Self, FileError> {
        if let Some(parent) = final_path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        // Append rather than replace the extension: `a.txt` and `a.zip` must not share a part file.
        let part_path = append_ext(&final_path, ".dlpart");
        let meta_path = append_ext(&final_path, ".dlpart.meta");

        let state = TransferResumeState::load_or_new(&meta_path, transfer_id, &manifest)?;
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&part_path)?;
        file.set_len(manifest.file_size)?;

        Ok(Self {
            final_path,
            part_path,
            meta_path,
            manifest,
            state,
            file,
            paused: false,
            unsaved_chunks: 0,
        })
    }

    pub fn set_paused(&mut self, paused: bool) {
        self.paused = paused;
    }

    pub fn missing_chunks(&self) -> Vec<u32> {
        self.state.missing_chunks()
    }

    pub fn progress_fraction(&self) -> f32 {
        if self.state.received_bitmap.is_empty() {
            return 1.0;
        }
        self.state.completed_chunks() as f32 / self.state.received_bitmap.len() as f32
    }

    /// Verify BLAKE3 hash of `payload`, write at chunk offset, and persist `.dlpart.meta` bitmap.
    pub fn write_chunk(
        &mut self,
        chunk_index: u32,
        declared_hash: &[u8; 32],
        payload: &[u8],
    ) -> Result<bool, FileError> {
        if self.paused {
            return Err(FileError::Paused);
        }
        let idx = chunk_index as usize;
        if idx >= self.manifest.chunk_hashes.len() {
            return Err(FileError::ChunkOutOfBounds {
                index: chunk_index,
                count: self.manifest.chunk_hashes.len() as u32,
            });
        }
        let expected = &self.manifest.chunk_hashes[idx];
        let actual = *blake3::hash(payload).as_bytes();
        if &actual != expected || &actual != declared_hash {
            return Err(FileError::ChunkHashMismatch { chunk_index });
        }

        let offset = u64::from(chunk_index) * (self.manifest.chunk_size as u64);
        self.file.seek(SeekFrom::Start(offset))?;
        self.file.write_all(payload)?;

        self.state.received_bitmap[idx] = true;
        // The bitmap is rewritten whole, so saving it per chunk is quadratic in file size. A crash
        // costs at most the last few chunks, which are then sent again.
        self.unsaved_chunks += 1;
        if self.unsaved_chunks >= META_SAVE_INTERVAL || self.state.is_complete() {
            self.save_progress()?;
        }
        Ok(self.state.is_complete())
    }

    /// Persist which chunks have arrived.
    pub fn save_progress(&mut self) -> Result<(), FileError> {
        self.unsaved_chunks = 0;
        self.file.sync_data()?;
        self.state.save(&self.meta_path)
    }

    /// Verify the complete Merkle root and atomically promote `.dlpart` -> `final_path`.
    pub fn finalize(mut self) -> Result<PathBuf, FileError> {
        self.unsaved_chunks = 0;
        if !self.state.is_complete() {
            return Err(FileError::MerkleRootMismatch);
        }
        let root = compute_merkle_root(&self.manifest.chunk_hashes);
        if root != self.manifest.merkle_root {
            return Err(FileError::MerkleRootMismatch);
        }
        std::fs::rename(&self.part_path, &self.final_path)?;
        let _ = std::fs::remove_file(&self.meta_path);
        Ok(std::mem::take(&mut self.final_path))
    }
}

impl Drop for ResumableFileReceiver {
    fn drop(&mut self) {
        if self.unsaved_chunks > 0 {
            let _ = self.save_progress();
        }
    }
}