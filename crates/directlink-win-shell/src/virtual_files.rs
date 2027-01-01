use directlink_proto::FileManifestEntry;
use windows::Win32::UI::Shell::{FILEDESCRIPTORW, FD_FILESIZE, FD_ATTRIBUTES};
use windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_NORMAL;

/// Build a native Windows Shell `FILEDESCRIPTORW` entry for delayed-render
/// `CFSTR_FILEDESCRIPTORW` + `CFSTR_FILECONTENTS` `Ctrl+C` / `Ctrl+V` Explorer transfers.
pub fn build_file_descriptor(entry: &FileManifestEntry) -> FILEDESCRIPTORW {
    let mut desc = FILEDESCRIPTORW {
        dwFlags: (FD_FILESIZE.0 | FD_ATTRIBUTES.0) as u32,
        dwFileAttributes: FILE_ATTRIBUTE_NORMAL.0,
        nFileSizeHigh: (entry.size_bytes >> 32) as u32,
        nFileSizeLow: (entry.size_bytes & 0xFFFF_FFFF) as u32,
        ..Default::default()
    };

    let wide: Vec<u16> = entry.relative_path.encode_utf16().collect();
    let mut name_buf = [0u16; 260];
    let copy_len = wide.len().min(name_buf.len().saturating_sub(1));
    name_buf[..copy_len].copy_from_slice(&wide[..copy_len]);
    desc.cFileName = name_buf;
    desc
}

/// Serialize a `FILEGROUPDESCRIPTORW`-compatible byte buffer (`cItems: u32` + descriptors).
pub fn serialize_file_group_descriptor(entries: &[FileManifestEntry]) -> Vec<u8> {
    let desc_size = std::mem::size_of::<FILEDESCRIPTORW>();
    let mut out = Vec::with_capacity(4 + entries.len() * desc_size);
    out.extend_from_slice(&(entries.len() as u32).to_le_bytes());
    for entry in entries {
        let desc = build_file_descriptor(entry);
        // SAFETY: FILEDESCRIPTORW is a POD Win32 struct read as raw bytes for clipboard HGLOBAL upload.
        let bytes = unsafe {
            std::slice::from_raw_parts((&desc as *const FILEDESCRIPTORW).cast::<u8>(), desc_size)
        };
        out.extend_from_slice(bytes);
    }
    out
}
