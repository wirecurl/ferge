//! Editing a file of a server, the same for every protocol: open it, save
//! twice (each save goes up, without a question), then save over a change
//! someone else made (asked, and kept), then end.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use ferge_core::edit::{EditConflict, EditQuestions, EditState, Editing};
use ferge_core::{EntryName, Remote, RemotePath};
use futures::{StreamExt as _, TryStreamExt as _};

/// Keeps the server's file whenever asked, and counts the questions.
#[derive(Debug, Default)]
struct Keep {
    asked: AtomicUsize,
}

#[async_trait]
impl EditQuestions for Keep {
    async fn replace_changed(&self, _conflict: EditConflict) -> bool {
        self.asked.fetch_add(1, Ordering::Relaxed);
        false
    }
}

async fn read(remote: &dyn Remote, path: &RemotePath) -> Vec<u8> {
    let chunks: Vec<bytes::Bytes> = remote
        .read(path)
        .await
        .unwrap()
        .try_collect()
        .await
        .unwrap();
    chunks.concat()
}

async fn put(remote: &dyn Remote, path: &RemotePath, contents: &'static [u8]) {
    let data = futures::stream::iter([Ok(bytes::Bytes::from_static(contents))]).boxed();
    remote.write(path, data).await.unwrap();
}

async fn wait_for(editing: &Editing, done: impl Fn(&EditState) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if editing
            .snapshot()
            .first()
            .is_some_and(|snapshot| done(&snapshot.state))
        {
            return;
        }
        assert!(Instant::now() < deadline, "{:?}", editing.snapshot());
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Saves like many editors do: a new file renamed over the old one.
fn save(copy: &Path, text: &str) {
    let temporary = copy.with_extension("tmp-save");
    std::fs::write(&temporary, text).unwrap();
    std::fs::rename(&temporary, copy).unwrap();
}

/// Edits `notes.txt` in `dir` (empty) on `remote`.
pub(crate) async fn round_trip(remote: Arc<dyn Remote>, dir: &RemotePath) {
    let file = dir.join(&EntryName::new("notes.txt").unwrap());
    put(remote.as_ref(), &file, b"first\n").await;
    let permissions = remote.capabilities().permissions;
    if permissions {
        remote.chmod(&file, 0o640).await.unwrap();
    }
    let copies = tempfile::tempdir().unwrap();
    let keep = Arc::new(Keep::default());
    let (editing, _events) = Editing::new(copies.path().join("edit"), Arc::clone(&keep) as _);
    let copy = editing
        .open(Arc::clone(&remote), file.clone())
        .await
        .unwrap();
    assert_eq!(std::fs::read(&copy).unwrap(), b"first\n");

    save(&copy, "second, longer\n");
    let uploaded = |state: &EditState| matches!(state, EditState::Uploaded(_));
    wait_for(&editing, uploaded).await;
    assert_eq!(read(remote.as_ref(), &file).await, b"second, longer\n");
    let listed: Vec<_> = remote
        .list(dir)
        .try_collect::<Vec<_>>()
        .await
        .unwrap()
        .into_iter()
        .flatten()
        .collect();
    let names: Vec<&str> = listed.iter().map(|entry| entry.name.as_str()).collect();
    assert_eq!(names, ["notes.txt"]);
    if permissions {
        // As the listing has them: some servers tell them only there.
        assert_eq!(
            listed[0].metadata.permissions.map(|mode| mode & 0o777),
            Some(0o640)
        );
    }

    // The next save goes up as well: the server's file is ferge's own.
    save(&copy, "third, longer still\n");
    let deadline = Instant::now() + Duration::from_secs(30);
    while read(remote.as_ref(), &file).await != b"third, longer still\n" {
        assert!(Instant::now() < deadline, "{:?}", editing.snapshot());
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(keep.asked.load(Ordering::Relaxed), 0);

    // Someone else changes it; the next save asks and keeps theirs.
    remote.delete_file(&file).await.unwrap();
    put(remote.as_ref(), &file, b"theirs\n").await;
    save(&copy, "mine\n");
    wait_for(&editing, |state| *state == EditState::Kept).await;
    assert_eq!(keep.asked.load(Ordering::Relaxed), 1);
    assert_eq!(read(remote.as_ref(), &file).await, b"theirs\n");

    editing.end_using(&remote);
    let deadline = Instant::now() + Duration::from_secs(30);
    while !editing.snapshot().is_empty() {
        assert!(Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    // The copy with the change the user kept back is still there.
    assert_eq!(std::fs::read(&copy).unwrap(), b"mine\n");
    remote.delete_file(&file).await.unwrap();
}
