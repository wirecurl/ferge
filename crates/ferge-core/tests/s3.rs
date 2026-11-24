//! Integration tests against the S3 test server: MinIO over HTTPS (with
//! the fixtures, in region `eu-central-1`) and over plain HTTP (empty, in
//! the default region).
//!
//! Start it with `./testserver/up.sh`, then run
//! `cargo test -p ferge-core --test s3 -- --include-ignored`.

#![allow(clippy::unwrap_used, clippy::expect_used, reason = "test code")]

#[path = "common/edit_round.rs"]
mod edit_round;
#[path = "common/sync_round.rs"]
mod sync_round;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use bytes::Bytes;
use ferge_core::interaction::{
    Account, CertificatePrompt, HostKeyDecision, HostKeyPrompt, Interaction, KeyboardPrompt,
    PlaintextPrompt,
};
use ferge_core::remote::local::LocalRemote;
use ferge_core::remote::s3::{S3Options, S3Remote};
use ferge_core::tls::{Fingerprint, KnownCertificates, SystemTrust, TlsOptions};
use ferge_core::transfer::route::QueueOptions;
use ferge_core::transfer::{
    ConflictAction, FixedPolicy, TransferQueue, TransferRequest, TransferState,
};
use ferge_core::{
    CertificateError, EntryKind, EntryName, Error, Protocol, Remote, RemotePath, S3Target,
};
use futures::{StreamExt as _, TryStreamExt as _};
use secrecy::SecretString;

const MANY_COUNT: usize = 100_000;
const SECRET: &str = "ferge-secret";

fn port(variable: &str, default: u16) -> u16 {
    std::env::var(variable)
        .ok()
        .and_then(|port| port.parse().ok())
        .unwrap_or(default)
}

fn tls_port() -> u16 {
    port("FERGE_TEST_S3_PORT", 2900)
}

fn plain_port() -> u16 {
    port("FERGE_TEST_S3_PLAIN_PORT", 2901)
}

fn host() -> String {
    std::env::var("FERGE_TEST_HOST").unwrap_or_else(|_| "127.0.0.1".into())
}

fn state_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.testserver")
}

/// The test server's certificate, as `up.sh` saved it.
fn server_fingerprint() -> String {
    let pem = std::fs::read_to_string(state_dir().join("s3-cert.pem")).unwrap();
    let base64: String = pem
        .lines()
        .filter(|line| !line.starts_with("-----"))
        .collect();
    let der = <base64ct::Base64 as base64ct::Encoding>::decode_vec(&base64).unwrap();
    Fingerprint::of(&der).to_string()
}

/// Answers from a script and keeps what was asked.
#[derive(Debug)]
struct Scripted {
    certificate: HostKeyDecision,
    plaintext: HostKeyDecision,
    secrets: Mutex<Vec<&'static str>>,
    secret_retries: Mutex<Vec<bool>>,
    certificates: Mutex<Vec<CertificatePrompt>>,
    plaintext_asked: AtomicUsize,
}

impl Scripted {
    fn new(secrets: &[&'static str]) -> Arc<Self> {
        Arc::new(Self {
            certificate: HostKeyDecision::AcceptOnce,
            plaintext: HostKeyDecision::Reject,
            secrets: Mutex::new(secrets.to_vec()),
            secret_retries: Mutex::new(Vec::new()),
            certificates: Mutex::new(Vec::new()),
            plaintext_asked: AtomicUsize::new(0),
        })
    }
}

#[async_trait]
impl Interaction for Scripted {
    async fn confirm_host_key(&self, _prompt: HostKeyPrompt) -> HostKeyDecision {
        HostKeyDecision::Reject
    }
    async fn key_passphrase(&self, _key_file: &Path, _retry: bool) -> Option<SecretString> {
        None
    }
    async fn password(&self, account: &Account, retry: bool) -> Option<SecretString> {
        assert_eq!(account.protocol, Protocol::S3);
        assert_eq!(account.user, "ferge");
        self.secret_retries.lock().unwrap().push(retry);
        let mut queue = self.secrets.lock().unwrap();
        (!queue.is_empty()).then(|| SecretString::from(queue.remove(0)))
    }
    async fn keyboard_interactive(
        &self,
        _account: &Account,
        _name: &str,
        _instructions: &str,
        _prompts: &[KeyboardPrompt],
    ) -> Option<Vec<SecretString>> {
        None
    }
    async fn confirm_certificate(&self, prompt: CertificatePrompt) -> HostKeyDecision {
        self.certificates.lock().unwrap().push(prompt);
        self.certificate
    }
    async fn confirm_plaintext(&self, _prompt: PlaintextPrompt) -> HostKeyDecision {
        self.plaintext_asked.fetch_add(1, Ordering::SeqCst);
        self.plaintext
    }
}

fn options(https: bool, known: &Path) -> S3Options {
    let mut target = S3Target::new(&host()).unwrap();
    target.port = Some(if https { tls_port() } else { plain_port() });
    target.https = https;
    target.access_key = Some("ferge".into());
    let mut options = S3Options::new(&target);
    options.tls_options = TlsOptions {
        system: SystemTrust::Platform,
        known: Some(KnownCertificates::at(known)),
    };
    options
}

async fn connect(options: S3Options, interaction: &Arc<Scripted>) -> Result<S3Remote, Error> {
    S3Remote::connect(options, Arc::clone(interaction) as Arc<dyn Interaction>).await
}

/// A connection over HTTPS, the certificate accepted and the secret given.
async fn session() -> (S3Remote, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let options = S3Options {
        secret_key: Some(SecretString::from(SECRET)),
        ..options(true, &dir.path().join("known"))
    };
    let remote = connect(options, &Scripted::new(&[])).await.unwrap();
    (remote, dir)
}

fn path(text: &str) -> RemotePath {
    RemotePath::parse(text).unwrap()
}

fn name(text: &str) -> EntryName {
    EntryName::new(text).unwrap()
}

/// A folder of its own in the empty bucket, removed by `cleanup`.
async fn scratch(remote: &S3Remote, label: &str) -> RemotePath {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = path(&format!("/ferge-empty/s3-test-{label}-{stamp}"));
    remote.mkdir(&dir).await.unwrap();
    dir
}

async fn cleanup(remote: &dyn Remote, dir: &RemotePath) {
    let entries: Vec<_> = remote
        .list(dir)
        .try_collect::<Vec<_>>()
        .await
        .unwrap()
        .concat();
    for entry in entries {
        let child = dir.join(&entry.name);
        if entry.kind() == EntryKind::Directory {
            Box::pin(cleanup(remote, &child)).await;
        } else {
            remote.delete_file(&child).await.unwrap();
        }
    }
    match remote.delete_dir(dir).await {
        // A folder without its own marker is gone with its last file.
        Ok(()) | Err(Error::NotFound { .. }) => {}
        Err(error) => panic!("{error:?}"),
    }
}

async fn read_all(remote: &dyn Remote, file: &RemotePath, offset: u64) -> Vec<u8> {
    let chunks: Vec<Bytes> = remote
        .read_from(file, offset)
        .await
        .unwrap()
        .try_collect()
        .await
        .unwrap();
    chunks.concat()
}

async fn names(remote: &dyn Remote, dir: &RemotePath) -> Vec<(String, EntryKind)> {
    let mut names: Vec<_> = remote
        .list(dir)
        .try_collect::<Vec<_>>()
        .await
        .unwrap()
        .concat()
        .into_iter()
        .map(|entry| (entry.name.as_str().to_owned(), entry.kind()))
        .collect();
    names.sort();
    names
}

async fn write(remote: &dyn Remote, file: &RemotePath, data: &'static [u8]) -> Result<u64, Error> {
    remote
        .write(
            file,
            futures::stream::iter([Ok(Bytes::from_static(data))]).boxed(),
        )
        .await
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the S3 test server (./testserver/up.sh)"]
async fn asks_about_the_certificate_and_lists_buckets_and_folders() {
    let dir = tempfile::tempdir().unwrap();
    let known = dir.path().join("known");
    let interaction = Scripted::new(&[SECRET]);
    let remote = connect(options(true, &known), &interaction).await.unwrap();
    let prompts = interaction.certificates.lock().unwrap().clone();
    assert_eq!(prompts.len(), 1);
    assert_eq!(prompts[0].fingerprint, server_fingerprint());
    assert!(prompts[0].subject.contains("ferge-test"), "{prompts:?}");
    assert_eq!(*interaction.secret_retries.lock().unwrap(), [false]);
    assert_eq!(remote.home_dir().await.unwrap().as_str(), "/");
    assert!(remote.label().starts_with("ferge@127.0.0.1"));
    let capabilities = remote.capabilities();
    assert!(capabilities.atomic_writes && capabilities.resume_writes);
    assert!(!capabilities.permissions && !capabilities.set_modified);

    let buckets = names(&remote, &RemotePath::root()).await;
    for bucket in ["ferge", "ferge-empty"] {
        assert!(
            buckets.contains(&(bucket.to_owned(), EntryKind::Directory)),
            "{buckets:?}"
        );
    }
    assert_eq!(
        names(&remote, &path("/ferge")).await,
        [
            ("many".to_owned(), EntryKind::Directory),
            ("tree".to_owned(), EntryKind::Directory),
        ]
    );
    let tree = names(&remote, &path("/ferge/tree")).await;
    assert_eq!(
        tree,
        [
            (".hidden".to_owned(), EntryKind::File),
            ("empty".to_owned(), EntryKind::Directory),
            ("hello.txt".to_owned(), EntryKind::File),
            ("nested".to_owned(), EntryKind::Directory),
            ("with space.txt".to_owned(), EntryKind::File),
            ("Ünïcödé ✓.txt".to_owned(), EntryKind::File),
        ]
    );
    assert!(
        names(&remote, &path("/ferge/tree/empty")).await.is_empty(),
        "the folder's own marker is not listed"
    );
    assert_eq!(
        read_all(&remote, &path("/ferge/tree/Ünïcödé ✓.txt"), 0).await,
        b"Unicode name\n"
    );
    assert_eq!(
        read_all(&remote, &path("/ferge/tree/hello.txt"), 6).await,
        b"from the ferge test server.\n"
    );
    assert!(
        read_all(&remote, &path("/ferge/tree/hello.txt"), 34)
            .await
            .is_empty(),
        "at the end"
    );
    let bottom = remote
        .stat(&path("/ferge/tree/nested/deeper"))
        .await
        .unwrap();
    assert!(bottom.is_dir(), "a folder without a marker");
    assert!(remote.stat(&path("/ferge")).await.unwrap().is_dir());
    for missing in [
        "/ferge/tree/nothing",
        "/no-such-bucket",
        "/no-such-bucket/x",
    ] {
        let error = remote.stat(&path(missing)).await.unwrap_err();
        assert!(
            matches!(error, Error::NotFound { .. }),
            "{missing}: {error:?}"
        );
    }
    let error = remote
        .list(&path("/ferge/tree/hello.txt"))
        .try_collect::<Vec<_>>()
        .await
        .unwrap_err();
    assert!(matches!(error, Error::Remote { .. }), "{error:?}");

    // Remembering it: no question the next time, and the given secret is
    // tried first.
    let remember = Arc::new(Scripted {
        certificate: HostKeyDecision::AcceptAndRemember,
        ..Arc::into_inner(Scripted::new(&[SECRET])).unwrap()
    });
    connect(options(true, &known), &remember).await.unwrap();
    let again = Scripted::new(&[]);
    let again_options = S3Options {
        secret_key: Some(SecretString::from(SECRET)),
        ..options(true, &known)
    };
    connect(again_options, &again).await.unwrap();
    assert!(again.certificates.lock().unwrap().is_empty());
    assert!(again.secret_retries.lock().unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the S3 test server (./testserver/up.sh)"]
async fn streams_a_large_folder() {
    let (remote, _dir) = session().await;
    let started = Instant::now();
    let mut stream = remote.list(&path("/ferge/many"));
    let first = stream.next().await.unwrap().unwrap();
    let first_after = started.elapsed();
    assert!(!first.is_empty() && first.len() <= 1000, "{}", first.len());
    let mut total = first.len();
    let mut chunks = 1;
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.unwrap();
        assert!(chunk.iter().all(|entry| entry.kind() == EntryKind::File));
        total += chunk.len();
        chunks += 1;
    }
    let all_after = started.elapsed();
    assert_eq!(total, MANY_COUNT);
    assert!(chunks > 2, "{chunks}");
    assert!(
        first_after < all_after / 4,
        "first rows after {first_after:?}, all after {all_after:?}"
    );
    // A folder of 100,000 files is known as one from its first entry.
    let started = Instant::now();
    assert!(remote.stat(&path("/ferge/many")).await.unwrap().is_dir());
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "{:?}",
        started.elapsed()
    );

    // Listings show when an object was uploaded; the modification time
    // recorded with it shows for the file itself.
    let file = remote
        .stat(&path("/ferge/many/readme-000000.log"))
        .await
        .unwrap();
    assert_eq!(file.size, 4096, "sizes are capped on the test server");
    assert_eq!(
        file.modified,
        Some(UNIX_EPOCH + Duration::from_secs(1_603_457_629))
    );
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the S3 test server (./testserver/up.sh)"]
async fn a_declined_certificate_or_secret_fails_the_connection() {
    let dir = tempfile::tempdir().unwrap();
    let known = dir.path().join("known");
    let decline = Arc::new(Scripted {
        certificate: HostKeyDecision::Reject,
        ..Arc::into_inner(Scripted::new(&[SECRET])).unwrap()
    });
    let error = connect(options(true, &known), &decline).await.unwrap_err();
    assert!(
        matches!(error, Error::Certificate(CertificateError::Rejected { .. })),
        "{error:?}"
    );
    assert!(decline.secret_retries.lock().unwrap().is_empty());

    let wrong = Scripted::new(&["wrong", SECRET]);
    connect(options(true, &known), &wrong).await.unwrap();
    assert_eq!(*wrong.secret_retries.lock().unwrap(), [false, true]);

    let none = Scripted::new(&[]);
    let error = connect(options(true, &known), &none).await.unwrap_err();
    assert!(error.is_authentication(), "{error:?}");
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the S3 test server (./testserver/up.sh)"]
async fn asks_before_using_plain_http() {
    let dir = tempfile::tempdir().unwrap();
    let known = dir.path().join("known");
    let refuse = Scripted::new(&[SECRET]);
    let error = connect(options(false, &known), &refuse).await.unwrap_err();
    assert!(
        matches!(
            error,
            Error::Certificate(CertificateError::PlaintextRefused { .. })
        ),
        "{error:?}"
    );
    assert!(refuse.secret_retries.lock().unwrap().is_empty());

    let allow = Arc::new(Scripted {
        plaintext: HostKeyDecision::AcceptAndRemember,
        ..Arc::into_inner(Scripted::new(&[SECRET, SECRET])).unwrap()
    });
    let remote = connect(options(false, &known), &allow).await.unwrap();
    assert_eq!(
        names(&remote, &RemotePath::root()).await,
        [("ferge-empty".to_owned(), EntryKind::Directory)]
    );
    connect(options(false, &known), &allow).await.unwrap();
    assert_eq!(
        allow.plaintext_asked.load(Ordering::SeqCst),
        1,
        "remembered"
    );
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the S3 test server (./testserver/up.sh)"]
async fn reads_writes_and_changes_files() {
    let (remote, _dir) = session().await;
    let dir = scratch(&remote, "files").await;
    assert!(remote.stat(&dir).await.unwrap().is_dir());
    assert!(matches!(
        remote.mkdir(&dir).await,
        Err(Error::AlreadyExists { .. })
    ));
    let file = dir.join(&name("a b.txt"));
    assert_eq!(write(&remote, &file, b"hello").await.unwrap(), 5);
    assert!(
        matches!(
            write(&remote, &file, b"again").await,
            Err(Error::AlreadyExists { .. })
        ),
        "a new file never replaces one"
    );
    assert!(matches!(
        remote.open_writer(&file, 3).await.err(),
        Some(Error::Unsupported(_))
    ));
    let mut writer = remote.open_replacing_writer(&file).await.unwrap();
    writer.write(Bytes::from_static(b"replaced")).await.unwrap();
    assert_eq!(
        read_all(&remote, &file, 0).await,
        b"hello",
        "the old file stays until the new one is complete"
    );
    assert_eq!(writer.finish().await.unwrap(), 8);
    assert_eq!(read_all(&remote, &file, 0).await, b"replaced");
    let metadata = remote.stat(&file).await.unwrap();
    assert_eq!((metadata.kind, metadata.size), (EntryKind::File, 8));

    let other = dir.join(&name("other.txt"));
    write(&remote, &other, b"other").await.unwrap();
    assert!(matches!(
        remote.rename(&file, &other).await,
        Err(Error::AlreadyExists { .. })
    ));
    let renamed = dir.join(&name("renamed.txt"));
    remote.rename(&file, &renamed).await.unwrap();
    assert!(matches!(
        remote.stat(&file).await,
        Err(Error::NotFound { .. })
    ));
    remote.rename_replace(&renamed, &other).await.unwrap();
    assert_eq!(read_all(&remote, &other, 0).await, b"replaced");

    let sub = dir.join(&name("sub"));
    remote.mkdir(&sub).await.unwrap();
    write(&remote, &sub.join(&name("inside")), b"x")
        .await
        .unwrap();
    assert!(matches!(
        remote.delete_dir(&sub).await,
        Err(Error::Remote { .. })
    ));
    assert!(matches!(
        remote.rename(&sub, &dir.join(&name("moved"))).await,
        Err(Error::Unsupported(_))
    ));
    remote
        .delete_file(&sub.join(&name("inside")))
        .await
        .unwrap();
    remote.delete_dir(&sub).await.unwrap();
    assert!(matches!(
        remote.stat(&sub).await,
        Err(Error::NotFound { .. })
    ));
    assert!(matches!(
        remote.delete_dir(&sub).await,
        Err(Error::NotFound { .. })
    ));
    assert!(matches!(
        remote.chmod(&other, 0o644).await,
        Err(Error::Unsupported(_))
    ));
    assert_eq!(
        names(&remote, &dir).await,
        [("other.txt".to_owned(), EntryKind::File)]
    );
    cleanup(&remote, &dir).await;
}

/// A signed request to the HTTPS server, past ferge and OpenDAL:
/// `path_and_query` is percent-encoded already.
async fn raw(method: http::Method, path_and_query: &str, body: &'static [u8]) -> (u16, String) {
    use reqsign_aws_v4::{RequestSigner, StaticCredentialProvider};
    use reqsign_core::{Context, Signer};
    let url = format!("https://{}:{}{path_and_query}", host(), tls_port());
    let signer = Signer::new(
        Context::new(),
        StaticCredentialProvider::new("ferge", SECRET),
        RequestSigner::new("s3", "eu-central-1"),
    );
    let (mut parts, ()) = http::Request::builder()
        .method(method)
        .uri(&url)
        .body(())
        .unwrap()
        .into_parts();
    signer.sign(&mut parts, None).await.unwrap();
    let client = reqwest::Client::builder()
        .tls_danger_accept_invalid_certs(true)
        .build()
        .unwrap();
    let request = reqwest::Request::try_from(http::Request::from_parts(
        parts,
        reqwest::Body::from(Bytes::from_static(body)),
    ))
    .unwrap();
    let response = client.execute(request).await.unwrap();
    (response.status().as_u16(), response.text().await.unwrap())
}

/// The offsets a transfer went on from, as its trace says once it is
/// written (in the background).
async fn resumed_offsets(trace_file: &Path) -> Vec<u64> {
    let deadline = Instant::now() + Duration::from_secs(10);
    let trace = loop {
        let trace = std::fs::read_to_string(trace_file).unwrap_or_default();
        if trace.contains("\"file.done\"") || Instant::now() > deadline {
            break trace;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    trace
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter(|event| event["ev"] == "file.resume")
        .filter_map(|event| event["offset"].as_u64())
        .collect()
}

/// Whether an upload of `file` (in `ferge-empty`) is in progress.
async fn in_progress(file: &RemotePath) -> bool {
    let key = file.as_str().trim_start_matches("/ferge-empty/");
    let key = quick_xml::escape::escape(key).into_owned();
    uploads_in_progress("ferge-empty")
        .await
        .contains(&format!("<Key>{key}</Key>"))
}

/// The multipart uploads in progress in `bucket`, asked of the server.
async fn uploads_in_progress(bucket: &str) -> String {
    let (status, text) = raw(http::Method::GET, &format!("/{bucket}?uploads"), b"").await;
    assert_eq!(status, 200, "{text}");
    text
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the S3 test server (./testserver/up.sh)"]
async fn uploads_large_files_in_parts_and_leaves_nothing_when_dropped() {
    let (remote, _dir) = session().await;
    let dir = scratch(&remote, "parts").await;
    let big: Vec<u8> = (0..40_000_000_u32).map(|i| (i % 251) as u8).collect();
    let file = dir.join(&name("big.bin"));
    let mut writer = remote.open_writer(&file, 0).await.unwrap();
    let time = UNIX_EPOCH + Duration::new(1_600_000_000, 250_000_000);
    writer.keep_modified(time);
    for chunk in big.chunks(1 << 20) {
        writer.write(Bytes::copy_from_slice(chunk)).await.unwrap();
    }
    assert_eq!(writer.finish().await.unwrap(), big.len() as u64);
    let metadata = remote.stat(&file).await.unwrap();
    assert_eq!(metadata.size, big.len() as u64);
    assert_eq!(metadata.modified, Some(time), "kept as x-amz-meta-mtime");
    assert_eq!(read_all(&remote, &file, 0).await, big);
    assert_eq!(
        read_all(&remote, &file, 39_999_000).await,
        big[39_999_000..]
    );

    // Dropped in the middle: the upload is aborted, nothing appears.
    let dropped = dir.join(&name("dropped.bin"));
    let mut writer = remote.open_writer(&dropped, 0).await.unwrap();
    for chunk in big.chunks(1 << 20).take(36) {
        writer.write(Bytes::copy_from_slice(chunk)).await.unwrap();
    }
    drop(writer);
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let uploads = uploads_in_progress("ferge-empty").await;
        if !uploads.contains("dropped.bin") {
            break;
        }
        assert!(Instant::now() < deadline, "still in progress: {uploads}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(matches!(
        remote.stat(&dropped).await,
        Err(Error::NotFound { .. })
    ));
    cleanup(&remote, &dir).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the S3 test server (./testserver/up.sh)"]
async fn transfers_trees_up_and_down() {
    let (remote, _dir) = session().await;
    let s3: Arc<dyn Remote> = Arc::new(remote.clone());
    let local: Arc<dyn Remote> = Arc::new(LocalRemote::new());
    let from = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(from.path().join("project/sub")).unwrap();
    std::fs::write(from.path().join("project/a.txt"), b"alpha").unwrap();
    let big: Vec<u8> = (0..20_000_000_u32).map(|i| (i % 253) as u8).collect();
    std::fs::write(from.path().join("project/sub/big.bin"), &big).unwrap();
    let old = UNIX_EPOCH + Duration::from_mins(25_000_000);
    std::fs::File::options()
        .write(true)
        .open(from.path().join("project/a.txt"))
        .unwrap()
        .set_modified(old)
        .unwrap();
    let up = scratch(&remote, "up").await;

    let (queue, _events) = TransferQueue::new(4);
    let settle = |queue: TransferQueue, id| async move {
        loop {
            let snapshot = queue.snapshot().into_iter().find(|s| s.id == id).unwrap();
            if snapshot.state.is_settled() {
                return snapshot;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    let id = queue.enqueue(
        TransferRequest {
            source: Arc::clone(&local),
            items: vec![path(from.path().join("project").to_str().unwrap())],
            target: Arc::clone(&s3),
            target_dir: up.clone(),
        },
        Arc::new(FixedPolicy(ConflictAction::Skip)),
    );
    let done = settle(queue.clone(), id).await;
    assert_eq!(done.state, TransferState::Completed, "{:?}", done.errors);
    let project = up.join(&name("project"));
    assert_eq!(
        names(&remote, &project).await,
        [
            ("a.txt".to_owned(), EntryKind::File),
            ("sub".to_owned(), EntryKind::Directory)
        ],
        "no partial files"
    );
    let a = project.join(&name("a.txt"));
    assert_eq!(remote.stat(&a).await.unwrap().modified, Some(old));

    let back = tempfile::tempdir().unwrap();
    let id = queue.enqueue(
        TransferRequest {
            source: Arc::clone(&s3),
            items: vec![project.clone()],
            target: Arc::clone(&local),
            target_dir: path(back.path().to_str().unwrap()),
        },
        Arc::new(FixedPolicy(ConflictAction::Skip)),
    );
    let done = settle(queue.clone(), id).await;
    assert_eq!(done.state, TransferState::Completed, "{:?}", done.errors);
    assert_eq!(
        std::fs::read(back.path().join("project/sub/big.bin")).unwrap(),
        big
    );
    let a_back = back.path().join("project/a.txt");
    assert_eq!(std::fs::read(&a_back).unwrap(), b"alpha");
    assert_eq!(
        std::fs::metadata(&a_back).unwrap().modified().unwrap(),
        old,
        "the time recorded on S3 comes back"
    );
    cleanup(&remote, &up).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the S3 test server (./testserver/up.sh)"]
async fn names_with_any_characters_survive_every_operation() {
    let (remote, _dir) = session().await;
    let dir = scratch(&remote, "names").await;
    let tricky = [
        "100% ?#&+=;~,.txt",
        "Ünïcödé ✓ €",
        "-leading dash",
        "back\\slash",
        "spaces inside a name",
        "a%2Fb",
        "[brackets]{braces}(parens)",
        "quote's \"double\"",
        "*glob?",
        "..dots..",
    ];
    for text in tricky {
        let file = dir.join(&name(text));
        let content = Bytes::copy_from_slice(text.as_bytes());
        let mut writer = remote.open_writer(&file, 0).await.unwrap();
        writer.write(content.clone()).await.unwrap();
        writer.finish().await.unwrap();
        assert_eq!(read_all(&remote, &file, 0).await, content, "{text:?}");
        let moved = dir.join(&name(&format!("{text} moved")));
        remote.rename(&file, &moved).await.unwrap();
        assert_eq!(read_all(&remote, &moved, 0).await, content, "{text:?}");
        remote.rename(&moved, &file).await.unwrap();
    }
    let sub = dir.join(&name("folder ?#% ü"));
    remote.mkdir(&sub).await.unwrap();
    write(&remote, &sub.join(&name("inside")), b"x")
        .await
        .unwrap();
    let mut expected: Vec<_> = tricky
        .iter()
        .map(|text| ((*text).to_owned(), EntryKind::File))
        .chain([("folder ?#% ü".to_owned(), EntryKind::Directory)])
        .collect();
    expected.sort();
    assert_eq!(names(&remote, &dir).await, expected);
    assert_eq!(
        names(&remote, &sub).await,
        [("inside".to_owned(), EntryKind::File)]
    );
    cleanup(&remote, &dir).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the S3 test server (./testserver/up.sh)"]
async fn empty_files_shadowed_names_and_renaming_onto_itself() {
    let (remote, _dir) = session().await;
    let dir = scratch(&remote, "edges").await;

    // A new, empty file (what "New file" makes).
    let empty = dir.join(&name("empty"));
    assert_eq!(
        remote
            .open_writer(&empty, 0)
            .await
            .unwrap()
            .finish()
            .await
            .unwrap(),
        0
    );
    assert_eq!(remote.stat(&empty).await.unwrap().size, 0);
    assert_eq!(read_all(&remote, &empty, 0).await, b"");

    // A file and a folder of the same name are listed once. (MinIO keeps
    // only the file; the unit tests cover services that keep both.)
    let shadowed = dir.join(&name("dup"));
    write(&remote, &shadowed, b"marker").await.unwrap();
    let _ = write(&remote, &shadowed.join(&name("inner")), b"x").await;
    let listed = names(&remote, &dir).await;
    let mut unique: Vec<_> = listed.iter().map(|(name, _)| name.clone()).collect();
    unique.dedup();
    assert_eq!(unique, ["dup", "empty"], "{listed:?}");

    // An object whose name ends in a space is listed as such, and never
    // taken for the one without the space: ferge refuses to touch it.
    let plain = dir.join(&name("trailing"));
    let spaced = dir.join(&name("trailing "));
    write(&remote, &plain, b"plain").await.unwrap();
    let spaced_key = format!("{}%20", plain.as_str().replace(' ', "%20"));
    assert_eq!(raw(http::Method::PUT, &spaced_key, b"spaced").await.0, 200);
    let listed = names(&remote, &dir).await;
    assert!(
        listed.contains(&("trailing ".to_owned(), EntryKind::File)),
        "{listed:?}"
    );
    assert!(
        listed.contains(&("trailing".to_owned(), EntryKind::File)),
        "{listed:?}"
    );
    assert!(matches!(
        remote.read_from(&spaced, 0).await,
        Err(Error::Remote { .. })
    ));
    assert!(matches!(
        remote.stat(&spaced).await,
        Err(Error::Remote { .. })
    ));
    assert!(write(&remote, &spaced, b"over").await.is_err());
    assert!(remote.open_replacing_writer(&spaced).await.is_err());
    assert!(remote.delete_file(&spaced).await.is_err());
    assert!(remote.rename(&plain, &spaced).await.is_err());
    assert_eq!(read_all(&remote, &plain, 0).await, b"plain", "untouched");
    assert_eq!(raw(http::Method::DELETE, &spaced_key, b"").await.0, 204);
    remote.delete_file(&plain).await.unwrap();

    // Renaming onto itself loses nothing.
    remote.rename_replace(&empty, &empty).await.unwrap();
    remote.rename(&empty, &empty).await.unwrap();
    assert_eq!(remote.stat(&empty).await.unwrap().size, 0);

    // Reading beyond the end is an error, not data.
    assert!(remote.read_from(&shadowed, 100).await.is_err());

    remote.delete_file(&shadowed).await.unwrap();
    let _ = remote.delete_file(&shadowed.join(&name("inner"))).await;
    cleanup(&remote, &dir).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the S3 test server (./testserver/up.sh)"]
async fn a_wrong_region_in_the_address_is_corrected() {
    let dir = tempfile::tempdir().unwrap();
    let options = S3Options {
        secret_key: Some(SecretString::from(SECRET)),
        region: Some("us-east-1".into()),
        ..options(true, &dir.path().join("known"))
    };
    let remote = connect(options, &Scripted::new(&[])).await.unwrap();
    assert_eq!(
        read_all(&remote, &path("/ferge/tree/hello.txt"), 0)
            .await
            .len(),
        34
    );
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the S3 test server (./testserver/up.sh)"]
async fn a_paused_upload_goes_on_where_it_stopped_and_a_cancelled_one_leaves_nothing() {
    let (remote, _dir) = session().await;
    let s3: Arc<dyn Remote> = Arc::new(remote.clone());
    let local: Arc<dyn Remote> = Arc::new(LocalRemote::new());
    let from = tempfile::tempdir().unwrap();
    let big: Vec<u8> = (0..120_000_000_u32)
        .map(|i| i.wrapping_mul(2_654_435_761).to_le_bytes()[1])
        .collect();
    std::fs::write(from.path().join("paused.bin"), &big).unwrap();
    std::fs::write(from.path().join("cancelled.bin"), &big[..60_000_000]).unwrap();
    let up = scratch(&remote, "pause").await;
    let traces = tempfile::tempdir().unwrap();
    let mut options = QueueOptions::new(4);
    options.trace_dir = Some(traces.path().to_owned());
    let (queue, _events) = TransferQueue::with_options(options);
    let snapshot = |queue: &TransferQueue, id| {
        queue
            .snapshot()
            .into_iter()
            .find(|snapshot| snapshot.id == id)
            .unwrap()
    };
    let start = |name: &str| {
        queue.enqueue(
            TransferRequest {
                source: Arc::clone(&local),
                items: vec![path(from.path().join(name).to_str().unwrap())],
                target: Arc::clone(&s3),
                target_dir: up.clone(),
            },
            Arc::new(FixedPolicy(ConflictAction::Skip)),
        )
    };
    let pause_after = |id, bytes: u64| {
        let queue = queue.clone();
        async move {
            let deadline = Instant::now() + Duration::from_secs(30);
            while snapshot(&queue, id).bytes_done < bytes {
                assert!(Instant::now() < deadline, "{:?}", snapshot(&queue, id));
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
            queue.pause(id);
            let deadline = Instant::now() + Duration::from_secs(10);
            while snapshot(&queue, id).state != TransferState::Paused {
                assert!(Instant::now() < deadline);
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }
    };

    // Paused: the parts stay on the server, the file is not there yet.
    let id = start("paused.bin");
    // Late enough for parts to be confirmed (four go up at a time).
    pause_after(id, 90_000_000).await;
    let file = up.join(&name("paused.bin"));
    assert!(matches!(
        remote.stat(&file).await,
        Err(Error::NotFound { .. })
    ));
    assert!(in_progress(&file).await);
    // Resumed: it goes on from the parts on the server, and ends whole.
    queue.resume(id);
    let deadline = Instant::now() + Duration::from_secs(60);
    while !snapshot(&queue, id).state.is_settled() {
        assert!(Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let done = snapshot(&queue, id);
    assert_eq!(done.state, TransferState::Completed, "{:?}", done.errors);
    assert_eq!(read_all(&remote, &file, 0).await, big);
    let resumed = resumed_offsets(&done.trace.unwrap()).await;
    assert!(
        resumed.len() == 1 && resumed[0] >= 16 << 20,
        "went on from {resumed:?}"
    );

    // Cancelled while paused: the parts go.
    let id = start("cancelled.bin");
    pause_after(id, 30_000_000).await;
    let cancelled = up.join(&name("cancelled.bin"));
    assert!(in_progress(&cancelled).await);
    queue.cancel(id);
    let deadline = Instant::now() + Duration::from_secs(10);
    while in_progress(&cancelled).await || in_progress(&file).await {
        assert!(Instant::now() < deadline, "still in progress");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(matches!(
        remote.stat(&cancelled).await,
        Err(Error::NotFound { .. })
    ));
    cleanup(&remote, &up).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the S3 test server (./testserver/up.sh)"]
async fn an_upload_goes_on_over_a_new_connection() {
    let (remote, _dir) = session().await;
    let dir = scratch(&remote, "again").await;
    let file = dir.join(&name("again.bin"));
    let big: Vec<u8> = (0..150_000_000_u32)
        .map(|i| i.wrapping_mul(2_246_822_519).to_le_bytes()[2])
        .collect();
    let mut writer = remote.open_writer(&file, 0).await.unwrap();
    writer.keep_unfinished();
    let mut sent = 0;
    while writer.confirmed() < 32 << 20 {
        writer
            .write(Bytes::copy_from_slice(&big[sent..sent + (1 << 20)]))
            .await
            .unwrap();
        sent += 1 << 20;
    }
    let confirmed = writer.confirmed();
    drop(writer);
    drop(remote);

    // As after a lost connection or a restart.
    let (again, _dir) = session().await;
    assert!(
        matches!(
            again.resume_writer(&file, confirmed + 1, false).await.err(),
            Some(Error::Unsupported(_))
        ),
        "only where the parts end"
    );
    let mut writer = again.resume_writer(&file, confirmed, false).await.unwrap();
    let offset = usize::try_from(confirmed).unwrap();
    for chunk in big[offset..].chunks(1 << 20) {
        writer.write(Bytes::copy_from_slice(chunk)).await.unwrap();
    }
    assert_eq!(writer.finish().await.unwrap(), big.len() as u64);
    assert_eq!(read_all(&again, &file, 0).await, big);
    assert!(!in_progress(&file).await);
    cleanup(&again, &dir).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the S3 test server (./testserver/up.sh)"]
async fn renaming_a_file_copied_in_parts_keeps_its_time() {
    let dir = tempfile::tempdir().unwrap();
    let options = S3Options {
        secret_key: Some(SecretString::from(SECRET)),
        // So that 20 MB take the way of files beyond 5 GiB.
        copy_limit: 8 << 20,
        ..options(true, &dir.path().join("known"))
    };
    let remote = connect(options, &Scripted::new(&[])).await.unwrap();
    let folder = scratch(&remote, "large-rename").await;
    let from = folder.join(&name("from.bin"));
    let to = folder.join(&name("to.bin"));
    let data: Vec<u8> = (0..20_000_000_u32).map(|i| i.to_le_bytes()[0]).collect();
    let time = UNIX_EPOCH + Duration::new(1_500_000_000, 0);
    let mut writer = remote.open_writer(&from, 0).await.unwrap();
    writer.keep_modified(time);
    writer.write(Bytes::from(data.clone())).await.unwrap();
    writer.finish().await.unwrap();
    let blocker = folder.join(&name("blocker.bin"));
    write(&remote, &blocker, b"x").await.unwrap();
    assert!(matches!(
        remote.rename(&from, &blocker).await,
        Err(Error::AlreadyExists { .. })
    ));
    remote.rename(&from, &to).await.unwrap();
    assert!(matches!(
        remote.stat(&from).await,
        Err(Error::NotFound { .. })
    ));
    assert_eq!(remote.stat(&to).await.unwrap().modified, Some(time));
    assert_eq!(read_all(&remote, &to, 0).await, data);
    assert!(!in_progress(&to).await);
    cleanup(&remote, &folder).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the S3 test server (./testserver/up.sh)"]
async fn a_new_file_never_hides_or_replaces_anything() {
    let (remote, _dir) = session().await;
    let dir = scratch(&remote, "never").await;

    // A file of a folder's name would hide the folder.
    let folder = dir.join(&name("x"));
    write(&remote, &folder.join(&name("inner")), b"inner")
        .await
        .unwrap();
    assert!(matches!(
        write(&remote, &folder, b"file").await,
        Err(Error::AlreadyExists { .. })
    ));
    assert!(remote.open_replacing_writer(&folder).await.is_err());
    assert_eq!(
        names(&remote, &folder).await,
        [("inner".to_owned(), EntryKind::File)]
    );

    // The target appears while a large upload is under way: the upload
    // fails at the end, and leaves no parts behind.
    let target = dir.join(&name("raced.bin"));
    let mut writer = remote.open_writer(&target, 0).await.unwrap();
    let chunk = Bytes::from(vec![5; 1 << 20]);
    for _ in 0..20 {
        writer.write(chunk.clone()).await.unwrap();
    }
    write(&remote, &target, b"first").await.unwrap();
    assert!(matches!(
        writer.finish().await,
        Err(Error::AlreadyExists { .. })
    ));
    assert_eq!(read_all(&remote, &target, 0).await, b"first");
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let uploads = uploads_in_progress("ferge-empty").await;
        if !uploads.contains("raced.bin") {
            break;
        }
        assert!(Instant::now() < deadline, "still in progress: {uploads}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    cleanup(&remote, &dir).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the S3 test server (./testserver/up.sh)"]
async fn a_file_replaced_while_it_is_renamed_is_never_mixed_or_lost() {
    let dir = tempfile::tempdir().unwrap();
    let options = S3Options {
        secret_key: Some(SecretString::from(SECRET)),
        // Copied in parts of 5 MiB, so that the copy takes a while.
        copy_limit: 5 << 20,
        parallel_parts: 1,
        ..options(true, &dir.path().join("known"))
    };
    let remote = connect(options, &Scripted::new(&[])).await.unwrap();
    let folder = scratch(&remote, "replaced").await;
    let from = folder.join(&name("from.bin"));
    let to = folder.join(&name("to.bin"));
    let old: Bytes = vec![1_u8; 60 << 20].into();
    let new: Bytes = vec![2_u8; 60 << 20].into();
    for attempt in 0..5 {
        let mut writer = remote.open_replacing_writer(&from).await.unwrap();
        writer.write(old.clone()).await.unwrap();
        writer.finish().await.unwrap();
        let renaming = {
            let (remote, from, to) = (remote.clone(), from.clone(), to.clone());
            tokio::spawn(async move { remote.rename(&from, &to).await })
        };
        tokio::time::sleep(Duration::from_millis(5 * attempt)).await;
        let mut writer = remote.open_replacing_writer(&from).await.unwrap();
        writer.write(new.clone()).await.unwrap();
        writer.finish().await.unwrap();
        let renamed = renaming.await.unwrap();
        // Never mixed: the new name has the old version whole, or nothing.
        let source = remote.read_from(&from, 0).await;
        match renamed {
            Ok(()) => {
                assert_eq!(read_all(&remote, &to, 0).await, old);
                // The replacement came after the rename, or (on servers that
                // ignore If-Match on deletes, as MinIO) within the one
                // request between the last check and the delete.
                if source.is_ok() {
                    assert_eq!(read_all(&remote, &from, 0).await, new);
                }
            }
            Err(error) => {
                assert!(source.is_ok(), "{error:?}: the replaced file is gone");
                assert_eq!(read_all(&remote, &from, 0).await, new, "{error:?}");
                if remote.stat(&to).await.is_ok() {
                    assert_eq!(read_all(&remote, &to, 0).await, old, "mixed");
                }
            }
        }
        let _ = remote.delete_file(&to).await;
        assert!(!in_progress(&to).await);
    }
    cleanup(&remote, &folder).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the S3 test server (./testserver/up.sh)"]
async fn renames_a_folder_by_moving_its_files() {
    let (remote, _dir) = session().await;
    assert!(!remote.capabilities().rename_folders);
    let dir = scratch(&remote, "move").await;
    let old = dir.join(&name("old"));
    let time = UNIX_EPOCH + Duration::from_mins(25_000_000);
    for file in ["a.txt", "sub/b.txt", "sub/deeper/c.txt"] {
        let path = file
            .split('/')
            .fold(old.clone(), |path, part| path.join(&name(part)));
        let mut writer = remote.open_writer(&path, 0).await.unwrap();
        writer.keep_modified(time);
        writer
            .write(Bytes::copy_from_slice(file.as_bytes()))
            .await
            .unwrap();
        writer.finish().await.unwrap();
    }
    remote.mkdir(&old.join(&name("empty"))).await.unwrap();
    assert!(matches!(
        remote.rename(&old, &dir.join(&name("new"))).await,
        Err(Error::Unsupported(_))
    ));

    let (queue, _events) = TransferQueue::new(4);
    let s3: Arc<dyn Remote> = Arc::new(remote.clone());
    assert!(matches!(
        queue.enqueue_move(
            Arc::clone(&s3),
            path("/ferge-empty"),
            name("renamed"),
            Arc::new(FixedPolicy(ConflictAction::Skip)),
        ),
        Err(Error::Unsupported(_))
    ));
    let id = queue
        .enqueue_move(
            s3,
            old.clone(),
            name("new"),
            Arc::new(FixedPolicy(ConflictAction::Skip)),
        )
        .unwrap();
    let done = loop {
        let snapshot = queue.snapshot().into_iter().find(|s| s.id == id).unwrap();
        if snapshot.state.is_settled() {
            break snapshot;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    assert_eq!(done.state, TransferState::Completed, "{:?}", done.errors);
    assert_eq!(done.files_done, 3);
    let new = dir.join(&name("new"));
    assert_eq!(
        names(&remote, &new).await,
        [
            ("a.txt".to_owned(), EntryKind::File),
            ("empty".to_owned(), EntryKind::Directory),
            ("sub".to_owned(), EntryKind::Directory),
        ]
    );
    let deeper = new
        .join(&name("sub"))
        .join(&name("deeper"))
        .join(&name("c.txt"));
    assert_eq!(read_all(&remote, &deeper, 0).await, b"sub/deeper/c.txt");
    assert_eq!(
        remote.stat(&deeper).await.unwrap().modified,
        Some(time),
        "kept"
    );
    assert!(matches!(
        remote.stat(&old).await,
        Err(Error::NotFound { .. })
    ));
    assert_eq!(
        names(&remote, &dir).await,
        [("new".to_owned(), EntryKind::Directory)],
        "nothing left of the old folder"
    );
    cleanup(&remote, &dir).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the S3 test server (./testserver/up.sh)"]
async fn makes_and_deletes_buckets() {
    let (remote, _dir) = session().await;
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let bucket = RemotePath::root().join(&name(&format!("ferge-made-{stamp}")));
    remote.mkdir(&bucket).await.unwrap();
    assert!(
        names(&remote, &RemotePath::root())
            .await
            .contains(&(bucket.file_name().unwrap().to_owned(), EntryKind::Directory))
    );
    assert!(matches!(
        remote.mkdir(&bucket).await,
        Err(Error::AlreadyExists { .. })
    ));
    assert!(matches!(
        remote.mkdir(&path("/ferge-empty")).await,
        Err(Error::AlreadyExists { .. })
    ));
    let invalid = remote.mkdir(&path("/Not_A_Bucket")).await.unwrap_err();
    assert!(invalid.to_string().contains("lower-case"), "{invalid}");

    // It holds files like any folder, and goes only once empty.
    let file = bucket.join(&name("a.txt"));
    write(&remote, &file, b"a").await.unwrap();
    assert_eq!(read_all(&remote, &file, 0).await, b"a");
    let full = remote.delete_dir(&bucket).await.unwrap_err();
    assert!(full.to_string().contains("not empty"), "{full}");
    remote.delete_file(&file).await.unwrap();
    remote.delete_dir(&bucket).await.unwrap();
    assert!(matches!(
        remote.delete_dir(&bucket).await,
        Err(Error::NotFound { .. })
    ));
    assert!(
        !names(&remote, &RemotePath::root())
            .await
            .iter()
            .any(|(listed, _)| listed == bucket.file_name().unwrap())
    );
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the S3 test server (./testserver/up.sh)"]
async fn edit_round_trip() {
    let (remote, _dir) = session().await;
    let dir = scratch(&remote, "edit").await;
    edit_round::round_trip(Arc::new(remote.clone()), &dir).await;
    cleanup(&remote, &dir).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the S3 test server (./testserver/up.sh)"]
async fn sync_round_trip() {
    let (remote, _dir) = session().await;
    let dir = scratch(&remote, "sync").await;
    sync_round::round_trip(Arc::new(remote.clone()), &dir).await;
    cleanup(&remote, &dir).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the S3 test server (./testserver/up.sh)"]
async fn a_sync_down_from_s3_settles() {
    let (remote, _dir) = session().await;
    let dir = scratch(&remote, "down").await;
    let file = dir.join(&name("kept.txt"));
    let mut writer = remote.open_writer(&file, 0).await.unwrap();
    writer.keep_modified(UNIX_EPOCH + Duration::from_mins(26_000_000));
    writer.write(Bytes::from_static(b"kept")).await.unwrap();
    writer.finish().await.unwrap();
    let target = tempfile::tempdir().unwrap();
    let s3: Arc<dyn Remote> = Arc::new(remote.clone());
    let local: Arc<dyn Remote> = Arc::new(LocalRemote::new());
    let options = ferge_core::sync::SyncOptions {
        mode: ferge_core::sync::SyncMode::Mirror,
        ignore: ferge_core::sync::IgnoreRules::parse(""),
    };
    let target_dir = path(target.path().to_str().unwrap());
    let compare = || {
        ferge_core::sync::compare(
            Arc::clone(&s3),
            &dir,
            Arc::clone(&local),
            &target_dir,
            &options,
        )
    };
    let first = compare().await.unwrap();
    let (queue, _events) = TransferQueue::new(4);
    let id = queue
        .enqueue_sync(
            Arc::clone(&s3),
            Arc::clone(&local),
            &first,
            Arc::new(FixedPolicy(ConflictAction::Skip)),
        )
        .unwrap();
    loop {
        let snapshot = queue.snapshot().into_iter().find(|s| s.id == id).unwrap();
        if snapshot.state.is_settled() {
            assert_eq!(
                snapshot.state,
                TransferState::Completed,
                "{:?}",
                snapshot.errors
            );
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        compare().await.unwrap().is_empty(),
        "the second comparison finds nothing"
    );
    cleanup(&remote, &dir).await;
}
