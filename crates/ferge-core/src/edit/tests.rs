use std::os::unix::fs::PermissionsExt as _;
use std::sync::atomic::AtomicUsize;
use std::time::Instant;

use super::*;
use crate::remote::local::LocalRemote;

/// Answers questions as told and counts them.
#[derive(Debug, Default)]
struct Answers {
    replace: AtomicBool,
    asked: AtomicUsize,
}

#[async_trait]
impl EditQuestions for Answers {
    async fn replace_changed(&self, _conflict: EditConflict) -> bool {
        self.asked.fetch_add(1, Ordering::Relaxed);
        self.replace.load(Ordering::Relaxed)
    }
}

struct Fixture {
    _root: tempfile::TempDir,
    server: PathBuf,
    copies: PathBuf,
    remote: Arc<dyn Remote>,
    answers: Arc<Answers>,
    editing: Editing,
}

fn fixture() -> Fixture {
    let root = tempfile::tempdir().expect("tempdir");
    let server = root.path().join("server");
    std::fs::create_dir(&server).expect("server");
    let copies = root.path().join("edit");
    let answers = Arc::new(Answers::default());
    let (editing, _events) = Editing::new(copies.clone(), Arc::clone(&answers) as _);
    Fixture {
        _root: root,
        server,
        copies,
        remote: Arc::new(LocalRemote::new()),
        answers,
        editing,
    }
}

fn remote_path(path: &Path) -> RemotePath {
    RemotePath::parse(path.to_str().expect("utf-8")).expect("path")
}

/// Waits until the only session is in a state `done` accepts.
async fn wait_for(editing: &Editing, done: impl Fn(&EditState) -> bool) -> EditState {
    let start = Instant::now();
    loop {
        if let Some(snapshot) = editing.snapshot().first()
            && done(&snapshot.state)
        {
            return snapshot.state.clone();
        }
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "{:?}",
            editing.snapshot()
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn wait_until_ended(editing: &Editing) {
    let start = Instant::now();
    while !editing.snapshot().is_empty() {
        assert!(start.elapsed() < Duration::from_secs(10));
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Saves like many editors do: a new file renamed over the old one.
fn save(copy: &Path, text: &str) {
    let temporary = copy.with_extension("tmp-save");
    std::fs::write(&temporary, text).expect("write");
    std::fs::rename(&temporary, copy).expect("rename");
}

fn uploaded(state: &EditState) -> bool {
    matches!(state, EditState::Uploaded(_))
}

#[tokio::test]
async fn saves_are_uploaded_with_the_permissions_of_the_file() {
    let fx = fixture();
    let file = fx.server.join("app.conf");
    std::fs::write(&file, "old\n").expect("file");
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o640)).expect("mode");
    let copy = fx
        .editing
        .open(Arc::clone(&fx.remote), remote_path(&file))
        .await
        .expect("open");
    assert_eq!(copy.file_name(), file.file_name());
    assert_eq!(std::fs::read_to_string(&copy).expect("copy"), "old\n");
    let mode = |path: &Path| {
        std::fs::metadata(path)
            .expect("metadata")
            .permissions()
            .mode()
            & 0o777
    };
    assert_eq!(mode(&copy), 0o600);
    assert_eq!(mode(copy.parent().expect("folder")), 0o700);

    save(&copy, "new\n");
    wait_for(&fx.editing, uploaded).await;
    assert_eq!(std::fs::read_to_string(&file).expect("server"), "new\n");
    assert_eq!(mode(&file), 0o640);
    assert_eq!(fx.answers.asked.load(Ordering::Relaxed), 0);
    // No partial file is left beside it.
    let names: Vec<_> = std::fs::read_dir(&fx.server)
        .expect("list")
        .map(|entry| entry.expect("entry").file_name())
        .collect();
    assert_eq!(names, [std::ffi::OsString::from("app.conf")]);

    // A second save goes up as well, without a question: the server's file
    // is what ferge put there.
    save(&copy, "newer\n");
    let start = Instant::now();
    while std::fs::read_to_string(&file).expect("server") != "newer\n" {
        assert!(start.elapsed() < Duration::from_secs(10));
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(fx.answers.asked.load(Ordering::Relaxed), 0);

    fx.editing.end(fx.editing.snapshot()[0].id);
    wait_until_ended(&fx.editing).await;
    assert!(!copy.exists());
    assert_eq!(std::fs::read_dir(&fx.copies).expect("copies").count(), 0);
}

#[tokio::test]
async fn opening_the_same_file_again_gives_the_same_copy() {
    let fx = fixture();
    let file = fx.server.join("a.txt");
    std::fs::write(&file, "a").expect("file");
    let first = fx
        .editing
        .open(Arc::clone(&fx.remote), remote_path(&file))
        .await
        .expect("open");
    let second = fx
        .editing
        .open(Arc::clone(&fx.remote), remote_path(&file))
        .await
        .expect("open");
    assert_eq!(first, second);
    assert_eq!(fx.editing.snapshot().len(), 1);
}

#[tokio::test]
async fn a_file_changed_on_the_server_is_asked_about() {
    let fx = fixture();
    let file = fx.server.join("notes.txt");
    std::fs::write(&file, "mine").expect("file");
    let copy = fx
        .editing
        .open(Arc::clone(&fx.remote), remote_path(&file))
        .await
        .expect("open");
    // Someone else changes it.
    std::fs::write(&file, "theirs, longer").expect("theirs");

    save(&copy, "mine, edited");
    assert_eq!(
        wait_for(&fx.editing, |state| *state == EditState::Kept).await,
        EditState::Kept
    );
    assert_eq!(
        std::fs::read_to_string(&file).expect("server"),
        "theirs, longer"
    );
    assert_eq!(fx.answers.asked.load(Ordering::Relaxed), 1);

    // Asked again, the user replaces it.
    fx.answers.replace.store(true, Ordering::Relaxed);
    fx.editing.retry(fx.editing.snapshot()[0].id);
    wait_for(&fx.editing, uploaded).await;
    assert_eq!(
        std::fs::read_to_string(&file).expect("server"),
        "mine, edited"
    );
    assert_eq!(fx.answers.asked.load(Ordering::Relaxed), 2);
}

#[tokio::test]
async fn without_the_check_a_changed_file_is_replaced() {
    let fx = fixture();
    fx.editing.set_check_conflicts(false);
    let file = fx.server.join("notes.txt");
    std::fs::write(&file, "mine").expect("file");
    let copy = fx
        .editing
        .open(Arc::clone(&fx.remote), remote_path(&file))
        .await
        .expect("open");
    std::fs::write(&file, "theirs, longer").expect("theirs");
    save(&copy, "mine, edited");
    wait_for(&fx.editing, uploaded).await;
    assert_eq!(
        std::fs::read_to_string(&file).expect("server"),
        "mine, edited"
    );
    assert_eq!(fx.answers.asked.load(Ordering::Relaxed), 0);
}

#[tokio::test]
async fn a_save_without_changes_uploads_nothing() {
    let fx = fixture();
    let file = fx.server.join("same.txt");
    std::fs::write(&file, "same").expect("file");
    let copy = fx
        .editing
        .open(Arc::clone(&fx.remote), remote_path(&file))
        .await
        .expect("open");
    // Someone else changes the server's file; a save that changes nothing
    // must neither ask nor replace it.
    std::fs::write(&file, "theirs").expect("theirs");
    save(&copy, "same");
    tokio::time::sleep(SETTLE * 3).await;
    assert_eq!(std::fs::read_to_string(&file).expect("server"), "theirs");
    assert_eq!(fx.answers.asked.load(Ordering::Relaxed), 0);
    assert_eq!(fx.editing.snapshot()[0].state, EditState::Watching);
}

#[tokio::test]
async fn a_link_stays_a_link() {
    let fx = fixture();
    let target = fx.server.join("real.conf");
    let link = fx.server.join("link.conf");
    std::fs::write(&target, "real").expect("file");
    std::os::unix::fs::symlink(&target, &link).expect("link");
    let copy = fx
        .editing
        .open(Arc::clone(&fx.remote), remote_path(&link))
        .await
        .expect("open");
    save(&copy, "edited");
    wait_for(&fx.editing, uploaded).await;
    assert!(std::fs::symlink_metadata(&link).expect("link").is_symlink());
    assert_eq!(std::fs::read_to_string(&target).expect("target"), "edited");
}

#[tokio::test]
async fn ending_uploads_what_is_left_and_keeps_what_could_not_go() {
    let fx = fixture();
    let file = fx.server.join("late.txt");
    std::fs::write(&file, "a").expect("file");
    let copy = fx
        .editing
        .open(Arc::clone(&fx.remote), remote_path(&file))
        .await
        .expect("open");
    // Saved and ended at once: the end still uploads it.
    std::fs::write(&copy, "b").expect("save");
    fx.editing.end_using(&fx.remote);
    wait_until_ended(&fx.editing).await;
    assert_eq!(std::fs::read_to_string(&file).expect("server"), "b");
    assert!(!copy.exists());

    // A copy whose upload the user declined survives the end.
    let copy = fx
        .editing
        .open(Arc::clone(&fx.remote), remote_path(&file))
        .await
        .expect("open");
    std::fs::write(&file, "theirs, longer").expect("theirs");
    save(&copy, "c");
    wait_for(&fx.editing, |state| *state == EditState::Kept).await;
    fx.editing.end(fx.editing.snapshot()[0].id);
    wait_until_ended(&fx.editing).await;
    assert_eq!(std::fs::read_to_string(&copy).expect("kept"), "c");
}

#[tokio::test]
async fn folders_and_missing_files_are_refused() {
    let fx = fixture();
    assert!(
        fx.editing
            .open(Arc::clone(&fx.remote), remote_path(&fx.server))
            .await
            .is_err()
    );
    assert!(
        fx.editing
            .open(Arc::clone(&fx.remote), remote_path(&fx.server.join("none")))
            .await
            .is_err()
    );
    assert!(fx.editing.snapshot().is_empty());
}

#[tokio::test]
async fn leftovers_are_removed_unless_they_hold_lost_changes() {
    let dir = tempfile::tempdir().expect("tempdir");
    let leftover = |name: &str, text: &str, recorded: &str| {
        let folder = dir.path().join(name);
        std::fs::create_dir(&folder).expect("folder");
        std::fs::write(folder.join("a.txt"), text).expect("copy");
        let hash = hex(&Sha256::digest(recorded.as_bytes()));
        std::fs::write(
            record_path(&folder),
            serde_json::json!({ "path": "/srv/a.txt", "sha256": hash }).to_string(),
        )
        .expect("record");
        folder
    };
    let uploaded = leftover("1-1-1", "same", "same");
    let lost = leftover("1-2-1", "changed", "same");
    clean_up(dir.path()).await;
    assert!(!uploaded.exists() && !record_path(&uploaded).exists());
    assert!(lost.exists() && record_path(&lost).exists());
}

#[tokio::test]
async fn a_file_in_a_folder_without_write_access_is_written_in_place() {
    use std::os::unix::fs::MetadataExt as _;
    let fx = fixture();
    let folder = fx.server.join("locked");
    std::fs::create_dir(&folder).expect("folder");
    let file = folder.join("site.conf");
    std::fs::write(&file, "old").expect("file");
    let inode = std::fs::metadata(&file).expect("metadata").ino();
    std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o555)).expect("mode");
    let copy = fx
        .editing
        .open(Arc::clone(&fx.remote), remote_path(&file))
        .await
        .expect("open");
    save(&copy, "new, longer");
    let state = wait_for(&fx.editing, |state| {
        matches!(state, EditState::Uploaded(_) | EditState::Failed(_))
    })
    .await;
    std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o755)).expect("mode");
    assert!(uploaded(&state), "{state:?}");
    assert_eq!(
        std::fs::read_to_string(&file).expect("server"),
        "new, longer"
    );
    // The same file, written over: no part file could be made beside it
    // (unless the tests run as root, whom the mode does not stop).
    let root = std::fs::metadata(&copy).expect("copy").uid() == 0;
    if !root {
        assert_eq!(std::fs::metadata(&file).expect("metadata").ino(), inode);
    }
}

#[tokio::test]
async fn flushing_uploads_a_save_that_is_still_settling() {
    let fx = fixture();
    let file = fx.server.join("quick.txt");
    std::fs::write(&file, "a").expect("file");
    let copy = fx
        .editing
        .open(Arc::clone(&fx.remote), remote_path(&file))
        .await
        .expect("open");
    std::fs::write(&copy, "saved just before quitting").expect("save");
    fx.editing.flush().await;
    assert_eq!(
        std::fs::read_to_string(&file).expect("server"),
        "saved just before quitting"
    );
    assert!(fx.editing.unsaved().is_empty());
}

#[tokio::test]
async fn a_kept_server_file_is_not_asked_about_again_until_the_copy_changes() {
    let fx = fixture();
    let file = fx.server.join("shared.txt");
    std::fs::write(&file, "mine").expect("file");
    let copy = fx
        .editing
        .open(Arc::clone(&fx.remote), remote_path(&file))
        .await
        .expect("open");
    std::fs::write(&file, "theirs, longer").expect("theirs");
    save(&copy, "mine, edited");
    wait_for(&fx.editing, |state| *state == EditState::Kept).await;
    assert_eq!(fx.answers.asked.load(Ordering::Relaxed), 1);
    // Quitting looks at it again without asking, and reports it.
    fx.editing.flush().await;
    assert_eq!(fx.answers.asked.load(Ordering::Relaxed), 1);
    assert_eq!(fx.editing.unsaved().len(), 1);
    // A new save asks again.
    save(&copy, "mine, edited again");
    let start = Instant::now();
    while fx.answers.asked.load(Ordering::Relaxed) < 2 {
        assert!(start.elapsed() < Duration::from_secs(10));
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}
