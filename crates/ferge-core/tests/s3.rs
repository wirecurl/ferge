//! Integration tests against the S3 test server: MinIO over HTTPS (with
//! the fixtures, in region `eu-central-1`) and over plain HTTP (empty, in
//! the default region).
//!
//! Start it with `./testserver/up.sh`, then run
//! `cargo test -p ferge-core --test s3 -- --include-ignored`.

#![allow(clippy::unwrap_used, clippy::expect_used, reason = "test code")]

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
    assert!(capabilities.atomic_writes && !capabilities.resume_writes);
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

/// The multipart uploads in progress in `bucket`, asked of the server.
async fn uploads_in_progress(bucket: &str) -> String {
    use reqsign_aws_v4::{RequestSigner, StaticCredentialProvider};
    use reqsign_core::{Context, Signer};
    let url = format!("https://{}:{}/{bucket}?uploads", host(), tls_port());
    let signer = Signer::new(
        Context::new(),
        StaticCredentialProvider::new("ferge", SECRET),
        RequestSigner::new("s3", "eu-central-1"),
    );
    let (mut parts, ()) = http::Request::get(&url).body(()).unwrap().into_parts();
    signer.sign(&mut parts, None).await.unwrap();
    let client = reqwest::Client::builder()
        .tls_danger_accept_invalid_certs(true)
        .build()
        .unwrap();
    let request = reqwest::Request::try_from(http::Request::from_parts(
        parts,
        reqwest::Body::from(Bytes::new()),
    ))
    .unwrap();
    let response = client.execute(request).await.unwrap();
    assert!(response.status().is_success());
    response.text().await.unwrap()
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
