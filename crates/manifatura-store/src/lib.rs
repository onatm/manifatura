//! Session stores: append-only JSONL and in-memory.
//!
//! [`JsonlStore`] keeps one file per session, `<dir>/<session-id>.jsonl`, one [`Entry`] per
//! line, starting with the header, and a session's latest label beside it in
//! `<session-id>.label`, so listing reads no more than each file's first line. Every append is
//! handed to the OS, so it survives a killed process; nothing calls `fsync` unless
//! [`JsonlStore::sync`] asks for it, so sessions do not wear flash storage.
//!
//! One process writes a session at a time: the store holds a lock on `<session-id>.lock` while
//! it writes the session, so another process that opens it gets a [`StoreError::conflict`]
//! naming the process that holds it. Another `JsonlStore` on the same directory, even in the
//! same process, conflicts too. Runtimes sharing one store share its claims: keeping them to one
//! writer per session is the app's job.
//!
//! ```sh
//! jq -c 'select(.type == "message") | .message' ~/.local/share/app/sessions/<id>.jsonl
//! ```

#![warn(missing_debug_implementations, missing_docs)]
#![cfg_attr(docsrs, feature(doc_cfg))]

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, BufWriter, ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
pub use manifatura_core::{Entry, MemoryStore, Record, SessionId, SessionMeta, Store, StoreError};

/// Open file handles kept for appends. Beyond this, idle handles are closed, so an app with
/// many sessions does not run out of descriptors.
const MAX_OPEN: usize = 32;

/// Sessions as JSON lines, one file per session in a directory.
pub struct JsonlStore {
    dir: PathBuf,
    sync: bool,
    open: Arc<Mutex<Files>>,
}

/// What a store keeps open.
#[derive(Default)]
struct Files {
    /// Handles for appends.
    writers: HashMap<SessionId, BufWriter<File>>,
    /// The locks this store holds, with the number of claims on each: 0 for one taken by an
    /// append alone.
    locks: HashMap<SessionId, (File, usize)>,
}

impl std::fmt::Debug for JsonlStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("JsonlStore")
            .field("dir", &self.dir)
            .field("sync", &self.sync)
            .finish_non_exhaustive()
    }
}

impl JsonlStore {
    /// Uses (and creates) `dir`.
    pub fn new(dir: impl Into<PathBuf>) -> std::io::Result<Self> {
        let dir = dir.into();
        std::fs::create_dir_all(&dir)?;
        Ok(Self {
            dir,
            sync: false,
            open: Arc::default(),
        })
    }

    /// Calls `fsync` after every append, so appends also survive a power cut. Off by default.
    pub fn sync(mut self, on: bool) -> Self {
        self.sync = on;
        self
    }

    /// The directory the session files are in.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// The file holding `session`.
    pub fn path(&self, session: &SessionId) -> PathBuf {
        self.dir.join(format!("{session}.jsonl"))
    }

    /// The file a process writing `session` holds a lock on.
    pub fn lock_path(&self, session: &SessionId) -> PathBuf {
        self.dir.join(format!("{session}.lock"))
    }

    /// The file holding `session`'s latest label, which [`list`](Store::list) reads.
    pub fn label_path(&self, session: &SessionId) -> PathBuf {
        self.dir.join(format!("{session}.label"))
    }

    fn checked_path(&self, session: &SessionId) -> Result<PathBuf, StoreError> {
        if !session.is_path_safe() {
            return Err(StoreError::new(format!(
                "session id {session:?} is not usable as a file name"
            )));
        }
        Ok(self.path(session))
    }

    async fn blocking<T: Send + 'static>(
        &self,
        f: impl FnOnce(&mut Files) -> Result<T, StoreError> + Send + 'static,
    ) -> Result<T, StoreError> {
        let open = self.open.clone();
        tokio::task::spawn_blocking(move || f(&mut open.lock().unwrap()))
            .await
            .map_err(|e| StoreError::with_source("the store task failed", e))?
    }
}

#[async_trait]
impl Store for JsonlStore {
    async fn append(&self, session: &SessionId, entries: &[Entry]) -> Result<(), StoreError> {
        let path = self.checked_path(session)?;
        let mut buf = Vec::new();
        for e in entries {
            serde_json::to_writer(&mut buf, e)?;
            buf.push(b'\n');
        }
        let label = entries.iter().rev().find_map(|e| match &e.record {
            Record::Label { name } => Some(name.clone()),
            _ => None,
        });
        let label_path = self.label_path(session);
        let session = session.clone();
        let sync = self.sync;
        let lock_path = self.lock_path(&session);
        self.blocking(move |files| {
            hold(&mut files.locks, &session, &lock_path)?;
            let open = &mut files.writers;
            if !open.contains_key(&session) {
                if open.len() >= MAX_OPEN {
                    open.clear();
                }
                let file = OpenOptions::new()
                    .create(true)
                    .read(true)
                    .append(true)
                    .open(&path)?;
                end_with_newline(&file)?;
                open.insert(session.clone(), BufWriter::with_capacity(16 * 1024, file));
            }
            let w = open.get_mut(&session).unwrap();
            let written = w.write_all(&buf).and_then(|()| w.flush()).and_then(|()| {
                if sync {
                    w.get_ref().sync_data()
                } else {
                    Ok(())
                }
            });
            if let Err(e) = written {
                // Part of the batch may be in the file, and the rest still buffered. Drop the
                // buffer unwritten, so the file is opened again, and a torn last line mended,
                // before the next append.
                if let Some(w) = open.remove(&session) {
                    let _ = w.into_parts();
                }
                return Err(e.into());
            }
            if let Some(label) = label {
                // Whole or not at all: a reader never sees half a label.
                let tmp = label_path.with_extension("label.tmp");
                std::fs::write(&tmp, label)?;
                std::fs::rename(&tmp, &label_path)?;
            }
            Ok(())
        })
        .await
    }

    async fn load(&self, session: &SessionId) -> Result<Vec<Entry>, StoreError> {
        let path = self.checked_path(session)?;
        let session = session.clone();
        self.blocking(move |files| {
            if let Some(w) = files.writers.get_mut(&session) {
                w.flush()?;
            }
            read_entries(&path)
        })
        .await
    }

    async fn delete(&self, session: &SessionId) -> Result<bool, StoreError> {
        let path = self.checked_path(session)?;
        let label = self.label_path(session);
        let lock_path = self.lock_path(session);
        let session = session.clone();
        self.blocking(move |files| {
            // Not a session another process is writing.
            hold(&mut files.locks, &session, &lock_path)?;
            // A handle kept open would write the file back on the next append.
            files.writers.remove(&session);
            let _ = std::fs::remove_file(&label);
            let _ = std::fs::remove_file(&lock_path);
            files.locks.remove(&session);
            match std::fs::remove_file(&path) {
                Ok(()) => Ok(true),
                Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
                Err(e) => Err(e.into()),
            }
        })
        .await
    }

    async fn list(&self) -> Result<Vec<SessionMeta>, StoreError> {
        let dir = self.dir.clone();
        self.blocking(move |files| {
            for w in files.writers.values_mut() {
                w.flush()?;
            }
            let mut out = Vec::new();
            for item in std::fs::read_dir(&dir)? {
                let path = item?.path();
                let Some(id) = path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .and_then(|n| n.strip_suffix(".jsonl"))
                else {
                    continue;
                };
                let mut meta =
                    manifatura_core::session_meta(SessionId::from(id), &read_header(&path)?);
                meta.updated = modified_ms(&path).unwrap_or(0);
                meta.label = std::fs::read_to_string(path.with_extension("label")).ok();
                out.push(meta);
            }
            out.sort_by(|a, b| a.id.cmp(&b.id));
            Ok(out)
        })
        .await
    }

    async fn claim(&self, session: &SessionId) -> Result<(), StoreError> {
        self.checked_path(session)?;
        let lock_path = self.lock_path(session);
        let session = session.clone();
        self.blocking(move |files| {
            hold(&mut files.locks, &session, &lock_path)?.1 += 1;
            Ok(())
        })
        .await
    }

    async fn release(&self, session: &SessionId) {
        let lock_path = self.lock_path(session);
        let session = session.clone();
        let _ = self
            .blocking(move |files| {
                if let Some((_, claims)) = files.locks.get_mut(&session) {
                    if *claims > 1 {
                        *claims -= 1;
                    } else {
                        // Removed while still held, so no one else locks the file going away;
                        // closing it then lets the lock go.
                        let _ = std::fs::remove_file(&lock_path);
                        files.locks.remove(&session);
                    }
                }
                Ok(())
            })
            .await;
    }
}

/// Reads a session file. A torn final line (a crash mid-append) is ignored; corruption
/// anywhere else is an error.
/// Takes the lock on `session` for this store, unless it holds it already. Another process
/// holding it is a [`StoreError::conflict`]; a file system without locks lets every process
/// write.
fn hold<'a>(
    locks: &'a mut HashMap<SessionId, (File, usize)>,
    session: &SessionId,
    path: &Path,
) -> Result<&'a mut (File, usize), StoreError> {
    use std::fs::TryLockError;
    use std::io::{Read, Seek};
    while !locks.contains_key(session) {
        let mut file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(path)?;
        match file.try_lock() {
            // The holder before removed the file as it let go: lock the one at `path` now.
            Ok(()) if !is_at(&file, path) => continue,
            Ok(()) => {
                // Who holds it, for the message another process gets.
                file.set_len(0)?;
                write!(file, "{}", std::process::id())?;
            }
            Err(TryLockError::WouldBlock) => {
                let mut pid = String::new();
                let _ = file.rewind().and_then(|_| file.read_to_string(&mut pid));
                let by = match pid.trim() {
                    "" => "another process".to_string(),
                    pid => format!("another process ({pid})"),
                };
                return Err(StoreError::conflict(format!(
                    "session {session} is open for writing in {by}"
                )));
            }
            Err(TryLockError::Error(e)) if e.kind() == ErrorKind::Unsupported => {}
            Err(TryLockError::Error(e)) => return Err(e.into()),
        }
        locks.insert(session.clone(), (file, 0));
    }
    Ok(locks.get_mut(session).unwrap())
}

/// Whether `file` is still the file at `path`, not one removed since it was opened.
#[cfg(unix)]
fn is_at(file: &File, path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    match (file.metadata(), std::fs::metadata(path)) {
        (Ok(a), Ok(b)) => a.dev() == b.dev() && a.ino() == b.ino(),
        _ => false,
    }
}

/// Elsewhere a file open here cannot be removed, so it is the one at `path`.
#[cfg(not(unix))]
fn is_at(_: &File, _: &Path) -> bool {
    true
}

fn read_entries(path: &Path) -> Result<Vec<Entry>, StoreError> {
    let file = match File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e.into()),
    };
    let mut lines = BufReader::new(file).lines().peekable();
    let mut out = Vec::new();
    let mut n = 0;
    while let Some(line) = lines.next() {
        let line = line?;
        n += 1;
        if line.trim().is_empty() {
            continue;
        }
        match serde_json::from_str(&line) {
            Ok(e) => out.push(e),
            Err(_) if lines.peek().is_none() => break,
            Err(e) => {
                return Err(StoreError::new(format!("{}:{n}: {e}", path.display())));
            }
        }
    }
    Ok(out)
}

/// Makes a file left by a crash mid-append safe to append to. Every append ends in a newline,
/// so a file that does not is torn: its last line is dropped if it does not parse (as
/// [`read_entries`] drops it) and finished with a newline if it does. Without this, the next
/// entry would be written onto the torn line, and the file could no longer be read.
fn end_with_newline(file: &File) -> std::io::Result<()> {
    use std::io::{Read, Seek, SeekFrom};
    let len = file.metadata()?.len();
    let mut reader = file;
    if len == 0 {
        return Ok(());
    }
    let mut last = [0u8; 1];
    reader.seek(SeekFrom::Start(len - 1))?;
    reader.read_exact(&mut last)?;
    if last[0] == b'\n' {
        return Ok(());
    }
    // Find where the torn line starts, reading backwards in chunks.
    let mut start = len;
    let mut chunk = vec![0u8; 8192];
    let line_start = loop {
        if start == 0 {
            break 0;
        }
        let n = chunk.len().min(start as usize);
        start -= n as u64;
        reader.seek(SeekFrom::Start(start))?;
        reader.read_exact(&mut chunk[..n])?;
        if let Some(i) = chunk[..n].iter().rposition(|&b| b == b'\n') {
            break start + i as u64 + 1;
        }
    };
    let mut line = Vec::new();
    reader.seek(SeekFrom::Start(line_start))?;
    reader.read_to_end(&mut line)?;
    if serde_json::from_slice::<Entry>(&line).is_ok() {
        (&*file).write_all(b"\n")
    } else {
        file.set_len(line_start)
    }
}

fn read_header(path: &Path) -> Result<Vec<Entry>, StoreError> {
    let mut line = String::new();
    BufReader::new(File::open(path)?).read_line(&mut line)?;
    Ok(serde_json::from_str(&line).into_iter().collect())
}

fn modified_ms(path: &Path) -> Option<u64> {
    let t = std::fs::metadata(path).ok()?.modified().ok()?;
    Some(t.duration_since(std::time::UNIX_EPOCH).ok()?.as_millis() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use manifatura_core::Message;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("mf-store-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    fn entries() -> Vec<Entry> {
        let h = Entry::new(
            None,
            Record::Header {
                v: 1,
                agent: "a".into(),
                lineage: None,
            },
        );
        let m = Entry::new(
            Some(h.id.clone()),
            Record::Message {
                message: Message::user("hi"),
            },
        );
        let l = Entry::new(
            None,
            Record::Label {
                name: "named".into(),
            },
        );
        vec![h, m, l]
    }

    #[tokio::test]
    async fn round_trip_with_and_without_sync() {
        let dir = tmp("rt");
        let store = JsonlStore::new(&dir).unwrap();
        let id = SessionId::from("one");
        let e = entries();
        store.append(&id, &e[..2]).await.unwrap();
        // Every append reaches the file, without waiting for a load or a sync.
        let on_disk = std::fs::read_to_string(store.path(&id)).unwrap();
        assert_eq!(on_disk.lines().count(), 2);
        // The process ends, and another one appends.
        let path = store.path(&id);
        let label_path = store.label_path(&id);
        drop(store);
        let other = JsonlStore::new(&dir).unwrap().sync(true);
        other.append(&id, &e[2..]).await.unwrap();
        drop(other);

        // A fresh store (new process) reads the same entries.
        let again = JsonlStore::new(&dir).unwrap();
        assert_eq!(again.load(&id).await.unwrap(), e);
        let list = again.list().await.unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].agent.as_deref(), Some("a"));
        // The label comes from the file beside the session's, not from reading it all.
        assert_eq!(list[0].label.as_deref(), Some("named"));
        let memory = MemoryStore::new();
        memory.append(&id, &e).await.unwrap();
        assert_eq!(
            memory.list().await.unwrap()[0].label.as_deref(),
            Some("named")
        );

        let text = std::fs::read_to_string(&path).unwrap();
        let first: serde_json::Value = serde_json::from_str(text.lines().next().unwrap()).unwrap();
        assert_eq!(first["type"], "header");
        // Deleting takes the label with it.
        assert!(again.delete(&id).await.unwrap());
        assert!(!label_path.exists() && again.list().await.unwrap().is_empty());
        assert!(!again.delete(&id).await.unwrap());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn torn_last_line_is_ignored() {
        let dir = tmp("torn");
        let store = JsonlStore::new(&dir).unwrap();
        let id = SessionId::from("t");
        store.append(&id, &entries()).await.unwrap();
        let mut f = OpenOptions::new()
            .append(true)
            .open(store.path(&id))
            .unwrap();
        f.write_all(b"{\"id\":\"x\",\"ts\":1,\"type\":\"mess")
            .unwrap();
        drop(f);
        assert_eq!(
            JsonlStore::new(&dir)
                .unwrap()
                .load(&id)
                .await
                .unwrap()
                .len(),
            3
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn appending_after_a_torn_line_keeps_the_file_readable() {
        let dir = tmp("torn-append");
        let id = SessionId::from("t");
        let e = entries();
        let store = JsonlStore::new(&dir).unwrap();
        store.append(&id, &e[..2]).await.unwrap();
        drop(store);
        let mut f = OpenOptions::new()
            .append(true)
            .open(dir.join("t.jsonl"))
            .unwrap();
        f.write_all(b"{\"id\":\"x\",\"ts\":1,\"type\":\"mess")
            .unwrap();
        drop(f);

        // A new process appends: the torn line goes, and the file still loads.
        let store = JsonlStore::new(&dir).unwrap();
        store.append(&id, &e[2..]).await.unwrap();
        assert_eq!(JsonlStore::new(&dir).unwrap().load(&id).await.unwrap(), e);

        // A last entry that was written whole but lost its newline is kept.
        let path = store.path(&id);
        drop(store);
        let text = std::fs::read_to_string(&path).unwrap();
        std::fs::write(&path, text.trim_end()).unwrap();
        let store = JsonlStore::new(&dir).unwrap();
        store.append(&id, &e[..1]).await.unwrap();
        let loaded = store.load(&id).await.unwrap();
        assert_eq!(loaded.len(), 4);
        assert_eq!(loaded[2], e[2]);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_failed_write_is_mended_before_the_next_append() {
        let dir = tmp("failed-write");
        let id = SessionId::from("f");
        let e = entries();
        let store = JsonlStore::new(&dir).unwrap();
        store.append(&id, &e[..2]).await.unwrap();

        // A write that tore a line and then failed, in this process: the open writer cannot
        // write, and the file ends in half an entry.
        let path = store.path(&id);
        let mut f = OpenOptions::new().append(true).open(&path).unwrap();
        f.write_all(b"{\"id\":\"x\",\"ts\":1,\"type\":\"mess")
            .unwrap();
        drop(f);
        let read_only = BufWriter::new(File::open(&path).unwrap());
        store
            .open
            .lock()
            .unwrap()
            .writers
            .insert(id.clone(), read_only);
        assert!(store.append(&id, &e[2..]).await.is_err());

        // The next append opens the file again and drops the torn line first.
        store.append(&id, &e[2..]).await.unwrap();
        assert_eq!(JsonlStore::new(&dir).unwrap().load(&id).await.unwrap(), e);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn one_process_writes_a_session_at_a_time() {
        let dir = tmp("one-writer");
        let id = SessionId::from("w");
        let e = entries();
        // Two stores on one directory stand for two processes: each holds its own locks.
        let first = JsonlStore::new(&dir).unwrap();
        let second = JsonlStore::new(&dir).unwrap();
        first.claim(&id).await.unwrap();
        first.append(&id, &e[..1]).await.unwrap();

        let err = second.append(&id, &e[1..]).await.unwrap_err();
        assert!(err.is_conflict(), "{err}");
        assert!(
            err.to_string().contains(&std::process::id().to_string()),
            "{err}"
        );
        assert!(second.claim(&id).await.unwrap_err().is_conflict());
        assert!(second.delete(&id).await.unwrap_err().is_conflict());
        // Reading needs no claim.
        assert_eq!(second.load(&id).await.unwrap(), e[..1]);

        first.release(&id).await;
        second.append(&id, &e[1..]).await.unwrap();
        assert_eq!(first.load(&id).await.unwrap(), e);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_claim_left_by_a_process_that_died_does_not_block_reopening() {
        let dir = tmp("stale-claim");
        let id = SessionId::from("s");
        let e = entries();
        // A process that died: its store is gone without letting go, which closes its lock
        // file, and the OS drops the lock with it. The file stays, naming the process.
        let died = JsonlStore::new(&dir).unwrap();
        died.claim(&id).await.unwrap();
        died.append(&id, &e[..1]).await.unwrap();
        drop(died);
        assert!(dir.join("s.lock").exists());

        let next = JsonlStore::new(&dir).unwrap();
        next.claim(&id).await.unwrap();
        next.append(&id, &e[1..]).await.unwrap();
        assert_eq!(next.load(&id).await.unwrap(), e);

        // A lock file naming a process that isn't running, with no lock on it, blocks nothing
        // either.
        let other = SessionId::from("t");
        std::fs::write(dir.join("t.lock"), "4194303").unwrap();
        next.claim(&other).await.unwrap();
        next.release(&other).await;
        next.release(&id).await;
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn letting_go_removes_the_lock_file() {
        let dir = tmp("lock-file");
        let id = SessionId::from("l");
        let first = JsonlStore::new(&dir).unwrap();
        let second = JsonlStore::new(&dir).unwrap();
        first.claim(&id).await.unwrap();
        assert!(first.lock_path(&id).exists());
        first.release(&id).await;
        assert!(!first.lock_path(&id).exists());

        // A handle opened on the old file before it went locks nothing anyone else sees.
        let stale = File::open(dir.join("l.lock"));
        assert!(stale.is_err());
        second.claim(&id).await.unwrap();
        assert!(first.claim(&id).await.unwrap_err().is_conflict());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    #[test]
    fn a_lock_file_removed_since_it_was_opened_is_not_the_one_at_its_path() {
        let dir = tmp("is-at");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("s.lock");
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)
            .unwrap();
        assert!(is_at(&file, &path));
        std::fs::remove_file(&path).unwrap();
        assert!(!is_at(&file, &path));
        std::fs::write(&path, "").unwrap();
        assert!(!is_at(&file, &path));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn claims_are_counted() {
        let dir = tmp("claims");
        let id = SessionId::from("c");
        let first = JsonlStore::new(&dir).unwrap();
        let second = JsonlStore::new(&dir).unwrap();
        first.claim(&id).await.unwrap();
        first.claim(&id).await.unwrap();
        first.release(&id).await;
        assert!(second.claim(&id).await.unwrap_err().is_conflict());
        first.release(&id).await;
        second.claim(&id).await.unwrap();
        // Deleting a session this store holds lets it go.
        assert!(!second.delete(&id).await.unwrap());
        assert!(!second.lock_path(&id).exists());
        first.claim(&id).await.unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_second_runtime_cannot_open_a_session_another_writes() {
        use manifatura_core::{Agent, Error, Runtime};
        let dir = tmp("two-runtimes");
        let id = SessionId::from("r");
        let first = Runtime::builder()
            .store(JsonlStore::new(&dir).unwrap())
            .build();
        let second = Runtime::builder()
            .store(JsonlStore::new(&dir).unwrap())
            .build();
        let agent = Agent::new("x");
        let open = first.session(&agent, id.clone());
        // Read only, a new session leaves nothing behind: no session file, no lock.
        open.history().await.unwrap();
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);

        open.set_label("mine").await.unwrap();
        match second.session(&agent, id.clone()).history().await {
            Err(Error::Store(e)) => assert!(e.is_conflict(), "{e}"),
            other => panic!("{other:?}"),
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn rejects_unsafe_ids() {
        let store = JsonlStore::new(tmp("ids")).unwrap();
        for bad in ["../x", "a/b", "", ".hidden"] {
            assert!(store.load(&SessionId::from(bad)).await.is_err(), "{bad}");
        }
    }
}
