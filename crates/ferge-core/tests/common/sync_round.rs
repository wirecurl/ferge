//! One sync round trip, the same for every protocol: mirror a local tree
//! into an empty folder on the server, find nothing to do right after,
//! then pick up a change and a deletion.

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use ferge_core::remote::local::LocalRemote;
use ferge_core::sync::{IgnoreRules, SyncAction, SyncMode, SyncOptions, SyncPreview, compare};
use ferge_core::transfer::{ConflictAction, FixedPolicy, TransferQueue, TransferState};
use ferge_core::{EntryName, Remote, RemotePath};

fn write(path: &Path, contents: &[u8], time: SystemTime) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, contents).unwrap();
    std::fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(time)
        .unwrap();
}

async fn run(queue: &TransferQueue, remote: &Arc<dyn Remote>, preview: &SyncPreview) {
    let local: Arc<dyn Remote> = Arc::new(LocalRemote::new());
    let id = queue
        .enqueue_sync(
            local,
            Arc::clone(remote),
            preview,
            Arc::new(FixedPolicy(ConflictAction::Skip)),
        )
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let snapshot = queue.snapshot().into_iter().find(|s| s.id == id).unwrap();
        if snapshot.state.is_settled() {
            assert_eq!(
                snapshot.state,
                TransferState::Completed,
                "{:?}",
                snapshot.errors
            );
            return;
        }
        assert!(Instant::now() < deadline, "{snapshot:?}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn shown(preview: &SyncPreview) -> Vec<(String, SyncAction)> {
    preview
        .items
        .iter()
        .map(|item| (item.relative.clone(), item.action))
        .collect()
}

/// Mirrors a local tree into `dir` (empty) on `remote` and back again.
pub(crate) async fn round_trip(remote: Arc<dyn Remote>, dir: &RemotePath) {
    let source = tempfile::tempdir().unwrap();
    let s = source.path();
    // Times with seconds, as files have them.
    let day = UNIX_EPOCH + Duration::from_secs(1_700_000_037);
    write(&s.join("a.txt"), b"alpha", day);
    let big: Vec<u8> = (0..300_000_u32).map(|i| (i % 251) as u8).collect();
    write(&s.join("sub/b.bin"), &big, day + Duration::from_secs(61));
    write(
        &s.join("sub/deeper/c.txt"),
        b"see",
        day + Duration::from_secs(3_601),
    );
    write(&s.join("skip.tmp"), b"ignored", day);
    std::fs::create_dir_all(s.join("empty")).unwrap();
    let source_dir = RemotePath::parse(s.to_str().unwrap()).unwrap();
    let local: Arc<dyn Remote> = Arc::new(LocalRemote::new());
    let options = SyncOptions {
        mode: SyncMode::Mirror,
        ignore: IgnoreRules::parse("*.tmp"),
    };
    let compare_now = || {
        compare(
            Arc::clone(&local),
            &source_dir,
            Arc::clone(&remote),
            dir,
            &options,
        )
    };

    let first = compare_now().await.unwrap();
    assert_eq!(first.count(SyncAction::New), 3, "{:?}", shown(&first));
    let (queue, _events) = TransferQueue::new(4);
    run(&queue, &remote, &first).await;
    let second = compare_now().await.unwrap();
    assert!(
        second.is_empty(),
        "right after the sync: {:?}",
        shown(&second)
    );

    // A change and a deletion.
    write(
        &s.join("a.txt"),
        b"alpha, longer",
        day + Duration::from_hours(24),
    );
    std::fs::remove_file(s.join("sub/deeper/c.txt")).unwrap();
    let third = compare_now().await.unwrap();
    assert_eq!(
        shown(&third),
        [
            ("a.txt".to_owned(), SyncAction::Changed),
            ("sub/deeper/c.txt".to_owned(), SyncAction::Delete)
        ]
    );
    run(&queue, &remote, &third).await;
    let a = dir.join(&EntryName::new("a.txt").unwrap());
    assert_eq!(remote.stat(&a).await.unwrap().size, 13);
    let fourth = compare_now().await.unwrap();
    assert!(
        fourth.is_empty(),
        "after the second sync: {:?}",
        shown(&fourth)
    );
}
