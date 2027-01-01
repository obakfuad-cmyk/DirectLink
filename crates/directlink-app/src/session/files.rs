//! File transfer, the same in both directions.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use directlink_files::{
    hash_file_merkle, sanitize_jailed_path, FileError, StreamingFileReceiver, CHUNK_SIZE_BYTES,
};
use directlink_net::DirectLinkSession;
use directlink_proto::{ControlMessage, FileManifestEntry, P4ChunkHeader};
use tokio::io::AsyncReadExt;
use tokio::sync::mpsc;

use super::*;

/// Which way the files go.
#[derive(Debug, Clone, Copy)]
pub(super) enum Direction {
    ToHost,
    /// The host's one-way streams carry video, so files use two-way streams.
    ToViewer,
}

impl Direction {
    async fn open(self, session: &DirectLinkSession) -> Option<quinn::SendStream> {
        match self {
            Self::ToHost => session.open_p4_stream().await.ok(),
            Self::ToViewer => session.inner().open_bi().await.ok().map(|(tx, _)| tx),
        }
    }

    async fn accept(self, session: &DirectLinkSession) -> Option<quinn::RecvStream> {
        match self {
            Self::ToHost => session.accept_p4_stream().await.ok(),
            Self::ToViewer => session.inner().accept_bi().await.ok().map(|(_, rx)| rx),
        }
    }
}

/// Queue of control messages to the other side.
pub(super) trait Outbox {
    fn post(&self, msg: ControlMessage) -> impl Future<Output = ()> + Send;
}

impl Outbox for mpsc::Sender<ControlMessage> {
    async fn post(&self, msg: ControlMessage) {
        let _ = self.send(msg).await;
    }
}

impl Outbox for mpsc::UnboundedSender<ControlMessage> {
    async fn post(&self, msg: ControlMessage) {
        let _ = self.send(msg);
    }
}

/// Transfers of one connection. Those still open when it ends count as failed.
struct OpenTransfers {
    shared: Arc<Shared>,
    ids: Vec<[u8; 16]>,
}

impl OpenTransfers {
    fn add(&mut self, id: [u8; 16], name: String, incoming: bool) {
        self.ids.push(id);
        self.shared.update(|s| s.add_transfer(Transfer { id, name, incoming, status: TransferStatus::Preparing }));
    }
}

impl Drop for OpenTransfers {
    fn drop(&mut self) {
        for id in &self.ids {
            finish(&self.shared, id, Err("Disconnected.".into()));
        }
    }
}

/// Record how a transfer ended. The first verdict stays.
pub(super) fn finish(shared: &Shared, id: &[u8; 16], result: Result<(), String>) {
    shared.update(|s| {
        if let Some(t) = s.transfer_mut(id) {
            if matches!(t.status, TransferStatus::Preparing | TransferStatus::Active { .. }) {
                t.status = match result {
                    Ok(()) => TransferStatus::Done,
                    Err(e) => TransferStatus::Failed(e),
                };
            }
        }
    });
}

/// Shows how far a transfer is, a few times a second.
struct Progress<'a> {
    shared: &'a Shared,
    id: [u8; 16],
    total: u64,
    started: Instant,
    reported: Instant,
}

impl<'a> Progress<'a> {
    fn new(shared: &'a Shared, id: [u8; 16], total: u64) -> Self {
        Self { shared, id, total, started: Instant::now(), reported: Instant::now() }
    }

    fn report(&mut self, done: u64) {
        if self.reported.elapsed() > Duration::from_millis(100) {
            self.reported = Instant::now();
            let status = active_status(done, self.total, self.started);
            self.shared.update(|s| {
                if let Some(t) = s.transfer_mut(&self.id) {
                    t.status = status;
                }
            });
        }
    }
}

pub(super) async fn send_files(
    direction: Direction,
    session: DirectLinkSession,
    shared: Arc<Shared>,
    out: impl Outbox,
    mut files: mpsc::UnboundedReceiver<PathBuf>,
) {
    let mut open = OpenTransfers { shared: Arc::clone(&shared), ids: Vec::new() };
    while let Some(path) = files.recv().await {
        let id: [u8; 16] = rand::random();
        let name = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
        open.add(id, name.clone(), false);
        // The receiver reports back once it has checked the file. Until then it is in progress.
        if let Err(e) = send_file(direction, &session, &shared, &out, &path, name, id).await {
            finish(&shared, &id, Err(e));
        }
    }
}

async fn send_file(
    direction: Direction,
    session: &DirectLinkSession,
    shared: &Shared,
    out: &impl Outbox,
    path: &Path,
    name: String,
    transfer_id: [u8; 16],
) -> Result<(), String> {
    let interrupted = || "The transfer was interrupted.".to_owned();
    let unreadable = |e: std::io::Error| format!("The file could not be read: {e}");
    if tokio::fs::metadata(path).await.map_err(unreadable)?.is_dir() {
        return Err("Folders can't be sent. Zip it first.".into());
    }
    let hash_path = path.to_owned();
    let manifest = tokio::task::spawn_blocking(move || hash_file_merkle(&hash_path, CHUNK_SIZE_BYTES))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| format!("The file could not be read: {e}"))?;
    let total = manifest.file_size;
    // Opened before announcing it, because the receiver then waits for the data.
    let mut file = tokio::fs::File::open(path).await.map_err(unreadable)?;
    out.post(ControlMessage::FileTransferManifest {
        transfer_id,
        entries: vec![FileManifestEntry {
            relative_path: name,
            size_bytes: total,
            blake3_root: manifest.merkle_root,
            chunk_count: manifest.chunk_hashes.len() as u32,
        }],
        total_bytes: total,
        chunk_size_bytes: CHUNK_SIZE_BYTES as u32,
    })
    .await;
    let mut stream = direction.open(session).await.ok_or_else(interrupted)?;
    let mut progress = Progress::new(shared, transfer_id, total);
    let mut sent = 0u64;
    let mut chunk = vec![0u8; CHUNK_SIZE_BYTES];
    for (index, hash) in manifest.chunk_hashes.iter().enumerate() {
        let len = (total - sent).min(CHUNK_SIZE_BYTES as u64) as usize;
        file.read_exact(&mut chunk[..len]).await.map_err(unreadable)?;
        let header = P4ChunkHeader {
            transfer_id,
            file_index: 0,
            chunk_index: index as u32,
            chunk_len: len as u32,
            blake3_chunk_hash: *hash,
        };
        session
            .send_p4_chunk_paced(&mut stream, &header, &chunk[..len])
            .await
            .map_err(|_| interrupted())?;
        sent += len as u64;
        progress.report(sent);
    }
    let _ = stream.finish();
    let _ = stream.stopped().await;
    Ok(())
}

pub(super) struct IncomingFile {
    transfer_id: [u8; 16],
    name: String,
    size: u64,
    root: [u8; 32],
    chunks: u32,
}

impl IncomingFile {
    pub(super) fn new(transfer_id: [u8; 16], entries: Vec<FileManifestEntry>) -> Option<Self> {
        entries.into_iter().next().map(|e| Self {
            transfer_id,
            name: e.relative_path,
            size: e.size_bytes,
            root: e.blake3_root,
            chunks: e.chunk_count,
        })
    }
}

/// Save announced files in the drop folder, as long as `allowed` says so.
pub(super) async fn receive_files(
    direction: Direction,
    session: DirectLinkSession,
    shared: Arc<Shared>,
    out: impl Outbox,
    mut files: mpsc::Receiver<IncomingFile>,
    allowed: impl Fn() -> bool,
) {
    let mut open = OpenTransfers { shared: Arc::clone(&shared), ids: Vec::new() };
    while let Some(file) = files.recv().await {
        // The sender opens one stream per manifest, in the same order.
        let Some(mut stream) = direction.accept(&session).await else { return };
        let result = if allowed() {
            receive_file(&shared, &mut open, &mut stream, &file).await
        } else {
            Err("That PC does not accept files.".to_owned())
        };
        if result.is_err() {
            let _ = stream.stop(0u32.into());
        }
        finish(&shared, &file.transfer_id, result.clone());
        out.post(ControlMessage::FileTransferResult {
            transfer_id: file.transfer_id,
            ok: result.is_ok(),
            message: result.err().unwrap_or_default(),
        })
        .await;
    }
}

async fn receive_file(
    shared: &Shared,
    open: &mut OpenTransfers,
    stream: &mut quinn::RecvStream,
    file: &IncomingFile,
) -> Result<(), String> {
    // Made when needed, because macOS asks the user before an app may use Downloads.
    tokio::task::block_in_place(|| std::fs::create_dir_all(&shared.drop_dir))
        .map_err(|e| format!("The folder for received files could not be opened: {e}"))?;
    let dest = sanitize_jailed_path(&shared.drop_dir, &file.name).map_err(|e| match e {
        FileError::UnsafePath(_) => "That file name is not allowed.".to_owned(),
        e => format!("The file could not be saved: {e}"),
    })?;
    let mut rx = StreamingFileReceiver::create(dest, file.size, file.root)
        .map_err(|e| format!("The file could not be saved: {e}"))?;
    open.add(file.transfer_id, clean_name(&file.name), true);
    let mut progress = Progress::new(shared, file.transfer_id, file.size);
    for _ in 0..file.chunks {
        let (header, data) = DirectLinkSession::recv_p4_chunk(stream)
            .await
            .map_err(|_| "The transfer was interrupted.".to_owned())?;
        // Disk writes can block.
        tokio::task::block_in_place(|| {
            rx.write_chunk(header.chunk_index, &header.blake3_chunk_hash, &data)
        })
        .map_err(|e| format!("The file could not be saved: {e}"))?;
        progress.report(rx.received());
    }
    tokio::task::block_in_place(|| rx.finalize())
        .map(|_| ())
        .map_err(|e| format!("The file did not arrive intact: {e}"))
}
