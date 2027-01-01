//! DirectLink BLAKE3 Merkle chunking, delta deduplication, crash-safe `.dlpart` resume engine,
//! and strict jailed path sanitizer.

pub mod error;
pub mod merkle;
pub mod sanitizer;
pub mod transfer;

pub use error::FileError;
pub use merkle::{
    compute_merkle_root, compute_missing_chunks, hash_bytes_merkle, hash_file_merkle, read_chunk,
    FileMerkleManifest, CHUNK_SIZE_BYTES,
};
pub use sanitizer::sanitize_jailed_path;
pub use transfer::{ResumableFileReceiver, StreamingFileReceiver, TransferResumeState};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jailed_path_sanitizer_blocks_traversal_ads_and_reserved_names() {
        let root = std::env::temp_dir().join("dl_jail_test_root");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("create root");

        // Safe nested path allowed
        let ok = sanitize_jailed_path(&root, "games/mods/texture.pak").expect("safe path");
        assert!(ok.ends_with("texture.pak"));

        let bad_cases = [
            "",
            "../evil.exe",
            "sub/../../escape.txt",
            "C:\\Windows\\System32\\cmd.exe",
            "\\\\server\\share\\file.bin",
            "/etc/passwd",
            "notes.txt:Zone.Identifier",
            "CON",
            "con.txt",
            "NUL.log",
            "COM1",
            "LPT9.dat",
            "trailing.",
            "trailing ",
            "bad|name.txt",
        ];
        for bad in bad_cases {
            assert!(
                sanitize_jailed_path(&root, bad).is_err(),
                "expected UnsafePath error for '{bad}'"
            );
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn streaming_receiver_verifies_and_never_overwrites() {
        let dir = std::env::temp_dir().join(format!("dl_stream_rx_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let dest = dir.join("report.pdf");
        let data = vec![7u8; CHUNK_SIZE_BYTES + 10];
        let m = hash_bytes_merkle(&data, CHUNK_SIZE_BYTES);
        let receive = |root: [u8; 32], size: u64| {
            let mut rx = StreamingFileReceiver::create(dest.clone(), size, root).expect("create");
            for (i, c) in data.chunks(CHUNK_SIZE_BYTES).enumerate() {
                rx.write_chunk(i as u32, &m.chunk_hashes[i], c)?;
            }
            rx.finalize()
        };
        assert_eq!(receive(m.merkle_root, m.file_size).expect("first"), dest);
        std::fs::write(&dest, b"mine").expect("edit");
        let second = receive(m.merkle_root, m.file_size).expect("second");
        assert_eq!(second.file_name().expect("name"), "report (2).pdf");
        assert_eq!(std::fs::read(&dest).expect("read"), b"mine");

        assert!(receive([9; 32], m.file_size).is_err(), "sender's root must match");
        assert!(receive(m.merkle_root, 5).is_err(), "more data than announced");
        assert_eq!(std::fs::read_dir(&dir).expect("dir").count(), 2, "no part files left");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn blake3_merkle_interrupt_resume_tamper_and_delta_dedup() {
        let dir = std::env::temp_dir().join("dl_resume_test_dir");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("dir");

        // 1 MiB file -> 4 chunks of 256 KiB
        let data: Vec<u8> = (0..(1024 * 1024)).map(|i| ((i * 7 + 3) & 0xFF) as u8).collect();
        let manifest = hash_bytes_merkle(&data, CHUNK_SIZE_BYTES);
        assert_eq!(manifest.chunk_hashes.len(), 4);

        let dest = dir.join("bigfile.bin");
        let tid = [0x55; 16];

        // First receiver gets chunks 0 and 1, then simulates a crash/drop.
        {
            let mut rx = ResumableFileReceiver::open(dest.clone(), tid, manifest.clone())
                .expect("open rx1");
            for idx in 0..2usize {
                let slice = &data[idx * CHUNK_SIZE_BYTES..(idx + 1) * CHUNK_SIZE_BYTES];
                assert!(!rx
                    .write_chunk(idx as u32, &manifest.chunk_hashes[idx], slice)
                    .expect("chunk"));
            }
            // Reject tampered chunk payload!
            let mut bad_chunk = data[2 * CHUNK_SIZE_BYTES..3 * CHUNK_SIZE_BYTES].to_vec();
            bad_chunk[100] ^= 0xFF;
            assert!(matches!(
                rx.write_chunk(2, &manifest.chunk_hashes[2], &bad_chunk),
                Err(FileError::ChunkHashMismatch { chunk_index: 2 })
            ));
        }

        // Resumed receiver detects ONLY chunks [2, 3] are missing!
        let mut rx2 =
            ResumableFileReceiver::open(dest.clone(), tid, manifest.clone()).expect("open rx2");
        assert_eq!(rx2.missing_chunks(), vec![2, 3]);
        for idx in 2..4usize {
            let slice = &data[idx * CHUNK_SIZE_BYTES..(idx + 1) * CHUNK_SIZE_BYTES];
            let _ = rx2
                .write_chunk(idx as u32, &manifest.chunk_hashes[idx], slice)
                .expect("resume chunk");
        }
        let final_path = rx2.finalize().expect("finalize");
        assert_eq!(std::fs::read(&final_path).expect("read back"), data);

        // Delta dedup: only 1 modified chunk needs retransmission
        let mut modified_hashes = manifest.chunk_hashes.clone();
        modified_hashes[1] = [0xEE; 32];
        let missing = compute_missing_chunks(
            &FileMerkleManifest {
                chunk_hashes: modified_hashes,
                ..manifest.clone()
            },
            &manifest.chunk_hashes,
        );
        assert_eq!(missing, vec![1]);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
