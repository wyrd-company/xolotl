//! The export spool: every exported exchange is written to disk, and synced,
//! before its bytes move on. A request body is spooled before it is sent
//! upstream, and each response chunk before the client gets it. The
//! destinations read finished exchanges from the spool and delete each one
//! only once they have stored it. This is the export's acceptance boundary:
//! what passed through xolotl is on disk, and stays there until every
//! destination has it.
//!
//! Layout under the spool directory:
//!
//! - `active/<id>`: an exchange still being written.
//! - `sink-<name>/<id>`: a finished exchange waiting for destination `<name>`.
//!   Each destination gets a hard link to the same file, so the data is
//!   stored once and freed when the last destination has it.
//! - `unreadable/<id>`: a file that could not be read, kept for an operator.
//!
//! A file is a sequence of records: a 12-byte header (kind, attempt, length,
//! CRC-32 of the data) and the data. A crash can leave a torn record at the
//! end of an active file; recovery cuts it off, marks the exchange as
//! interrupted, and finishes it.
// ---
// relationships:
//   implements: ../../docs/design/export.md
// ---

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::task::{Context, Poll};

use bytes::Bytes;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};

const HEADER: usize = 12;
/// Larger data is split over several records.
const MAX_RECORD: usize = 16 * 1024 * 1024;

/// What a record holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Kind {
    /// JSON [`Head`]: what the exchange is. The first record.
    Head = 1,
    /// Bytes of the request body, in order.
    Request = 2,
    /// Bytes of one attempt's response body, in order.
    Response = 3,
    /// JSON: one attempt's row, without its bodies, once it finished.
    Finished = 4,
    /// Recovery found the exchange unfinished after xolotl stopped.
    Interrupted = 5,
    /// The request body stream failed: UTF-8 text saying why.
    RequestError = 6,
}

impl Kind {
    fn from_u8(b: u8) -> Option<Self> {
        Some(match b {
            1 => Self::Head,
            2 => Self::Request,
            3 => Self::Response,
            4 => Self::Finished,
            5 => Self::Interrupted,
            6 => Self::RequestError,
            _ => return None,
        })
    }
}

/// What an exchange is, written when it starts.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Head {
    /// `gateway`: a client key's request to an account; `forward`: a forward-proxy capture.
    pub source: String,
    pub client_id: String,
    pub endpoint: String,
    pub started_at: String,
    pub trace_id: String,
    /// The forward-proxy upstream host.
    #[serde(default)]
    pub host: String,
}

/// One attempt of an exchange, as read back.
#[derive(Debug, Default, Clone)]
pub struct Attempt {
    pub response: Vec<u8>,
    pub finished: Option<Vec<u8>>,
}

/// An exchange as read back from the spool.
#[derive(Debug, Default, Clone)]
pub struct Stored {
    pub head: Option<Head>,
    pub request: Vec<u8>,
    pub request_error: Option<String>,
    pub attempts: BTreeMap<u16, Attempt>,
    pub interrupted: bool,
}

/// Why the spool would not take an exchange.
#[derive(Debug, thiserror::Error)]
pub enum Refused {
    #[error("the export spool is full ({used} of {limit} bytes); exchanges wait for a destination")]
    Full { used: u64, limit: u64 },
    #[error("the export spool failed: {0}")]
    Io(#[from] io::Error),
}

/// The spool directory, shared by the capture and the destinations.
pub struct Spool {
    root: PathBuf,
    limit: u64,
    /// Bytes of the files in the spool, each counted once.
    used: AtomicU64,
    /// Serializes link removals so that the last link's size is subtracted once.
    release: Mutex<()>,
    notify: Vec<(&'static str, Arc<tokio::sync::Notify>)>,
}

impl Spool {
    /// Open the spool at `root` for the destinations `sinks`, creating its
    /// directories, and finish the exchanges an earlier run left unfinished.
    pub fn open(root: &Path, limit: u64, sinks: &[&'static str]) -> io::Result<Arc<Self>> {
        for dir in ["active", "unreadable"].into_iter().map(str::to_string).chain(sinks.iter().map(|s| format!("sink-{s}"))) {
            // The spool holds prompts: only xolotl's user may read it.
            std::os::unix::fs::DirBuilderExt::mode(fs::DirBuilder::new().recursive(true), 0o700).create(root.join(dir))?;
        }
        let notify = sinks.iter().map(|s| (*s, Arc::new(tokio::sync::Notify::new()))).collect();
        let spool = Arc::new(Self { root: root.to_path_buf(), limit, used: AtomicU64::new(0), release: Mutex::new(()), notify });
        spool.used.store(spool.measure()?, Ordering::Release);
        let mut recovered = 0;
        for entry in fs::read_dir(root.join("active"))? {
            let path = entry?.path();
            recover(&path)?;
            spool.seal(&path)?;
            recovered += 1;
        }
        if recovered > 0 {
            tracing::warn!(exchanges = recovered, "export spool: exchanges unfinished when xolotl stopped are exported as interrupted");
        }
        let others: Vec<String> = fs::read_dir(root)?
            .filter_map(|e| e.ok()?.file_name().into_string().ok())
            .filter(|n| n.starts_with("sink-") && !sinks.iter().any(|s| n == &format!("sink-{s}")))
            .collect();
        for dir in others {
            if fs::read_dir(root.join(&dir))?.next().is_some() {
                tracing::warn!(dir, "export spool: exchanges wait for a destination that is no longer configured; they are kept");
            }
        }
        Ok(spool)
    }

    /// Bytes of every file once, whatever its links.
    fn measure(&self) -> io::Result<u64> {
        use std::os::unix::fs::MetadataExt;
        let mut seen = std::collections::HashSet::new();
        let mut total = 0;
        for dir in fs::read_dir(&self.root)? {
            let dir = dir?.path();
            if !dir.is_dir() {
                continue;
            }
            for file in fs::read_dir(&dir)? {
                let meta = file?.metadata()?;
                if meta.is_file() && seen.insert(meta.ino()) {
                    total += meta.len();
                }
            }
        }
        Ok(total)
    }

    pub fn used(&self) -> u64 {
        self.used.load(Ordering::Acquire)
    }

    pub fn limit(&self) -> u64 {
        self.limit
    }

    /// Start an exchange. Refused when the spool is full: the caller must
    /// then refuse the request before any of it moves on.
    pub fn begin(self: &Arc<Self>, head: &Head) -> Result<Arc<Entry>, Refused> {
        let used = self.used();
        if used >= self.limit {
            return Err(Refused::Full { used, limit: self.limit });
        }
        let id = uuid::Uuid::now_v7().to_string();
        let path = self.root.join("active").join(&id);
        let head = serde_json::to_vec(head).map_err(io::Error::other)?;
        Ok(Arc::new(Entry {
            spool: self.clone(),
            id,
            path,
            file: Mutex::new(File::Unopened(head)),
            failed: AtomicBool::new(false),
            sealed: AtomicBool::new(false),
        }))
    }

    /// Hand a finished file to every destination, then remove it from `active`.
    fn seal(&self, path: &Path) -> io::Result<()> {
        let name = path.file_name().ok_or_else(|| io::Error::other("spool path without a name"))?;
        for (sink, notify) in &self.notify {
            let dir = self.root.join(format!("sink-{sink}"));
            match fs::hard_link(path, dir.join(name)) {
                Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(e),
                _ => {}
            }
            sync_dir(&dir)?;
            notify.notify_one();
        }
        // A destination may have delivered the exchange before the active link is removed.
        self.release(path)
    }

    /// The finished exchanges waiting for `sink`, oldest first.
    pub fn ready(&self, sink: &str) -> io::Result<Vec<PathBuf>> {
        let mut files: Vec<PathBuf> = fs::read_dir(self.root.join(format!("sink-{sink}")))?
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.extension().is_none())
            .collect();
        // Ids are UUIDv7: their names sort by time.
        files.sort();
        Ok(files)
    }

    /// Record the exchanges of the batch `sink` is about to deliver, so that
    /// after a restart it tries the same batch again: a destination that
    /// drops a repeated batch knows it only by its exchanges.
    pub fn pin(&self, sink: &str, names: &[String]) -> io::Result<()> {
        let path = self.root.join(format!("batch-{sink}"));
        let tmp = path.with_extension("tmp");
        let mut file =
            std::os::unix::fs::OpenOptionsExt::mode(OpenOptions::new().write(true).create(true).truncate(true), 0o600).open(&tmp)?;
        file.write_all(names.join("\n").as_bytes())?;
        file.sync_data()?;
        fs::rename(&tmp, &path)?;
        sync_dir(&self.root)
    }

    /// The pinned batch of `sink`: every exchange it was pinned with, which
    /// names it to the destination even when some were released since, and
    /// those still waiting.
    pub fn pinned(&self, sink: &str) -> io::Result<(Vec<String>, Vec<PathBuf>)> {
        let text = match fs::read_to_string(self.root.join(format!("batch-{sink}"))) {
            Ok(t) => t,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Default::default()),
            Err(e) => return Err(e),
        };
        let dir = self.root.join(format!("sink-{sink}"));
        let names: Vec<String> = text.lines().filter(|n| !n.is_empty() && !n.contains('/')).map(str::to_string).collect();
        let waiting = names.iter().map(|n| dir.join(n)).filter(|p| p.exists()).collect();
        Ok((names, waiting))
    }

    /// `sink` delivered its pinned batch.
    pub fn unpin(&self, sink: &str) -> io::Result<()> {
        match fs::remove_file(self.root.join(format!("batch-{sink}"))) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    }

    /// Wakes when an exchange is handed to `sink`.
    pub fn notified(&self, sink: &str) -> Arc<tokio::sync::Notify> {
        self.notify.iter().find(|(s, _)| *s == sink).map(|(_, n)| n.clone()).unwrap_or_default()
    }

    /// Remove a link to an exchange and free its bytes once the last link is gone.
    pub fn release(&self, path: &Path) -> io::Result<()> {
        use std::os::unix::fs::MetadataExt;
        let _guard = self.release.lock();
        let meta = fs::metadata(path)?;
        fs::remove_file(path)?;
        if meta.nlink() == 1 {
            self.used.fetch_sub(meta.len().min(self.used()), Ordering::AcqRel);
        }
        if let Some(dir) = path.parent() {
            sync_dir(dir)?;
        }
        Ok(())
    }

    /// Move a file that can't be read out of a destination's way, keeping it.
    pub fn set_aside(&self, path: &Path) -> io::Result<PathBuf> {
        let name = path.file_name().ok_or_else(|| io::Error::other("spool path without a name"))?;
        let to = self.root.join("unreadable").join(name);
        match fs::hard_link(path, &to) {
            Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(e),
            _ => {}
        }
        fs::remove_file(path)?;
        Ok(to)
    }
}

fn sync_dir(dir: &Path) -> io::Result<()> {
    fs::File::open(dir)?.sync_all()
}

/// One exchange being written.
pub struct Entry {
    spool: Arc<Spool>,
    id: String,
    path: PathBuf,
    file: Mutex<File>,
    /// A write failed: nothing more is accepted for this exchange.
    failed: AtomicBool,
    sealed: AtomicBool,
}

impl std::fmt::Debug for Entry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Entry").field("id", &self.id).finish_non_exhaustive()
    }
}

/// An entry's file: not created until its first write.
enum File {
    Unopened(Vec<u8>),
    Open(fs::File),
    Sealed,
}

fn frame(buf: &mut Vec<u8>, kind: Kind, attempt: u16, data: &[u8]) {
    buf.push(kind as u8);
    buf.push(0);
    buf.extend_from_slice(&attempt.to_le_bytes());
    buf.extend_from_slice(&(data.len() as u32).to_le_bytes());
    buf.extend_from_slice(&crc32fast::hash(data).to_le_bytes());
    buf.extend_from_slice(data);
}

impl Entry {
    fn root_active(&self) -> PathBuf {
        self.spool.root.join("active")
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    /// Make every later write fail, as a full or broken disk would.
    #[cfg(test)]
    pub fn break_for_test(&self) -> &Path {
        self.failed.store(true, Ordering::Release);
        &self.path
    }

    /// Append a record and sync it, on this thread.
    fn write_sync(&self, kind: Kind, attempt: u16, data: &[u8]) -> io::Result<()> {
        if self.failed.load(Ordering::Acquire) {
            return Err(io::Error::other("an earlier write to this exchange's spool file failed"));
        }
        let result = (|| {
            let mut guard = self.file.lock();
            let mut buf = Vec::new();
            if let File::Unopened(head) = &*guard {
                // The file is created by its first write, which begins with the head.
                let head = head.clone();
                frame(&mut buf, Kind::Head, 0, &head);
                let file =
                    std::os::unix::fs::OpenOptionsExt::mode(OpenOptions::new().create_new(true).append(true), 0o600).open(&self.path)?;
                *guard = File::Open(file);
                sync_dir(&self.root_active())?;
            }
            let File::Open(file) = &mut *guard else {
                return Err(io::Error::other("the exchange's spool file is already finished"));
            };
            let pieces: Vec<&[u8]> = if data.is_empty() { vec![data] } else { data.chunks(MAX_RECORD).collect() };
            buf.reserve(data.len() + HEADER * pieces.len());
            for piece in pieces {
                frame(&mut buf, kind, attempt, piece);
            }
            file.write_all(&buf)?;
            file.sync_data()?;
            self.spool.used.fetch_add(buf.len() as u64, Ordering::AcqRel);
            Ok(())
        })();
        if result.is_err() {
            self.failed.store(true, Ordering::Release);
        }
        result
    }

    /// Append a record and wait until it is on disk.
    pub async fn write(self: &Arc<Self>, kind: Kind, attempt: u16, data: Bytes) -> io::Result<()> {
        let entry = self.clone();
        tokio::task::spawn_blocking(move || entry.write_sync(kind, attempt, &data)).await.map_err(io::Error::other)?
    }

    /// The exchange is finished: hand it to the destinations. Runs once.
    pub fn seal_sync(&self) {
        if self.sealed.swap(true, Ordering::AcqRel) {
            return;
        }
        let opened = matches!(std::mem::replace(&mut *self.file.lock(), File::Sealed), File::Open(_));
        if !opened {
            // Nothing was written: there is nothing to export.
            return;
        }
        if let Err(e) = self.spool.seal(&self.path) {
            // The file stays in `active`; the next start exports it as interrupted.
            tracing::error!(id = %self.id, error = %e, "export spool: could not hand a finished exchange to the destinations; it is exported after a restart");
        }
    }
}

/// A future that writes one record. Boxed so that streams can hold it.
pub type WriteFuture = Pin<Box<dyn Future<Output = io::Result<()>> + Send>>;

/// Holds an item until its record is on disk: the gate that keeps a chunk
/// from moving on before the spool has it.
pub struct Gate<T> {
    pending: Option<(WriteFuture, T)>,
}

impl<T> Default for Gate<T> {
    fn default() -> Self {
        Self { pending: None }
    }
}

impl<T: Unpin> Gate<T> {
    pub fn hold(&mut self, write: WriteFuture, item: T) {
        self.pending = Some((write, item));
    }

    pub fn is_holding(&self) -> bool {
        self.pending.is_some()
    }

    /// The held item once its write is done, with the write's result.
    pub fn poll_release(&mut self, cx: &mut Context<'_>) -> Poll<Option<(io::Result<()>, T)>> {
        let Some((write, _)) = &mut self.pending else { return Poll::Ready(None) };
        let result = std::task::ready!(write.as_mut().poll(cx));
        let (_, item) = self.pending.take().expect("held");
        Poll::Ready(Some((result, item)))
    }
}

/// Read an exchange's file.
pub fn read(path: &Path) -> io::Result<Stored> {
    let mut data = Vec::new();
    fs::File::open(path)?.read_to_end(&mut data)?;
    let (records, valid) = parse(&data);
    if valid < data.len() {
        return Err(io::Error::new(io::ErrorKind::InvalidData, format!("torn or corrupt record at byte {valid}")));
    }
    let mut stored = Stored::default();
    for (kind, attempt, body) in records {
        match kind {
            Kind::Head => stored.head = Some(serde_json::from_slice(body).map_err(io::Error::other)?),
            Kind::Request => stored.request.extend_from_slice(body),
            Kind::RequestError => stored.request_error = Some(String::from_utf8_lossy(body).into_owned()),
            Kind::Response => stored.attempts.entry(attempt).or_default().response.extend_from_slice(body),
            Kind::Finished => stored.attempts.entry(attempt).or_default().finished = Some(body.to_vec()),
            Kind::Interrupted => stored.interrupted = true,
        }
    }
    Ok(stored)
}

/// A record: its kind, attempt and data.
type Record<'a> = (Kind, u16, &'a [u8]);

/// The records of `data`, and how many bytes of it are whole records.
fn parse(data: &[u8]) -> (Vec<Record<'_>>, usize) {
    let mut records = Vec::new();
    let mut at = 0;
    while data.len() - at >= HEADER {
        let h = &data[at..at + HEADER];
        let Some(kind) = Kind::from_u8(h[0]) else { break };
        let attempt = u16::from_le_bytes([h[2], h[3]]);
        let len = u32::from_le_bytes([h[4], h[5], h[6], h[7]]) as usize;
        let crc = u32::from_le_bytes([h[8], h[9], h[10], h[11]]);
        let Some(body) = data.get(at + HEADER..at + HEADER + len) else { break };
        if crc32fast::hash(body) != crc {
            break;
        }
        records.push((kind, attempt, body));
        at += HEADER + len;
    }
    (records, at)
}

/// Cut a torn record off an unfinished file and mark it interrupted.
fn recover(path: &Path) -> io::Result<()> {
    let mut data = Vec::new();
    fs::File::open(path)?.read_to_end(&mut data)?;
    let (_, valid) = parse(&data);
    let file = OpenOptions::new().write(true).open(path)?;
    file.set_len(valid as u64)?;
    drop(file);
    let mut file = OpenOptions::new().append(true).open(path)?;
    let mut buf = vec![Kind::Interrupted as u8, 0, 0, 0, 0, 0, 0, 0];
    buf.extend_from_slice(&crc32fast::hash(&[]).to_le_bytes());
    file.write_all(&buf)?;
    file.sync_all()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn head() -> Head {
        Head { source: "gateway".into(), client_id: "team/a".into(), endpoint: "/v1/messages".into(), ..Default::default() }
    }

    #[tokio::test]
    async fn an_exchange_reaches_every_destination_and_is_freed_by_the_last() {
        let dir = tempfile::tempdir().unwrap();
        let spool = Spool::open(dir.path(), 1 << 30, &["a", "b"]).unwrap();
        let entry = spool.begin(&head()).unwrap();
        let binary: Vec<u8> = (0..=255).collect();
        entry.write(Kind::Request, 0, Bytes::from(binary.clone())).await.unwrap();
        entry.write(Kind::Response, 1, Bytes::from_static(b"he")).await.unwrap();
        entry.write(Kind::Response, 1, Bytes::from_static(b"llo")).await.unwrap();
        entry.write(Kind::Finished, 1, Bytes::from_static(b"{}")).await.unwrap();
        entry.seal_sync();
        assert!(fs::read_dir(dir.path().join("active")).unwrap().next().is_none());
        let a = spool.ready("a").unwrap();
        let b = spool.ready("b").unwrap();
        assert_eq!((a.len(), b.len()), (1, 1));
        let stored = read(&a[0]).unwrap();
        assert_eq!(stored.head, Some(head()));
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(fs::metadata(&a[0]).unwrap().permissions().mode() & 0o777, 0o600, "prompts are for xolotl's user only");
        assert_eq!(fs::metadata(dir.path().join("sink-a")).unwrap().permissions().mode() & 0o777, 0o700);
        assert_eq!(stored.request, binary);
        assert_eq!(stored.attempts[&1].response, b"hello");
        assert!(!stored.interrupted);
        let used = spool.used();
        assert!(used > 0);
        spool.release(&a[0]).unwrap();
        assert_eq!(spool.used(), used, "b still holds it");
        spool.release(&b[0]).unwrap();
        assert_eq!(spool.used(), 0);
    }

    #[tokio::test]
    async fn a_full_spool_refuses_new_exchanges() {
        let dir = tempfile::tempdir().unwrap();
        let spool = Spool::open(dir.path(), 64, &["a"]).unwrap();
        let entry = spool.begin(&head()).unwrap();
        entry.write(Kind::Request, 0, Bytes::from(vec![b'x'; 100])).await.unwrap();
        assert!(matches!(spool.begin(&head()), Err(Refused::Full { .. })));
        entry.seal_sync();
        spool.release(&spool.ready("a").unwrap()[0]).unwrap();
        spool.begin(&head()).expect("room again once delivered");
    }

    #[tokio::test]
    async fn an_unfinished_exchange_is_recovered_as_interrupted_without_its_torn_tail() {
        let dir = tempfile::tempdir().unwrap();
        {
            let spool = Spool::open(dir.path(), 1 << 30, &["a"]).unwrap();
            let entry = spool.begin(&head()).unwrap();
            entry.write(Kind::Request, 0, Bytes::from_static(b"question")).await.unwrap();
            entry.write(Kind::Response, 1, Bytes::from_static(b"partial answer")).await.unwrap();
            // A crash in the middle of the next write.
            let mut f = OpenOptions::new().append(true).open(dir.path().join("active").join(entry.id())).unwrap();
            f.write_all(&[3, 0, 1, 0, 100, 0, 0, 0, 1, 2]).unwrap();
            std::mem::forget(entry);
        }
        let spool = Spool::open(dir.path(), 1 << 30, &["a"]).unwrap();
        let ready = spool.ready("a").unwrap();
        assert_eq!(ready.len(), 1);
        let stored = read(&ready[0]).unwrap();
        assert!(stored.interrupted);
        assert_eq!(stored.request, b"question");
        assert_eq!(stored.attempts[&1].response, b"partial answer");
        assert!(stored.attempts[&1].finished.is_none());
        assert!(spool.used() > 0, "a restart counts what waits");
    }

    #[test]
    fn a_corrupt_record_is_an_error_not_a_short_read() {
        let dir = tempfile::tempdir().unwrap();
        let spool = Spool::open(dir.path(), 1 << 30, &["a"]).unwrap();
        let entry = spool.begin(&head()).unwrap();
        entry.write_sync(Kind::Request, 0, b"abc").unwrap();
        entry.seal_sync();
        let path = &spool.ready("a").unwrap()[0];
        let mut data = fs::read(path).unwrap();
        let last = data.len() - 1;
        data[last] ^= 1;
        fs::write(path, data).unwrap();
        assert_eq!(read(path).unwrap_err().kind(), io::ErrorKind::InvalidData);
    }
}
