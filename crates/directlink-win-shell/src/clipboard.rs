use bytes::Bytes;
use directlink_proto::ClipboardFormat;

/// Default payload size threshold above which clipboard sync requests 1-click HUD approval (5 MiB).
pub const CLIPBOARD_APPROVAL_THRESHOLD_BYTES: u64 = 5 * 1024 * 1024;

/// Policy decision for incoming universal clipboard payloads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClipboardAction {
    AutoSync,
    RequireUserApproval,
}

/// Evaluate whether an incoming clipboard offer should auto-sync or show a privacy banner.
pub fn evaluate_clipboard_policy(format: &ClipboardFormat, byte_len: u64) -> ClipboardAction {
    match format {
        // Delayed virtual Explorer file offers transfer 0 bytes eagerly!
        ClipboardFormat::VirtualFiles { .. } => ClipboardAction::AutoSync,
        _ if byte_len > CLIPBOARD_APPROVAL_THRESHOLD_BYTES => ClipboardAction::RequireUserApproval,
        _ => ClipboardAction::AutoSync,
    }
}

/// Pending clipboard item awaiting user approval or paste.
#[derive(Debug, Clone)]
pub struct PendingClipboardItem {
    pub format: ClipboardFormat,
    pub data: Bytes,
    pub action: ClipboardAction,
}
