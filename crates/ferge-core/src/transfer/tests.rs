//! Transfers between local folders; SFTP is covered by the integration tests.

use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use bytes::Bytes;
use futures::StreamExt as _;

use super::*;
use crate::entry::Metadata;
use crate::remote::local::LocalRemote;
use crate::remote::{ByteStream, Capabilities, FileWriter, ListStream};

fn path(path: &Path) -> RemotePath {
    RemotePath::parse(path.to_str().unwrap()).unwrap()
}

fn local() -> Arc<dyn Remote> {
    Arc::new(LocalRemote::new())
}

/// Waits until the transfer has settled and returns its last snapshot.
async fn settled(queue: &TransferQueue, id: TransferId) -> TransferSnapshot {
    wait_for(queue, id, |snapshot| snapshot.state.is_settled()).await
}

async fn wait_for(
    queue: &TransferQueue,
    id: TransferId,
    condition: impl Fn(&TransferSnapshot) -> bool,
) -> TransferSnapshot {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let snapshot = queue
            .snapshot()
            .into_iter()
            .find(|snapshot| snapshot.id == id)
            .expect("transfer exists");
        if condition(&snapshot) {
            return snapshot;
        }
        assert!(Instant::now() < deadline, "timed out: {snapshot:?}");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

fn write(path: &Path, contents: &[u8]) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, contents).unwrap();
}

fn files_below(dir: &Path) -> Vec<String> {
    let mut found = Vec::new();
    let mut pending = vec![dir.to_path_buf()];
    while let Some(current) = pending.pop() {
        for entry in std::fs::read_dir(&current).unwrap() {
            let entry = entry.unwrap();
            let relative = entry
                .path()
                .strip_prefix(dir)
                .unwrap()
                .display()
                .to_string();
            if entry.file_type().unwrap().is_dir() {
                found.push(format!("{relative}/"));
                pending.push(entry.path());
            } else {
                found.push(relative);
            }
        }
    }
    found.sort();
    found
}

/// Answers conflicts with a fixed decision and counts the questions.
#[derive(Debug)]
struct Answer {
    decision: Option<ConflictDecision>,
    asked: AtomicUsize,
}

impl Answer {
    fn new(action: ConflictAction, apply_to_all: bool) -> Arc<Self> {
        Arc::new(Self {
            decision: Some(ConflictDecision {
                action,
                apply_to_all,
            }),
            asked: AtomicUsize::new(0),
        })
    }
}

#[async_trait]
impl ConflictResolver for Answer {
    async fn resolve(&self, _conflict: Conflict) -> Option<ConflictDecision> {
        self.asked.fetch_add(1, Ordering::SeqCst);
        self.decision
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn copies_a_tree_and_keeps_times() {
    let from = tempfile::tempdir().unwrap();
    let to = tempfile::tempdir().unwrap();
    let big: Vec<u8> = (0..3_000_000_u32).map(|i| (i % 249) as u8).collect();
    write(&from.path().join("project/a.txt"), b"alpha");
    write(&from.path().join("project/sub/b.bin"), &big);
    write(&from.path().join("project/sub/deeper/c"), b"");
    std::fs::create_dir_all(from.path().join("project/empty")).unwrap();
    write(&from.path().join("single.txt"), b"one");
    let old = UNIX_EPOCH + Duration::from_hours(416_666);
    std::fs::File::options()
        .write(true)
        .open(from.path().join("single.txt"))
        .unwrap()
        .set_modified(old)
        .unwrap();

    let (queue, _events) = TransferQueue::new(DEFAULT_PARALLEL_FILES);
    let remote = local();
    let id = queue.enqueue(
        TransferRequest {
            source: Arc::clone(&remote),
            items: vec![
                path(&from.path().join("project")),
                path(&from.path().join("single.txt")),
            ],
            target: remote,
            target_dir: path(to.path()),
        },
        Arc::new(FixedPolicy(ConflictAction::Skip)),
    );
    let done = settled(&queue, id).await;
    assert_eq!(done.state, TransferState::Completed, "{:?}", done.errors);
    assert_eq!(done.title, "2 items");
    assert_eq!(done.direction, Direction::Copy);
    assert_eq!((done.files_done, done.files_total), (4, 4));
    assert_eq!(done.bytes_done, done.bytes_total);
    assert_eq!(done.bytes_total, 5 + 3 + big.len() as u64);
    assert_eq!(
        files_below(to.path()),
        [
            "project/",
            "project/a.txt",
            "project/empty/",
            "project/sub/",
            "project/sub/b.bin",
            "project/sub/deeper/",
            "project/sub/deeper/c",
            "single.txt",
        ]
    );
    assert_eq!(
        std::fs::read(to.path().join("project/sub/b.bin")).unwrap(),
        big
    );
    let modified = std::fs::metadata(to.path().join("single.txt"))
        .unwrap()
        .modified()
        .unwrap();
    assert_eq!(modified, old);
}

#[tokio::test(flavor = "multi_thread")]
async fn moves_a_folder_file_by_file_and_removes_what_it_emptied() {
    let dir = tempfile::tempdir().unwrap();
    let big: Vec<u8> = (0..2_000_000_u32).map(|i| (i % 241) as u8).collect();
    write(&dir.path().join("old/a.txt"), b"alpha");
    write(&dir.path().join("old/sub/b.bin"), &big);
    std::fs::create_dir_all(dir.path().join("old/sub/empty")).unwrap();
    write(&dir.path().join("other.txt"), b"stays");

    let (queue, _events) = TransferQueue::new(DEFAULT_PARALLEL_FILES);
    let id = queue
        .enqueue_move(
            local(),
            path(&dir.path().join("old")),
            EntryName::new("new").unwrap(),
            Arc::new(FixedPolicy(ConflictAction::Skip)),
        )
        .unwrap();
    let done = settled(&queue, id).await;
    assert_eq!(done.state, TransferState::Completed, "{:?}", done.errors);
    assert_eq!(done.title, "old → new");
    assert_eq!((done.files_done, done.files_total), (2, 2));
    assert_eq!(done.bytes_done, 5 + big.len() as u64);
    assert_eq!(
        files_below(dir.path()),
        [
            "new/",
            "new/a.txt",
            "new/sub/",
            "new/sub/b.bin",
            "new/sub/empty/",
            "other.txt",
        ]
    );
    assert_eq!(
        std::fs::read(dir.path().join("new/sub/b.bin")).unwrap(),
        big
    );

    // A name that is taken: the folder question decides, and a skipped
    // folder leaves everything where it was.
    write(&dir.path().join("taken/x"), b"x");
    let id = queue
        .enqueue_move(
            local(),
            path(&dir.path().join("new")),
            EntryName::new("taken").unwrap(),
            Arc::new(FixedPolicy(ConflictAction::Skip)),
        )
        .unwrap();
    let done = settled(&queue, id).await;
    assert_eq!(done.files_total, 0, "{done:?}");
    assert!(dir.path().join("new/sub/b.bin").exists());
    assert!(
        queue
            .enqueue_move(
                local(),
                RemotePath::root(),
                EntryName::new("x").unwrap(),
                Arc::new(FixedPolicy(ConflictAction::Skip)),
            )
            .is_err()
    );
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn never_writes_through_a_planted_partial_file() {
    let from = tempfile::tempdir().unwrap();
    let to = tempfile::tempdir().unwrap();
    let elsewhere = tempfile::tempdir().unwrap();
    write(&from.path().join("report.pdf"), b"from the server");
    // Someone who can write the target folder links the partial file's
    // name to a file of the user's, and to a file that does not exist yet.
    let victim = elsewhere.path().join("victim");
    write(&victim, b"precious");
    std::os::unix::fs::symlink(&victim, to.path().join("report.pdf.ferge-part")).unwrap();
    write(&from.path().join("notes.txt"), b"notes");
    let planted = elsewhere.path().join("planted");
    std::os::unix::fs::symlink(&planted, to.path().join("notes.txt.ferge-part")).unwrap();

    let (queue, _events) = TransferQueue::new(DEFAULT_PARALLEL_FILES);
    let remote = local();
    let id = queue.enqueue(
        TransferRequest {
            source: Arc::clone(&remote),
            items: vec![
                path(&from.path().join("report.pdf")),
                path(&from.path().join("notes.txt")),
            ],
            target: remote,
            target_dir: path(to.path()),
        },
        Arc::new(FixedPolicy(ConflictAction::Skip)),
    );
    let done = settled(&queue, id).await;
    assert_eq!(done.state, TransferState::Completed, "{:?}", done.errors);
    assert_eq!(std::fs::read(&victim).unwrap(), b"precious");
    assert!(!planted.exists());
    assert_eq!(
        std::fs::read(to.path().join("report.pdf")).unwrap(),
        b"from the server"
    );
    assert!(
        !std::fs::symlink_metadata(to.path().join("report.pdf"))
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(files_below(to.path()), ["notes.txt", "report.pdf"]);
}

/// Answers every conflict with `action` and records what was asked.
#[derive(Debug)]
struct Recording {
    action: ConflictAction,
    asked: Mutex<Vec<(ConflictKind, String)>>,
}

#[async_trait]
impl ConflictResolver for Recording {
    async fn resolve(&self, conflict: Conflict) -> Option<ConflictDecision> {
        let name = conflict.path.file_name().unwrap_or_default().to_owned();
        self.asked.lock().unwrap().push((conflict.kind, name));
        Some(ConflictDecision {
            action: self.action,
            apply_to_all: false,
        })
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn asks_once_about_an_existing_folder() {
    for (action, expected) in [
        (
            ConflictAction::Overwrite,
            vec![
                "project/",
                "project/new.txt",
                "project/old.txt",
                "project/sub/",
                "project/sub/deep.txt",
            ],
        ),
        (ConflictAction::Skip, vec!["project/", "project/old.txt"]),
        (
            ConflictAction::KeepBoth,
            vec![
                "project (2)/",
                "project (2)/new.txt",
                "project (2)/sub/",
                "project (2)/sub/deep.txt",
                "project/",
                "project/old.txt",
            ],
        ),
    ] {
        let from = tempfile::tempdir().unwrap();
        let to = tempfile::tempdir().unwrap();
        write(&from.path().join("project/new.txt"), b"new");
        write(&from.path().join("project/sub/deep.txt"), b"deep");
        write(&to.path().join("project/old.txt"), b"old");
        let recording = Arc::new(Recording {
            action,
            asked: Mutex::new(Vec::new()),
        });
        let (queue, _events) = TransferQueue::new(DEFAULT_PARALLEL_FILES);
        let id = queue.enqueue(
            TransferRequest {
                source: local(),
                items: vec![path(&from.path().join("project"))],
                target: local(),
                target_dir: path(to.path()),
            },
            Arc::clone(&recording) as Arc<dyn ConflictResolver>,
        );
        let done = settled(&queue, id).await;
        assert_eq!(
            done.state,
            TransferState::Completed,
            "{action:?}: {:?}",
            done.errors
        );
        assert_eq!(
            *recording.asked.lock().unwrap(),
            [(ConflictKind::Folder, "project".to_owned())],
            "{action:?}"
        );
        assert_eq!(files_below(to.path()), expected, "{action:?}");
    }
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn never_copies_into_a_symlink_in_place_of_a_folder() {
    let from = tempfile::tempdir().unwrap();
    let to = tempfile::tempdir().unwrap();
    let elsewhere = tempfile::tempdir().unwrap();
    write(&from.path().join("project/sub/a.txt"), b"a");
    write(&from.path().join("project/b.txt"), b"b");
    std::fs::create_dir(to.path().join("project")).unwrap();
    // A link where the subfolder goes, pointing out of the target.
    std::os::unix::fs::symlink(elsewhere.path(), to.path().join("project/sub")).unwrap();

    let (queue, _events) = TransferQueue::new(DEFAULT_PARALLEL_FILES);
    let id = queue.enqueue(
        TransferRequest {
            source: local(),
            items: vec![path(&from.path().join("project"))],
            target: local(),
            target_dir: path(to.path()),
        },
        Arc::new(FixedPolicy(ConflictAction::Overwrite)),
    );
    let done = settled(&queue, id).await;
    assert_eq!(done.state, TransferState::Failed);
    assert!(
        done.errors
            .iter()
            .any(|error| error.contains("symbolic link")),
        "{:?}",
        done.errors
    );
    assert_eq!(
        std::fs::read_dir(elsewhere.path()).unwrap().count(),
        0,
        "nothing went through the link"
    );
    assert_eq!(
        std::fs::read(to.path().join("project/b.txt")).unwrap(),
        b"b"
    );
    assert_eq!(
        (done.files_done, done.files_failed, done.files_total),
        (1, 1, 2)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn resolves_conflicts() {
    for (action, expected_a, extra) in [
        (ConflictAction::Skip, &b"old a"[..], None),
        (ConflictAction::Overwrite, &b"new a"[..], None),
        (ConflictAction::KeepBoth, &b"old a"[..], Some("a (2).txt")),
    ] {
        let from = tempfile::tempdir().unwrap();
        let to = tempfile::tempdir().unwrap();
        write(&from.path().join("a.txt"), b"new a");
        write(&from.path().join("b.txt"), b"new b");
        write(&to.path().join("a.txt"), b"old a");
        write(&to.path().join("b.txt"), b"old b");

        let (queue, _events) = TransferQueue::new(2);
        let answer = Answer::new(action, true);
        let id = queue.enqueue(
            TransferRequest {
                source: local(),
                items: vec![
                    path(&from.path().join("a.txt")),
                    path(&from.path().join("b.txt")),
                ],
                target: local(),
                target_dir: path(to.path()),
            },
            Arc::clone(&answer) as Arc<dyn ConflictResolver>,
        );
        let done = settled(&queue, id).await;
        assert_eq!(done.state, TransferState::Completed, "{action:?}");
        // "For all" means one question for both files.
        assert_eq!(answer.asked.load(Ordering::SeqCst), 1, "{action:?}");
        assert_eq!(std::fs::read(to.path().join("a.txt")).unwrap(), expected_a);
        if let Some(extra) = extra {
            assert_eq!(std::fs::read(to.path().join(extra)).unwrap(), b"new a");
        }
        if action == ConflictAction::Skip {
            assert_eq!(done.files_skipped, 2);
        }
        assert!(
            !files_below(to.path())
                .iter()
                .any(|name| name.ends_with(PART_SUFFIX))
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn asks_per_file_without_apply_to_all_and_cancels_when_dismissed() {
    let from = tempfile::tempdir().unwrap();
    let to = tempfile::tempdir().unwrap();
    for name in ["a", "b", "c"] {
        write(&from.path().join(name), b"new");
        write(&to.path().join(name), b"old");
    }
    let items: Vec<RemotePath> = ["a", "b", "c"]
        .iter()
        .map(|name| path(&from.path().join(name)))
        .collect();

    let (queue, _events) = TransferQueue::new(1);
    let answer = Answer::new(ConflictAction::Overwrite, false);
    let id = queue.enqueue(
        TransferRequest {
            source: local(),
            items: items.clone(),
            target: local(),
            target_dir: path(to.path()),
        },
        Arc::clone(&answer) as Arc<dyn ConflictResolver>,
    );
    assert_eq!(settled(&queue, id).await.state, TransferState::Completed);
    assert_eq!(answer.asked.load(Ordering::SeqCst), 3);

    let dismissed = Arc::new(Answer {
        decision: None,
        asked: AtomicUsize::new(0),
    });
    let id = queue.enqueue(
        TransferRequest {
            source: local(),
            items,
            target: local(),
            target_dir: path(to.path()),
        },
        dismissed,
    );
    assert_eq!(settled(&queue, id).await.state, TransferState::Cancelled);
}

#[tokio::test(flavor = "multi_thread")]
async fn duplicates_in_place_and_refuses_recursion() {
    let dir = tempfile::tempdir().unwrap();
    write(&dir.path().join("folder/inner.txt"), b"x");
    write(&dir.path().join("note.txt"), b"n");
    let remote = local();
    let (queue, _events) = TransferQueue::new(2);

    let id = queue.enqueue(
        TransferRequest {
            source: Arc::clone(&remote),
            items: vec![path(&dir.path().join("note.txt"))],
            target: Arc::clone(&remote),
            target_dir: path(dir.path()),
        },
        Arc::new(FixedPolicy(ConflictAction::Overwrite)),
    );
    assert_eq!(settled(&queue, id).await.state, TransferState::Completed);
    assert_eq!(
        std::fs::read(dir.path().join("note (2).txt")).unwrap(),
        b"n"
    );

    let id = queue.enqueue(
        TransferRequest {
            source: Arc::clone(&remote),
            items: vec![path(&dir.path().join("folder"))],
            target: remote,
            target_dir: path(&dir.path().join("folder")),
        },
        Arc::new(FixedPolicy(ConflictAction::Skip)),
    );
    let failed = settled(&queue, id).await;
    assert_eq!(failed.state, TransferState::Failed);
    assert!(
        failed.errors[0].contains("into itself"),
        "{:?}",
        failed.errors
    );
}

/// Local files, read slowly, so a test can pause in the middle of a file.
#[derive(Debug, Default)]
struct Slow {
    inner: LocalRemote,
    /// Offsets reads started at, to see that a resume continued.
    reads_from: Mutex<Vec<u64>>,
    /// Reads never end and are not slowed down: a source that keeps
    /// sending past the size it reported.
    endless: bool,
}

#[async_trait]
impl Remote for Slow {
    fn label(&self) -> &'static str {
        "slow"
    }
    fn is_local(&self) -> bool {
        false
    }
    async fn home_dir(&self) -> crate::Result<RemotePath> {
        self.inner.home_dir().await
    }
    async fn canonicalize(&self, path: &RemotePath) -> crate::Result<RemotePath> {
        self.inner.canonicalize(path).await
    }
    fn list(&self, path: &RemotePath) -> ListStream {
        self.inner.list(path)
    }
    async fn stat(&self, path: &RemotePath) -> crate::Result<Metadata> {
        self.inner.stat(path).await
    }
    async fn lstat(&self, path: &RemotePath) -> crate::Result<Metadata> {
        self.inner.lstat(path).await
    }
    async fn read_from(&self, path: &RemotePath, offset: u64) -> crate::Result<ByteStream> {
        self.reads_from.lock().unwrap().push(offset);
        let stream = self.inner.read_from(path, offset).await?;
        if self.endless {
            let chunk = Bytes::from(vec![0_u8; 1024 * 1024]);
            return Ok(stream
                .chain(futures::stream::repeat_with(move || Ok(chunk.clone())))
                .boxed());
        }
        Ok(stream
            .then(|chunk| async move {
                tokio::time::sleep(Duration::from_millis(20)).await;
                chunk
            })
            .boxed())
    }
    async fn open_writer(
        &self,
        path: &RemotePath,
        offset: u64,
    ) -> crate::Result<Box<dyn FileWriter>> {
        self.inner.open_writer(path, offset).await
    }
    async fn rename(&self, from: &RemotePath, to: &RemotePath) -> crate::Result<()> {
        self.inner.rename(from, to).await
    }
    async fn rename_replace(&self, from: &RemotePath, to: &RemotePath) -> crate::Result<()> {
        self.inner.rename_replace(from, to).await
    }
    async fn set_modified(&self, path: &RemotePath, time: SystemTime) -> crate::Result<()> {
        self.inner.set_modified(path, time).await
    }
    async fn delete_file(&self, path: &RemotePath) -> crate::Result<()> {
        self.inner.delete_file(path).await
    }
    async fn delete_dir(&self, path: &RemotePath) -> crate::Result<()> {
        self.inner.delete_dir(path).await
    }
    async fn mkdir(&self, path: &RemotePath) -> crate::Result<()> {
        self.inner.mkdir(path).await
    }
    async fn chmod(&self, path: &RemotePath, mode: u32) -> crate::Result<()> {
        self.inner.chmod(path, mode).await
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_source_that_sends_without_end_fails_instead_of_filling_the_disk() {
    let from = tempfile::tempdir().unwrap();
    let to = tempfile::tempdir().unwrap();
    write(&from.path().join("small.txt"), b"tiny");
    let endless = Arc::new(Slow {
        endless: true,
        ..Slow::default()
    });
    let (queue, _events) = TransferQueue::new(DEFAULT_PARALLEL_FILES);
    let id = queue.enqueue(
        TransferRequest {
            source: endless as Arc<dyn Remote>,
            items: vec![path(&from.path().join("small.txt"))],
            target: local(),
            target_dir: path(to.path()),
        },
        Arc::new(FixedPolicy(ConflictAction::Skip)),
    );
    let done = settled(&queue, id).await;
    assert_eq!(done.state, TransferState::Failed);
    assert!(
        done.errors
            .iter()
            .any(|error| error.contains("kept growing")),
        "{:?}",
        done.errors
    );
    assert_eq!(
        files_below(to.path()),
        Vec::<String>::new(),
        "no partial file is left"
    );
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn keeps_a_bounded_list_of_problems() {
    let from = tempfile::tempdir().unwrap();
    let to = tempfile::tempdir().unwrap();
    std::fs::create_dir(from.path().join("odd")).unwrap();
    // Sockets are neither files nor folders: each one is a problem.
    let sockets: Vec<_> = (0..150)
        .map(|index| {
            std::os::unix::net::UnixListener::bind(from.path().join(format!("odd/s{index}")))
                .unwrap()
        })
        .collect();
    let (queue, _events) = TransferQueue::new(DEFAULT_PARALLEL_FILES);
    let id = queue.enqueue(
        TransferRequest {
            source: local(),
            items: vec![path(&from.path().join("odd"))],
            target: local(),
            target_dir: path(to.path()),
        },
        Arc::new(FixedPolicy(ConflictAction::Skip)),
    );
    let done = settled(&queue, id).await;
    drop(sockets);
    assert!(done.errors.len() <= 51, "{}", done.errors.len());
    assert!(
        done.errors
            .iter()
            .any(|error| error.contains("100 more problems")),
        "{:?}",
        done.errors.last()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn tells_which_connections_transfers_use() {
    let from = tempfile::tempdir().unwrap();
    let to = tempfile::tempdir().unwrap();
    let data = vec![7_u8; 4 * 1024 * 1024];
    write(&from.path().join("big.bin"), &data);
    let slow: Arc<dyn Remote> = Arc::new(Slow::default());
    let other = local();
    let (queue, _events) = TransferQueue::new(2);
    let id = queue.enqueue(
        TransferRequest {
            source: Arc::clone(&slow),
            items: vec![path(&from.path().join("big.bin"))],
            target: local(),
            target_dir: path(to.path()),
        },
        Arc::new(FixedPolicy(ConflictAction::Skip)),
    );
    wait_for(&queue, id, |snapshot| {
        snapshot.state == TransferState::Running
    })
    .await;
    assert!(queue.is_using(&slow));
    assert!(
        !queue.is_using(&other),
        "the same kind of remote, but not this one"
    );
    queue.pause(id);
    wait_for(&queue, id, |snapshot| {
        snapshot.state == TransferState::Paused
    })
    .await;
    assert!(
        queue.is_using(&slow),
        "a paused transfer still needs its connection"
    );
    queue.resume(id);
    tokio::time::timeout(Duration::from_secs(30), queue.until_unused(&slow))
        .await
        .unwrap();
    assert_eq!(settled(&queue, id).await.state, TransferState::Completed);
}

#[tokio::test(flavor = "multi_thread")]
async fn pauses_and_resumes_in_the_middle_of_a_file() {
    let from = tempfile::tempdir().unwrap();
    let to = tempfile::tempdir().unwrap();
    // 40 chunks of 256 KiB at 20 ms each: plenty of time to pause.
    let data: Vec<u8> = (0..10 * 1024 * 1024_u32)
        .map(|i| (i.wrapping_mul(7) % 251) as u8)
        .collect();
    write(&from.path().join("big.bin"), &data);
    let slow = Arc::new(Slow::default());
    let (queue, _events) = TransferQueue::new(2);
    let id = queue.enqueue(
        TransferRequest {
            source: Arc::clone(&slow) as Arc<dyn Remote>,
            items: vec![path(&from.path().join("big.bin"))],
            target: local(),
            target_dir: path(to.path()),
        },
        Arc::new(FixedPolicy(ConflictAction::Overwrite)),
    );
    assert_eq!(
        wait_for(&queue, id, |s| s.bytes_done > 2 * 1024 * 1024)
            .await
            .direction,
        Direction::Download
    );
    queue.pause(id);
    let paused = settled(&queue, id).await;
    assert_eq!(paused.state, TransferState::Paused);
    let part = to.path().join(format!("big.bin{PART_SUFFIX}"));
    let partial = std::fs::metadata(&part).unwrap().len();
    assert!(partial > 0 && partial < data.len() as u64);
    assert!(!to.path().join("big.bin").exists());

    queue.resume(id);
    let done = settled(&queue, id).await;
    assert_eq!(done.state, TransferState::Completed, "{:?}", done.errors);
    assert_eq!(done.bytes_done, data.len() as u64);
    assert_eq!(std::fs::read(to.path().join("big.bin")).unwrap(), data);
    assert!(!part.exists());
    let reads = slow.reads_from.lock().unwrap().clone();
    assert_eq!(reads.len(), 2);
    assert!(reads[1] > 0, "the second read must resume: {reads:?}");
}

/// `len` bytes that differ from one to the next, so a mix-up shows.
fn patterned(len: usize) -> Vec<u8> {
    (0..len)
        .map(|i| u8::try_from(i.wrapping_mul(13) % 251).expect("below 251"))
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_second_copy_of_a_file_waits_for_the_first() {
    let from = tempfile::tempdir().unwrap();
    let to = tempfile::tempdir().unwrap();
    let data = patterned(4 * 1024 * 1024);
    write(&from.path().join("big.bin"), &data);
    let slow: Arc<dyn Remote> = Arc::new(Slow::default());
    let request = || TransferRequest {
        source: Arc::clone(&slow),
        items: vec![path(&from.path().join("big.bin"))],
        target: local(),
        target_dir: path(to.path()),
    };
    let (queue, _events) = TransferQueue::new(4);
    let first = queue.enqueue(request(), Arc::new(FixedPolicy(ConflictAction::Overwrite)));
    wait_for(&queue, first, |s| s.bytes_done > 0).await;
    let answer = Answer::new(ConflictAction::Overwrite, false);
    let second = queue.enqueue(request(), Arc::clone(&answer) as Arc<dyn ConflictResolver>);

    // The second copy does not touch the file while the first writes it.
    tokio::time::sleep(Duration::from_millis(100)).await;
    let waiting = queue
        .snapshot()
        .into_iter()
        .find(|snapshot| snapshot.id == second)
        .unwrap();
    assert_eq!(waiting.bytes_done, 0);
    assert!(waiting.state.is_active(), "{waiting:?}");

    let done = settled(&queue, first).await;
    assert_eq!(done.state, TransferState::Completed, "{:?}", done.errors);
    // Then it finds the file there, as if it had started afterwards.
    let done = settled(&queue, second).await;
    assert_eq!(done.state, TransferState::Completed, "{:?}", done.errors);
    assert_eq!(answer.asked.load(Ordering::SeqCst), 1);
    assert_eq!(std::fs::read(to.path().join("big.bin")).unwrap(), data);
    assert_eq!(files_below(to.path()), ["big.bin"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_paused_copy_keeps_its_partial_file_from_another_copy() {
    let from = tempfile::tempdir().unwrap();
    let to = tempfile::tempdir().unwrap();
    let data = patterned(8 * 1024 * 1024);
    write(&from.path().join("big.bin"), &data);
    let slow: Arc<dyn Remote> = Arc::new(Slow::default());
    let request = || TransferRequest {
        source: Arc::clone(&slow),
        items: vec![path(&from.path().join("big.bin"))],
        target: local(),
        target_dir: path(to.path()),
    };
    let (queue, _events) = TransferQueue::new(4);
    let first = queue.enqueue(request(), Arc::new(FixedPolicy(ConflictAction::Overwrite)));
    wait_for(&queue, first, |s| s.bytes_done > 1024 * 1024).await;
    queue.pause(first);
    assert_eq!(settled(&queue, first).await.state, TransferState::Paused);
    let part = to.path().join(format!("big.bin{PART_SUFFIX}"));
    let partial = std::fs::read(&part).unwrap();

    let second = queue.enqueue(request(), Arc::new(FixedPolicy(ConflictAction::Overwrite)));
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(std::fs::read(&part).unwrap(), partial);
    // Cancelling the waiting copy leaves the paused one's file alone.
    queue.cancel(second);
    assert_eq!(
        settled(&queue, second).await.state,
        TransferState::Cancelled
    );
    assert_eq!(std::fs::read(&part).unwrap(), partial);

    queue.resume(first);
    let done = settled(&queue, first).await;
    assert_eq!(done.state, TransferState::Completed, "{:?}", done.errors);
    assert_eq!(std::fs::read(to.path().join("big.bin")).unwrap(), data);
    assert_eq!(files_below(to.path()), ["big.bin"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn cancelling_removes_partial_files() {
    let from = tempfile::tempdir().unwrap();
    let to = tempfile::tempdir().unwrap();
    write(&from.path().join("big.bin"), &vec![7_u8; 8 * 1024 * 1024]);
    let (queue, mut events) = TransferQueue::new(2);
    let id = queue.enqueue(
        TransferRequest {
            source: Arc::new(Slow::default()),
            items: vec![path(&from.path().join("big.bin"))],
            target: local(),
            target_dir: path(to.path()),
        },
        Arc::new(FixedPolicy(ConflictAction::Overwrite)),
    );
    wait_for(&queue, id, |s| s.bytes_done > 0).await;
    queue.cancel(id);
    assert_eq!(settled(&queue, id).await.state, TransferState::Cancelled);
    // Cleanup finishes before the transfer reports that it settled.
    loop {
        match events.next().await {
            Some(TransferEvent::Settled { id: settled, .. }) if settled == id => break,
            Some(_) => {}
            None => panic!("events ended"),
        }
    }
    assert_eq!(files_below(to.path()), Vec::<String>::new());
    assert!(queue.remove(id));
    assert!(queue.snapshot().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn unreadable_items_do_not_stop_the_others() {
    let from = tempfile::tempdir().unwrap();
    let to = tempfile::tempdir().unwrap();
    write(&from.path().join("good.txt"), b"good");
    #[cfg(unix)]
    std::os::unix::fs::symlink(from.path().join("missing"), from.path().join("dangling")).unwrap();
    let (queue, _events) = TransferQueue::new(2);
    let id = queue.enqueue(
        TransferRequest {
            source: local(),
            items: vec![
                path(&from.path().join("dangling")),
                path(&from.path().join("good.txt")),
            ],
            target: local(),
            target_dir: path(to.path()),
        },
        Arc::new(FixedPolicy(ConflictAction::Skip)),
    );
    let done = settled(&queue, id).await;
    assert_eq!(std::fs::read(to.path().join("good.txt")).unwrap(), b"good");
    assert_eq!(done.state, TransferState::Failed);
    assert_eq!(done.errors.len(), 1, "{:?}", done.errors);
    assert!(done.errors[0].contains("dangling"));
}

/// Local files behind the rules of an object store: a file appears only
/// once it is complete, nothing can be resumed, times cannot be set.
#[derive(Debug)]
struct ObjectStore {
    inner: LocalRemote,
    /// Where files are written until they are complete.
    staging: tempfile::TempDir,
    times_set: AtomicUsize,
    /// Like WebDAV instead: files appear while they are written, but
    /// cannot be resumed either.
    visible_while_written: bool,
    /// Like ProFTPD by default (with `visible_while_written`): says it can
    /// go on writing a file, but refuses when asked to.
    refuses_resume: bool,
}

impl ObjectStore {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: LocalRemote::new(),
            staging: tempfile::tempdir().unwrap(),
            times_set: AtomicUsize::new(0),
            visible_while_written: false,
            refuses_resume: false,
        })
    }

    async fn staged_writer(
        &self,
        target: &RemotePath,
        replace: bool,
    ) -> crate::Result<Box<dyn FileWriter>> {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let staged = self
            .staging
            .path()
            .join(NEXT.fetch_add(1, Ordering::Relaxed).to_string());
        let writer = self.inner.open_writer(&path(&staged), 0).await?;
        Ok(Box::new(StagedWriter {
            writer: Some(writer),
            staged,
            target: target.clone(),
            replace,
        }))
    }
}

/// Writes to a staging file and moves it into place when finished; a
/// writer dropped before that leaves nothing behind.
struct StagedWriter {
    writer: Option<Box<dyn FileWriter>>,
    staged: std::path::PathBuf,
    target: RemotePath,
    replace: bool,
}

impl Drop for StagedWriter {
    fn drop(&mut self) {
        if self.writer.is_some() {
            let _ = std::fs::remove_file(&self.staged);
        }
    }
}

#[async_trait]
impl FileWriter for StagedWriter {
    async fn write(&mut self, data: Bytes) -> crate::Result<()> {
        self.writer.as_mut().unwrap().write(data).await
    }
    fn confirmed(&self) -> u64 {
        0
    }
    async fn finish(mut self: Box<Self>) -> crate::Result<u64> {
        let length = self.writer.take().unwrap().finish().await?;
        let local = LocalRemote::new();
        let staged = path(&self.staged);
        if self.replace {
            local.rename_replace(&staged, &self.target).await?;
        } else {
            local.rename(&staged, &self.target).await?;
        }
        Ok(length)
    }
}

#[async_trait]
impl Remote for ObjectStore {
    fn label(&self) -> &'static str {
        "objects"
    }
    fn capabilities(&self) -> Capabilities {
        Capabilities {
            resume_writes: self.refuses_resume,
            atomic_writes: !self.visible_while_written,
            set_modified: false,
            permissions: false,
            rename_folders: true,
        }
    }
    async fn home_dir(&self) -> crate::Result<RemotePath> {
        self.inner.home_dir().await
    }
    async fn canonicalize(&self, path: &RemotePath) -> crate::Result<RemotePath> {
        self.inner.canonicalize(path).await
    }
    fn list(&self, path: &RemotePath) -> ListStream {
        self.inner.list(path)
    }
    async fn stat(&self, path: &RemotePath) -> crate::Result<Metadata> {
        self.inner.stat(path).await
    }
    async fn lstat(&self, path: &RemotePath) -> crate::Result<Metadata> {
        self.inner.lstat(path).await
    }
    async fn read_from(&self, path: &RemotePath, offset: u64) -> crate::Result<ByteStream> {
        self.inner.read_from(path, offset).await
    }
    async fn open_writer(
        &self,
        path: &RemotePath,
        offset: u64,
    ) -> crate::Result<Box<dyn FileWriter>> {
        if self.refuses_resume && offset > 0 {
            return Err(crate::Error::Unsupported("going on with an upload"));
        }
        assert_eq!(offset, 0, "an object store cannot resume");
        if self.visible_while_written {
            return self.inner.open_writer(path, 0).await;
        }
        if self.inner.lstat(path).await.is_ok() {
            return Err(crate::Error::AlreadyExists { path: path.clone() });
        }
        self.staged_writer(path, false).await
    }
    async fn open_replacing_writer(&self, path: &RemotePath) -> crate::Result<Box<dyn FileWriter>> {
        self.staged_writer(path, true).await
    }
    async fn rename(&self, from: &RemotePath, to: &RemotePath) -> crate::Result<()> {
        self.inner.rename(from, to).await
    }
    async fn rename_replace(&self, from: &RemotePath, to: &RemotePath) -> crate::Result<()> {
        self.inner.rename_replace(from, to).await
    }
    async fn set_modified(&self, _path: &RemotePath, _time: SystemTime) -> crate::Result<()> {
        self.times_set.fetch_add(1, Ordering::SeqCst);
        Err(crate::Error::Unsupported("setting times"))
    }
    async fn delete_file(&self, path: &RemotePath) -> crate::Result<()> {
        self.inner.delete_file(path).await
    }
    async fn delete_dir(&self, path: &RemotePath) -> crate::Result<()> {
        self.inner.delete_dir(path).await
    }
    async fn mkdir(&self, path: &RemotePath) -> crate::Result<()> {
        self.inner.mkdir(path).await
    }
    async fn chmod(&self, _path: &RemotePath, _mode: u32) -> crate::Result<()> {
        Err(crate::Error::Unsupported("permissions"))
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn writes_straight_to_a_target_that_writes_atomically() {
    let from = tempfile::tempdir().unwrap();
    let to = tempfile::tempdir().unwrap();
    write(&from.path().join("project/a.txt"), b"alpha");
    write(
        &from.path().join("project/sub/b.bin"),
        &vec![3_u8; 2_000_000],
    );
    write(&to.path().join("project/a.txt"), b"old");
    let store = ObjectStore::new();
    let (queue, _events) = TransferQueue::new(DEFAULT_PARALLEL_FILES);
    let id = queue.enqueue(
        TransferRequest {
            source: Arc::new(Slow::default()),
            items: vec![path(&from.path().join("project"))],
            target: Arc::clone(&store) as Arc<dyn Remote>,
            target_dir: path(to.path()),
        },
        Answer::new(ConflictAction::Overwrite, true),
    );
    // Nothing shows up half-written, and no partial file appears.
    while !queue
        .snapshot()
        .iter()
        .find(|snapshot| snapshot.id == id)
        .unwrap()
        .state
        .is_settled()
    {
        let files = files_below(to.path());
        assert!(
            !files.iter().any(|name| name.ends_with(PART_SUFFIX)),
            "{files:?}"
        );
        if let Ok(written) = std::fs::read(to.path().join("project/sub/b.bin")) {
            assert_eq!(written.len(), 2_000_000);
        }
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    let done = settled(&queue, id).await;
    assert_eq!(done.state, TransferState::Completed, "{:?}", done.errors);
    assert_eq!(
        std::fs::read(to.path().join("project/a.txt")).unwrap(),
        b"alpha",
        "replaced"
    );
    assert_eq!(
        std::fs::read(to.path().join("project/sub/b.bin")).unwrap(),
        vec![3_u8; 2_000_000]
    );
    assert_eq!(
        store.times_set.load(Ordering::SeqCst),
        0,
        "times are not set where they cannot be"
    );
    assert_eq!(std::fs::read_dir(store.staging.path()).unwrap().count(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn starts_a_file_again_where_the_target_cannot_resume() {
    let from = tempfile::tempdir().unwrap();
    let to = tempfile::tempdir().unwrap();
    let data: Vec<u8> = (0..8 * 1024 * 1024_u32)
        .map(|i| (i.wrapping_mul(13) % 251) as u8)
        .collect();
    write(&from.path().join("big.bin"), &data);
    let slow = Arc::new(Slow::default());
    let store = ObjectStore::new();
    let (queue, _events) = TransferQueue::new(2);
    let id = queue.enqueue(
        TransferRequest {
            source: Arc::clone(&slow) as Arc<dyn Remote>,
            items: vec![path(&from.path().join("big.bin"))],
            target: Arc::clone(&store) as Arc<dyn Remote>,
            target_dir: path(to.path()),
        },
        Arc::new(FixedPolicy(ConflictAction::Skip)),
    );
    wait_for(&queue, id, |s| s.bytes_done > 2 * 1024 * 1024).await;
    queue.pause(id);
    let paused = settled(&queue, id).await;
    assert_eq!(paused.state, TransferState::Paused);
    assert_eq!(files_below(to.path()), Vec::<String>::new());
    assert_eq!(
        std::fs::read_dir(store.staging.path()).unwrap().count(),
        0,
        "an abandoned write leaves nothing"
    );

    queue.resume(id);
    let done = settled(&queue, id).await;
    assert_eq!(done.state, TransferState::Completed, "{:?}", done.errors);
    assert_eq!(done.bytes_done, data.len() as u64);
    assert_eq!(std::fs::read(to.path().join("big.bin")).unwrap(), data);
    assert_eq!(*slow.reads_from.lock().unwrap(), [0, 0]);
}

#[tokio::test(flavor = "multi_thread")]
async fn rewrites_a_partial_file_from_the_start_where_the_target_cannot_resume() {
    let from = tempfile::tempdir().unwrap();
    let to = tempfile::tempdir().unwrap();
    let data: Vec<u8> = (0..8 * 1024 * 1024_u32)
        .map(|i| (i.wrapping_mul(17) % 251) as u8)
        .collect();
    write(&from.path().join("big.bin"), &data);
    let slow = Arc::new(Slow::default());
    let store = Arc::new(ObjectStore {
        visible_while_written: true,
        ..Arc::into_inner(ObjectStore::new()).unwrap()
    });
    let (queue, _events) = TransferQueue::new(2);
    let id = queue.enqueue(
        TransferRequest {
            source: Arc::clone(&slow) as Arc<dyn Remote>,
            items: vec![path(&from.path().join("big.bin"))],
            target: Arc::clone(&store) as Arc<dyn Remote>,
            target_dir: path(to.path()),
        },
        Arc::new(FixedPolicy(ConflictAction::Skip)),
    );
    wait_for(&queue, id, |s| s.bytes_done > 2 * 1024 * 1024).await;
    queue.pause(id);
    assert_eq!(settled(&queue, id).await.state, TransferState::Paused);
    assert_eq!(files_below(to.path()), [format!("big.bin{PART_SUFFIX}")]);

    queue.resume(id);
    let done = settled(&queue, id).await;
    assert_eq!(done.state, TransferState::Completed, "{:?}", done.errors);
    assert_eq!(done.bytes_done, data.len() as u64);
    assert_eq!(files_below(to.path()), ["big.bin"]);
    assert_eq!(std::fs::read(to.path().join("big.bin")).unwrap(), data);
    assert_eq!(*slow.reads_from.lock().unwrap(), [0, 0]);
}

#[tokio::test(flavor = "multi_thread")]
async fn starts_a_file_again_where_the_target_refuses_to_resume() {
    let from = tempfile::tempdir().unwrap();
    let to = tempfile::tempdir().unwrap();
    let data: Vec<u8> = (0..8 * 1024 * 1024_u32)
        .map(|i| (i.wrapping_mul(19) % 251) as u8)
        .collect();
    write(&from.path().join("big.bin"), &data);
    let slow = Arc::new(Slow::default());
    let store = Arc::new(ObjectStore {
        visible_while_written: true,
        refuses_resume: true,
        ..Arc::into_inner(ObjectStore::new()).unwrap()
    });
    let (queue, _events) = TransferQueue::new(2);
    let id = queue.enqueue(
        TransferRequest {
            source: Arc::clone(&slow) as Arc<dyn Remote>,
            items: vec![path(&from.path().join("big.bin"))],
            target: Arc::clone(&store) as Arc<dyn Remote>,
            target_dir: path(to.path()),
        },
        Arc::new(FixedPolicy(ConflictAction::Skip)),
    );
    wait_for(&queue, id, |s| s.bytes_done > 2 * 1024 * 1024).await;
    queue.pause(id);
    assert_eq!(settled(&queue, id).await.state, TransferState::Paused);

    queue.resume(id);
    let done = settled(&queue, id).await;
    assert_eq!(done.state, TransferState::Completed, "{:?}", done.errors);
    assert_eq!(done.bytes_done, data.len() as u64, "counted once");
    assert_eq!(files_below(to.path()), ["big.bin"]);
    assert_eq!(std::fs::read(to.path().join("big.bin")).unwrap(), data);
    // Asked to go on where it stopped, then from the start.
    let reads = slow.reads_from.lock().unwrap().clone();
    assert_eq!(reads.len(), 3, "{reads:?}");
    assert!(reads[0] == 0 && reads[1] > 0 && reads[2] == 0, "{reads:?}");
}

/// A server (to the transfer engine) on local disk that counts the
/// questions it gets, and where another program writes `late` just after
/// the folder was listed.
#[derive(Debug)]
struct Counting {
    inner: LocalRemote,
    stats: AtomicUsize,
    lists: AtomicUsize,
    late: Mutex<Option<std::path::PathBuf>>,
}

#[async_trait]
impl Remote for Counting {
    fn label(&self) -> &'static str {
        "counting"
    }
    async fn home_dir(&self) -> crate::Result<RemotePath> {
        self.inner.home_dir().await
    }
    async fn canonicalize(&self, path: &RemotePath) -> crate::Result<RemotePath> {
        self.inner.canonicalize(path).await
    }
    fn list(&self, path: &RemotePath) -> ListStream {
        self.lists.fetch_add(1, Ordering::SeqCst);
        // Written once the listing is complete.
        let late = self.late.lock().unwrap().take();
        self.inner
            .list(path)
            .chain(futures::stream::once(async move {
                if let Some(late) = late {
                    write(&late, b"theirs");
                }
                Ok(Vec::new())
            }))
            .boxed()
    }
    async fn stat(&self, path: &RemotePath) -> crate::Result<Metadata> {
        self.stats.fetch_add(1, Ordering::SeqCst);
        self.inner.stat(path).await
    }
    async fn lstat(&self, path: &RemotePath) -> crate::Result<Metadata> {
        self.inner.lstat(path).await
    }
    async fn read_from(&self, path: &RemotePath, offset: u64) -> crate::Result<ByteStream> {
        self.inner.read_from(path, offset).await
    }
    async fn open_writer(
        &self,
        path: &RemotePath,
        offset: u64,
    ) -> crate::Result<Box<dyn FileWriter>> {
        self.inner.open_writer(path, offset).await
    }
    async fn rename(&self, from: &RemotePath, to: &RemotePath) -> crate::Result<()> {
        self.inner.rename(from, to).await
    }
    async fn rename_replace(&self, from: &RemotePath, to: &RemotePath) -> crate::Result<()> {
        self.inner.rename_replace(from, to).await
    }
    async fn set_modified(&self, path: &RemotePath, time: SystemTime) -> crate::Result<()> {
        self.inner.set_modified(path, time).await
    }
    async fn delete_file(&self, path: &RemotePath) -> crate::Result<()> {
        self.inner.delete_file(path).await
    }
    async fn delete_dir(&self, path: &RemotePath) -> crate::Result<()> {
        self.inner.delete_dir(path).await
    }
    async fn mkdir(&self, path: &RemotePath) -> crate::Result<()> {
        self.inner.mkdir(path).await
    }
    async fn chmod(&self, path: &RemotePath, mode: u32) -> crate::Result<()> {
        self.inner.chmod(path, mode).await
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn many_files_into_a_folder_take_one_listing_and_late_arrivals_are_asked_about() {
    let from = tempfile::tempdir().unwrap();
    let to = tempfile::tempdir().unwrap();
    for index in 0..40 {
        write(
            &from.path().join(format!("many/f{index:02}.txt")),
            format!("file {index}").as_bytes(),
        );
    }
    let late = to.path().join("many/f07.txt");
    let target = Arc::new(Counting {
        inner: LocalRemote::new(),
        stats: AtomicUsize::new(0),
        lists: AtomicUsize::new(0),
        late: Mutex::new(Some(late.clone())),
    });
    let answer = Answer::new(ConflictAction::Skip, false);
    let (queue, _events) = TransferQueue::new(DEFAULT_PARALLEL_FILES);
    let id = queue.enqueue(
        TransferRequest {
            source: local(),
            items: vec![path(&from.path().join("many"))],
            target: Arc::clone(&target) as Arc<dyn Remote>,
            target_dir: path(to.path()),
        },
        Arc::clone(&answer) as Arc<dyn ConflictResolver>,
    );
    let done = settled(&queue, id).await;
    assert_eq!(done.state, TransferState::Completed, "{:?}", done.errors);
    assert_eq!(done.files_skipped, 1, "{done:?}");
    assert_eq!(
        answer.asked.load(Ordering::SeqCst),
        1,
        "asked about the late file"
    );
    assert_eq!(std::fs::read(&late).unwrap(), b"theirs", "left as it was");
    assert_eq!(
        std::fs::read(to.path().join("many/f08.txt")).unwrap(),
        b"file 8"
    );
    assert_eq!(target.lists.load(Ordering::SeqCst), 1, "one listing");
    // The plan's questions about folders, and the late file's.
    let stats = target.stats.load(Ordering::SeqCst);
    assert!(stats < 10, "{stats} questions instead of one per file");
    let files = files_below(to.path());
    assert_eq!(files.len(), 41, "the folder and its 40 files: {files:?}");
    assert!(
        !files.iter().any(|name| name.ends_with(PART_SUFFIX)),
        "{files:?}"
    );
}
