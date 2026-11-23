use std::path::Path;
use std::time::{Duration, Instant, UNIX_EPOCH};

use super::*;
use crate::remote::local::LocalRemote;
use crate::transfer::{
    ConflictAction, DEFAULT_PARALLEL_FILES, FixedPolicy, TransferQueue, TransferState,
};

fn local() -> Arc<dyn Remote> {
    Arc::new(LocalRemote::new())
}

fn path(path: &Path) -> RemotePath {
    RemotePath::parse(path.to_str().unwrap()).unwrap()
}

/// Writes `contents` to `path` with the modification time `seconds`
/// after the epoch.
fn write(path: &Path, contents: &[u8], seconds: u64) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, contents).unwrap();
    std::fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(UNIX_EPOCH + Duration::from_secs(seconds))
        .unwrap();
}

fn options(mode: SyncMode, ignore: &str) -> SyncOptions {
    SyncOptions {
        mode,
        ignore: IgnoreRules::parse(ignore),
    }
}

/// `(relative, action)` of every item.
fn actions(preview: &SyncPreview) -> Vec<(&str, SyncAction)> {
    preview
        .items
        .iter()
        .map(|item| (item.relative.as_str(), item.action))
        .collect()
}

/// A source and a target that differ in every way a sync tells apart.
fn trees() -> (tempfile::TempDir, tempfile::TempDir) {
    let (source, target) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (s, t) = (source.path(), target.path());
    write(&s.join("same.txt"), b"same", 1_000_000);
    write(&t.join("same.txt"), b"same", 1_000_001);
    write(&s.join("bigger.txt"), b"longer now", 1_000_000);
    write(&t.join("bigger.txt"), b"short", 1_000_000);
    write(&s.join("newer.txt"), b"abcd", 2_000_000);
    write(&t.join("newer.txt"), b"wxyz", 1_000_000);
    // Uploaded later where times are not kept: the same.
    write(&s.join("uploaded.txt"), b"abcd", 1_000_000);
    write(&t.join("uploaded.txt"), b"abcd", 3_000_000);
    write(&s.join("edited-there.txt"), b"old", 1_000_000);
    write(&t.join("edited-there.txt"), b"edited", 2_000_000);
    write(&s.join("new/deep/file.txt"), b"new", 1_000_000);
    std::fs::create_dir_all(s.join("new/empty")).unwrap();
    write(&s.join("clash"), b"file", 1_000_000);
    std::fs::create_dir_all(t.join("clash")).unwrap();
    write(&t.join("only-there.txt"), b"extra", 1_000_000);
    write(&t.join("gone/a.txt"), b"a", 1_000_000);
    write(&t.join("gone/sub/b.txt"), b"b", 1_000_000);
    write(&t.join("keeps/.DS_Store"), b"x", 1_000_000);
    write(&t.join("keeps/c.txt"), b"c", 1_000_000);
    write(&s.join("cache/x.tmp"), b"tmp", 1_000_000);
    write(&s.join("half.ferge-part"), b"partial", 1_000_000);
    (source, target)
}

#[tokio::test]
async fn updating_copies_what_is_new_or_changed_and_deletes_nothing() {
    let (source, target) = trees();
    let preview = compare(
        local(),
        &path(source.path()),
        local(),
        &path(target.path()),
        &options(SyncMode::Update, "*.tmp\n.DS_Store\n"),
    )
    .await
    .unwrap();
    assert_eq!(
        actions(&preview),
        [
            ("bigger.txt", SyncAction::Changed),
            ("clash", SyncAction::Conflict),
            ("edited-there.txt", SyncAction::NewerInTarget),
            ("new/deep/file.txt", SyncAction::New),
            ("newer.txt", SyncAction::Changed),
        ]
    );
    assert_eq!(preview.folders, ["cache", "new", "new/deep", "new/empty"]);
    assert_eq!(preview.bytes(), 10 + 3 + 4);
    assert!(!preview.deletes_much());
    assert!(!preview.is_empty());
}

#[tokio::test]
async fn mirroring_deletes_the_rest_but_never_what_is_ignored() {
    let (source, target) = trees();
    let preview = compare(
        local(),
        &path(source.path()),
        local(),
        &path(target.path()),
        &options(SyncMode::Mirror, "*.tmp\n.DS_Store\n!oops\n"),
    )
    .await
    .unwrap();
    let shown = actions(&preview);
    for expected in [
        ("edited-there.txt", SyncAction::ReplacesNewer),
        ("gone", SyncAction::Delete),
        ("gone/a.txt", SyncAction::Delete),
        ("gone/sub", SyncAction::Delete),
        ("gone/sub/b.txt", SyncAction::Delete),
        ("keeps/c.txt", SyncAction::Delete),
        ("only-there.txt", SyncAction::Delete),
    ] {
        assert!(shown.contains(&expected), "{expected:?} in {shown:?}");
    }
    assert!(
        !shown.contains(&("keeps", SyncAction::Delete)),
        "a folder with something ignored stays"
    );
    assert_eq!(preview.problems.len(), 1, "{:?}", preview.problems);

    // Done as shown, a second comparison finds nothing to do.
    let (queue, _events) = TransferQueue::new(DEFAULT_PARALLEL_FILES);
    let id = queue
        .enqueue_sync(
            local(),
            local(),
            &preview,
            Arc::new(FixedPolicy(ConflictAction::Skip)),
        )
        .unwrap();
    let done = settled(&queue, id).await;
    assert_eq!(done.state, TransferState::Completed, "{:?}", done.errors);
    assert_eq!(done.files_done, done.files_total, "{:?}", done.errors);
    let t = target.path();
    assert!(!t.join("gone").exists());
    assert!(!t.join("only-there.txt").exists());
    assert!(t.join("keeps/.DS_Store").exists());
    assert!(!t.join("keeps/c.txt").exists());
    assert!(t.join("new/empty").is_dir());
    assert!(!t.join("cache/x.tmp").exists());
    assert!(!t.join("half.ferge-part").exists());
    assert_eq!(std::fs::read(t.join("edited-there.txt")).unwrap(), b"old");
    assert_eq!(std::fs::read(t.join("bigger.txt")).unwrap(), b"longer now");
    let again = compare(
        local(),
        &path(source.path()),
        local(),
        &path(target.path()),
        &options(SyncMode::Mirror, "*.tmp\n.DS_Store\n"),
    )
    .await
    .unwrap();
    assert_eq!(actions(&again), [("clash", SyncAction::Conflict)]);
    assert!(again.is_empty());
}

#[tokio::test]
async fn deletes_only_what_is_as_the_comparison_saw_it() {
    let (source, target) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    write(&source.path().join("keep.txt"), b"k", 1_000_000);
    write(&target.path().join("extra.txt"), b"extra", 1_000_000);
    write(&target.path().join("touched.txt"), b"before", 1_000_000);
    let preview = compare(
        local(),
        &path(source.path()),
        local(),
        &path(target.path()),
        &options(SyncMode::Mirror, ""),
    )
    .await
    .unwrap();
    // Someone writes to the target after the comparison.
    write(&target.path().join("touched.txt"), b"after!", 1_000_100);
    let (queue, _events) = TransferQueue::new(DEFAULT_PARALLEL_FILES);
    let id = queue
        .enqueue_sync(
            local(),
            local(),
            &preview,
            Arc::new(FixedPolicy(ConflictAction::Skip)),
        )
        .unwrap();
    let done = settled(&queue, id).await;
    assert_eq!(done.state, TransferState::Failed);
    assert!(
        done.errors[0].contains("changed since the comparison"),
        "{:?}",
        done.errors
    );
    assert!(!target.path().join("extra.txt").exists());
    assert_eq!(
        std::fs::read(target.path().join("touched.txt")).unwrap(),
        b"after!"
    );
    assert!(target.path().join("keep.txt").exists());
}

#[tokio::test]
async fn an_empty_or_missing_target_takes_everything() {
    let source = tempfile::tempdir().unwrap();
    write(&source.path().join("a/b.txt"), b"b", 1_000_000);
    let parent = tempfile::tempdir().unwrap();
    let missing = parent.path().join("not yet");
    let preview = compare(
        local(),
        &path(source.path()),
        local(),
        &path(&missing),
        &options(SyncMode::Mirror, ""),
    )
    .await
    .unwrap();
    assert_eq!(preview.folders, ["", "a"]);
    assert_eq!(actions(&preview), [("a/b.txt", SyncAction::New)]);
    let (queue, _events) = TransferQueue::new(DEFAULT_PARALLEL_FILES);
    let id = queue
        .enqueue_sync(
            local(),
            local(),
            &preview,
            Arc::new(FixedPolicy(ConflictAction::Skip)),
        )
        .unwrap();
    assert_eq!(settled(&queue, id).await.state, TransferState::Completed);
    assert_eq!(std::fs::read(missing.join("a/b.txt")).unwrap(), b"b");
}

#[tokio::test]
async fn warns_before_deleting_most_of_the_target() {
    let (source, target) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    write(&source.path().join("one.txt"), b"1", 1_000_000);
    for index in 0..30 {
        write(&target.path().join(format!("f{index}")), b"x", 1_000_000);
    }
    let preview = compare(
        local(),
        &path(source.path()),
        local(),
        &path(target.path()),
        &options(SyncMode::Mirror, ""),
    )
    .await
    .unwrap();
    assert_eq!(preview.count(SyncAction::Delete), 30);
    assert!(preview.deletes_much());
}

#[cfg(unix)]
#[tokio::test]
async fn a_source_folder_that_cannot_be_read_stops_the_comparison() {
    use std::os::unix::fs::PermissionsExt as _;
    let (source, target) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    write(&source.path().join("closed/a.txt"), b"a", 1_000_000);
    write(&target.path().join("closed/a.txt"), b"a", 1_000_000);
    let closed = source.path().join("closed");
    std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(0o000)).unwrap();
    // Root reads it anyway; then there is nothing to show.
    let unreadable = std::fs::read_dir(&closed).is_err();
    let result = compare(
        local(),
        &path(source.path()),
        local(),
        &path(target.path()),
        &options(SyncMode::Mirror, ""),
    )
    .await;
    std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(0o755)).unwrap();
    if unreadable {
        assert!(result.is_err(), "taken for empty: {result:?}");
    }
}

async fn settled(
    queue: &TransferQueue,
    id: crate::transfer::TransferId,
) -> crate::transfer::TransferSnapshot {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let snapshot = queue
            .snapshot()
            .into_iter()
            .find(|snapshot| snapshot.id == id)
            .unwrap();
        if snapshot.state.is_settled() {
            return snapshot;
        }
        assert!(Instant::now() < deadline, "timed out: {snapshot:?}");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

#[tokio::test]
async fn refuses_folders_within_each_other() {
    let dir = tempfile::tempdir().unwrap();
    write(&dir.path().join("src/a.txt"), b"a", 1_000_000);
    for (source, target) in [
        (dir.path().join("src"), dir.path().to_owned()),
        (dir.path().to_owned(), dir.path().join("src")),
        (dir.path().join("src"), dir.path().join("src")),
    ] {
        let result = compare(
            local(),
            &path(&source),
            local(),
            &path(&target),
            &options(SyncMode::Mirror, ""),
        )
        .await;
        assert!(result.is_err(), "{source:?} into {target:?}");
    }
    assert!(dir.path().join("src/a.txt").exists());
}

#[cfg(unix)]
#[tokio::test]
async fn what_the_source_skips_stays_in_the_target() {
    let (source, target) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (s, t) = (source.path(), target.path());
    std::fs::create_dir_all(s.join("real")).unwrap();
    std::os::unix::fs::symlink(s.join("real"), s.join("photos")).unwrap();
    std::os::unix::fs::symlink(s.join("nowhere"), s.join("notes.txt")).unwrap();
    write(&t.join("photos/a.jpg"), b"a", 1_000_000);
    write(&t.join("notes.txt"), b"n", 1_000_000);
    let preview = compare(
        local(),
        &path(s),
        local(),
        &path(t),
        &options(SyncMode::Mirror, ""),
    )
    .await
    .unwrap();
    assert_eq!(
        preview.count(SyncAction::Delete),
        0,
        "{:?}",
        actions(&preview)
    );
    assert_ne!(preview.problems, Vec::<String>::new());
}

#[tokio::test]
async fn a_file_changed_in_the_target_since_the_comparison_is_not_replaced() {
    let (source, target) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    write(&source.path().join("doc.txt"), b"source, new", 2_000_000);
    write(&target.path().join("doc.txt"), b"old", 1_000_000);
    let preview = compare(
        local(),
        &path(source.path()),
        local(),
        &path(target.path()),
        &options(SyncMode::Update, ""),
    )
    .await
    .unwrap();
    assert_eq!(actions(&preview), [("doc.txt", SyncAction::Changed)]);
    write(&target.path().join("doc.txt"), b"edited there", 3_000_000);
    let (queue, _events) = TransferQueue::new(DEFAULT_PARALLEL_FILES);
    let id = queue
        .enqueue_sync(
            local(),
            local(),
            &preview,
            Arc::new(FixedPolicy(ConflictAction::Skip)),
        )
        .unwrap();
    let done = settled(&queue, id).await;
    assert_eq!(done.state, TransferState::Failed);
    assert!(
        done.errors[0].contains("changed since the comparison"),
        "{:?}",
        done.errors
    );
    assert_eq!(
        std::fs::read(target.path().join("doc.txt")).unwrap(),
        b"edited there"
    );
}
