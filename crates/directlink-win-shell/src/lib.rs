//! DirectLink Windows Shell integration: universal clipboard policy & delayed-render
//! `CFSTR_FILEDESCRIPTORW` virtual Explorer copy-paste descriptors.

pub mod clipboard;
pub mod text_sync;
pub mod virtual_files;

pub use clipboard::{
    evaluate_clipboard_policy, ClipboardAction, PendingClipboardItem,
    CLIPBOARD_APPROVAL_THRESHOLD_BYTES,
};
pub use text_sync::{read_clipboard_text, write_clipboard_text, ClipboardSync};
pub use virtual_files::{build_file_descriptor, serialize_file_group_descriptor};

#[cfg(test)]
mod tests {
    use super::*;
    use directlink_proto::{ClipboardFormat, FileManifestEntry};
    use windows::Win32::UI::Shell::FILEDESCRIPTORW;

    #[test]
    fn clipboard_policy_respects_5mib_threshold_and_zero_byte_virtual_files() {
        assert_eq!(
            evaluate_clipboard_policy(&ClipboardFormat::TextUtf8, 128),
            ClipboardAction::AutoSync
        );
        assert_eq!(
            evaluate_clipboard_policy(&ClipboardFormat::PngImage, 8 * 1024 * 1024),
            ClipboardAction::RequireUserApproval
        );
        // 20 GiB Ctrl+C virtual offer auto-syncs instantly (0 bytes transferred upfront).
        assert_eq!(
            evaluate_clipboard_policy(
                &ClipboardFormat::VirtualFiles {
                    file_count: 50,
                    total_bytes: 20 * 1024 * 1024 * 1024,
                },
                20 * 1024 * 1024 * 1024
            ),
            ClipboardAction::AutoSync
        );
    }

    #[test]
    fn virtual_file_group_descriptor_encodes_size_and_utf16_name() {
        let entry = FileManifestEntry {
            relative_path: "archive.iso".into(),
            size_bytes: 0x0000_0001_0000_1234,
            blake3_root: [0; 32],
            chunk_count: 10,
        };
        let desc = build_file_descriptor(&entry);
        let size_hi = desc.nFileSizeHigh;
        let size_lo = desc.nFileSizeLow;
        let name_buf = desc.cFileName;
        assert_eq!(size_hi, 1);
        assert_eq!(size_lo, 0x0000_1234);
        let name_end = name_buf
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(name_buf.len());
        assert_eq!(
            String::from_utf16_lossy(&name_buf[..name_end]),
            "archive.iso"
        );

        let fgd = serialize_file_group_descriptor(&[entry]);
        assert_eq!(fgd.len(), 4 + std::mem::size_of::<FILEDESCRIPTORW>());
        assert_eq!(u32::from_le_bytes([fgd[0], fgd[1], fgd[2], fgd[3]]), 1);
    }
}
