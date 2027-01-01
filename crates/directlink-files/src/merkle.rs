use std::collections::HashSet;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use crate::error::FileError;

/// Standard BLAKE3 content-addressed chunk size (256 KiB).
pub const CHUNK_SIZE_BYTES: usize = 256 * 1024;

/// Content-addressed chunk digest map + balanced BLAKE3 Merkle tree root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileMerkleManifest {
    pub file_size: u64,
    pub chunk_size: usize,
    pub chunk_hashes: Vec<[u8; 32]>,
    pub merkle_root: [u8; 32],
}

/// Compute a balanced binary BLAKE3 Merkle root over ordered chunk digests.
pub fn compute_merkle_root(chunk_hashes: &[[u8; 32]]) -> [u8; 32] {
    if chunk_hashes.is_empty() {
        return *blake3::hash(b"").as_bytes();
    }
    let mut level: Vec<[u8; 32]> = chunk_hashes.to_vec();
    while level.len() > 1 {
        let mut next = Vec::with_capacity(level.len().div_ceil(2));
        for pair in level.chunks(2) {
            let mut h = blake3::Hasher::new();
            h.update(b"dl-merkle-node:");
            h.update(&pair[0]);
            if pair.len() == 2 {
                h.update(&pair[1]);
            } else {
                h.update(&pair[0]);
            }
            next.push(*h.finalize().as_bytes());
        }
        level = next;
    }
    level[0]
}

/// Compute chunk hashes and Merkle root from an in-memory byte slice.
pub fn hash_bytes_merkle(data: &[u8], chunk_size: usize) -> FileMerkleManifest {
    let cs = chunk_size.max(1);
    let chunk_hashes: Vec<[u8; 32]> = if data.is_empty() {
        Vec::new()
    } else {
        data.chunks(cs)
            .map(|chunk| *blake3::hash(chunk).as_bytes())
            .collect()
    };
    let merkle_root = compute_merkle_root(&chunk_hashes);
    FileMerkleManifest {
        file_size: data.len() as u64,
        chunk_size: cs,
        chunk_hashes,
        merkle_root,
    }
}

/// Compute chunk hashes and Merkle root for a file on disk without loading it fully into RAM.
pub fn hash_file_merkle(path: &Path, chunk_size: usize) -> Result<FileMerkleManifest, FileError> {
    let cs = chunk_size.max(1);
    let mut file = File::open(path)?;
    let file_size = file.metadata()?.len();
    let mut chunk_hashes = Vec::with_capacity((file_size as usize).div_ceil(cs));
    let mut buf = vec![0u8; cs];

    loop {
        let mut filled = 0usize;
        while filled < cs {
            let n = file.read(&mut buf[filled..])?;
            if n == 0 {
                break;
            }
            filled += n;
        }
        if filled == 0 {
            break;
        }
        chunk_hashes.push(*blake3::hash(&buf[..filled]).as_bytes());
    }

    let merkle_root = compute_merkle_root(&chunk_hashes);
    Ok(FileMerkleManifest {
        file_size,
        chunk_size: cs,
        chunk_hashes,
        merkle_root,
    })
}

/// Compute which chunk indices are missing or differ compared to an existing local file
/// (enables instant delta sync & crash-safe resume).
pub fn compute_missing_chunks(
    target_manifest: &FileMerkleManifest,
    existing_hashes: &[[u8; 32]],
) -> Vec<u32> {
    let present: HashSet<[u8; 32]> = existing_hashes.iter().copied().collect();
    target_manifest
        .chunk_hashes
        .iter()
        .enumerate()
        .filter_map(|(idx, hash)| {
            if present.contains(hash) {
                None
            } else {
                Some(idx as u32)
            }
        })
        .collect()
}

/// Read a single chunk payload from disk for transmission over P4.
pub fn read_chunk(path: &Path, chunk_index: u32, chunk_size: usize) -> Result<Vec<u8>, FileError> {
    let mut file = File::open(path)?;
    let offset = u64::from(chunk_index) * (chunk_size as u64);
    file.seek(SeekFrom::Start(offset))?;
    let mut buf = vec![0u8; chunk_size];
    let mut filled = 0usize;
    while filled < chunk_size {
        let n = file.read(&mut buf[filled..])?;
        if n == 0 {
            break;
        }
        filled += n;
    }
    buf.truncate(filled);
    Ok(buf)
}
