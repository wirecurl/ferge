//! The multipart uploads ferge started and has not finished: to go on with
//! them (after a pause, a lost connection or a restart), and to abort
//! exactly them when they are given up, also when that has to wait until
//! the server can be reached again.
//!
//! The record lives for as long as ferge runs, and in a file if one is set
//! ([`record_uploads_in`]), so that it outlives a restart. Every change
//! rewrites the file (a temporary file renamed into place); it holds a line
//! per upload, a few at a time.

use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

use serde_json::{Value, json};

/// An upload in progress.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Upload {
    /// The endpoint, `https://host:port`.
    pub(super) server: String,
    pub(super) bucket: String,
    pub(super) key: String,
    pub(super) id: String,
    /// The size of every part but the last.
    pub(super) part_size: u64,
    /// Given up: to be aborted as soon as the server can be reached.
    pub(super) discard: bool,
}

#[derive(Debug, Default)]
struct Record {
    uploads: Vec<Upload>,
    file: Option<PathBuf>,
    loaded: bool,
    /// The lock on the file, held while ferge runs.
    lock: Option<std::fs::File>,
}

static RECORD: Mutex<Record> = Mutex::new(Record {
    uploads: Vec::new(),
    file: None,
    loaded: false,
    lock: None,
});

/// The uploads this run of ferge is working on right now: never aborted as
/// given up from under it (a copy is recorded as given up from its start,
/// for the case that ferge stops in the middle).
static BUSY: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// Marks upload `id` as worked on until the guard is dropped.
#[derive(Debug)]
pub(super) struct Busy(String);

impl Busy {
    pub(super) fn new(id: &str) -> Self {
        BUSY.lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(id.to_owned());
        Self(id.to_owned())
    }
}

impl Drop for Busy {
    fn drop(&mut self) {
        let mut busy = BUSY.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(index) = busy.iter().position(|id| *id == self.0) {
            busy.swap_remove(index);
        }
    }
}

fn is_busy(id: &str) -> bool {
    BUSY.lock()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
        .any(|busy| busy == id)
}

/// Keeps the record of unfinished S3 uploads in `file` from now on (the app
/// sets this once; without it, the record lasts as long as ferge runs).
/// Only one running ferge keeps the file: a second one, finding it locked,
/// keeps its record in memory and never touches the uploads of the first.
pub fn record_uploads_in(file: impl Into<PathBuf>) {
    let file = file.into();
    let locked = (|| {
        if let Some(dir) = file.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let lock = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(file.with_extension("lock"))?;
        lock.try_lock().map_err(std::io::Error::other)?;
        Ok::<_, std::io::Error>(lock)
    })();
    let mut record = lock();
    match locked {
        Ok(lock) => {
            record.file = Some(file);
            record.lock = Some(lock);
            record.loaded = false;
        }
        Err(error) => {
            tracing::info!(file = %file.display(), %error, "another ferge keeps the S3 upload record; this one keeps its own in memory");
        }
    }
}

fn lock() -> std::sync::MutexGuard<'static, Record> {
    RECORD.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Runs `change` on the record, read from its file first if need be, and
/// writes the file afterwards if `change` says it changed something.
fn with_record<T>(change: impl FnOnce(&mut Vec<Upload>) -> (T, bool)) -> T {
    let mut record = lock();
    // Uploads noted before the file was named go into it, too.
    let mut merged = false;
    if !record.loaded {
        record.loaded = true;
        if let Some(file) = record.file.clone() {
            merged = !record.uploads.is_empty();
            let mut known = read(&file);
            known.retain(|upload| !record.uploads.contains(upload));
            record.uploads.extend(known);
        }
    }
    let (value, changed) = change(&mut record.uploads);
    if (changed || merged)
        && let Some(file) = &record.file
    {
        write(file, &record.uploads);
    }
    value
}

/// Notes an upload that was started.
pub(super) fn started(upload: Upload) {
    with_record(|uploads| {
        uploads.retain(|known| known.id != upload.id);
        uploads.push(upload);
        ((), true)
    });
}

/// Forgets an upload that was completed or aborted.
pub(super) fn ended(id: &str) {
    with_record(|uploads| {
        let before = uploads.len();
        uploads.retain(|upload| upload.id != id);
        ((), uploads.len() != before)
    });
}

/// The unfinished upload of `key`, to go on with, if there is one that
/// was not given up.
pub(super) fn unfinished(server: &str, bucket: &str, key: &str) -> Option<Upload> {
    with_record(|uploads| {
        let found = uploads
            .iter()
            .rev()
            .find(|upload| {
                !upload.discard
                    && upload.server == server
                    && upload.bucket == bucket
                    && upload.key == key
            })
            .cloned();
        (found, false)
    })
}

/// Marks the unfinished uploads of `key` (or the one with `id`) as given
/// up, and returns them, to be aborted.
pub(super) fn give_up(server: &str, bucket: &str, key: &str, id: Option<&str>) -> Vec<Upload> {
    with_record(|uploads| {
        let mut given_up = Vec::new();
        for upload in uploads.iter_mut().filter(|upload| {
            upload.server == server
                && upload.bucket == bucket
                && upload.key == key
                && id.is_none_or(|id| upload.id == id)
        }) {
            upload.discard = true;
            given_up.push(upload.clone());
        }
        let changed = !given_up.is_empty();
        (given_up, changed)
    })
}

/// The uploads to `server` that were given up and still need aborting,
/// except those being worked on.
pub(super) fn given_up(server: &str) -> Vec<Upload> {
    with_record(|uploads| {
        let found = uploads
            .iter()
            .filter(|upload| upload.discard && upload.server == server && !is_busy(&upload.id))
            .cloned()
            .collect();
        (found, false)
    })
}

fn read(file: &Path) -> Vec<Upload> {
    let Ok(text) = std::fs::read_to_string(file) else {
        return Vec::new();
    };
    text.lines()
        .filter_map(|line| {
            let value: Value = serde_json::from_str(line).ok()?;
            let text = |name: &str| value.get(name)?.as_str().map(str::to_owned);
            Some(Upload {
                server: text("server")?,
                bucket: text("bucket")?,
                key: text("key")?,
                id: text("id")?,
                part_size: value.get("part_size")?.as_u64()?,
                discard: value.get("discard")?.as_bool()?,
            })
        })
        .collect()
}

fn write(file: &Path, uploads: &[Upload]) {
    let mut text = String::new();
    for upload in uploads {
        let line = json!({
            "server": upload.server,
            "bucket": upload.bucket,
            "key": upload.key,
            "id": upload.id,
            "part_size": upload.part_size,
            "discard": upload.discard,
        });
        text.push_str(&line.to_string());
        text.push('\n');
    }
    let result = (|| {
        if let Some(dir) = file.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let temporary = file.with_extension("tmp");
        std::fs::write(&temporary, text)?;
        std::fs::rename(&temporary, file)
    })();
    if let Err(error) = result {
        tracing::warn!(file = %file.display(), %error, "could not record the S3 uploads in progress");
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    pub(in crate::remote::s3) fn upload(server: &str, key: &str, id: &str) -> Upload {
        Upload {
            server: server.into(),
            bucket: "b".into(),
            key: key.into(),
            id: id.into(),
            part_size: 16 << 20,
            discard: false,
        }
    }

    #[test]
    fn only_one_process_holds_the_record_file() {
        let dir = tempfile::tempdir().unwrap();
        let lock = std::fs::File::create(dir.path().join("s3-uploads.lock")).unwrap();
        lock.try_lock().unwrap();
        // Another holder: the record stays in memory.
        let before = super::lock().file.clone();
        record_uploads_in(dir.path().join("s3-uploads"));
        assert_eq!(super::lock().file, before);
    }

    #[test]
    fn uploads_are_recorded_given_up_and_survive_a_restart() {
        // A server name of its own: the record is shared by all tests.
        let server = "https://record-test:1";
        started(upload(server, "a b", "id-1"));
        started(upload(server, "c", "id-2"));
        assert_eq!(unfinished(server, "b", "a b").unwrap().id, "id-1");
        assert_eq!(unfinished(server, "b", "x"), None);
        assert_eq!(give_up(server, "b", "a b", None).len(), 1);
        assert_eq!(unfinished(server, "b", "a b"), None, "not to go on with");
        assert_eq!(given_up(server).len(), 1);
        let busy = Busy::new("id-1");
        assert_eq!(given_up(server), [], "not while it is worked on");
        drop(busy);
        assert_eq!(given_up(server).len(), 1);
        ended("id-1");
        ended("id-2");
        assert_eq!(given_up(server), []);

        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("s3-uploads");
        let uploads = [upload(server, "k", "id-3")];
        write(&file, &uploads);
        assert_eq!(read(&file), uploads);
        std::fs::write(&file, "not json\n{\"server\":1}\n").unwrap();
        assert!(read(&file).is_empty(), "damaged lines are skipped");
    }
}
