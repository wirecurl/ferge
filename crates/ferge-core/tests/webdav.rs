//! Integration tests against the WebDAV test server: Apache with `mod_dav`,
//! over HTTPS with a Basic login and over plain HTTP with a Digest login.
//!
//! Start it with `./testserver/up.sh`, then run
//! `cargo test -p ferge-core --test webdav -- --include-ignored`.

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
use ferge_core::remote::webdav::{WebDavOptions, WebDavRemote};
use ferge_core::tls::{Fingerprint, KnownCertificates, SystemTrust, TlsOptions};
use ferge_core::transfer::{
    ConflictAction, FixedPolicy, TransferQueue, TransferRequest, TransferState,
};
use ferge_core::{CertificateError, EntryKind, EntryName, Error, Remote, RemotePath, WebDavTarget};
use futures::{StreamExt as _, TryStreamExt as _};
use secrecy::SecretString;

const MANY_COUNT: usize = 100_000;

fn port(variable: &str, default: u16) -> u16 {
    std::env::var(variable)
        .ok()
        .and_then(|port| port.parse().ok())
        .unwrap_or(default)
}

fn state_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.testserver")
}

/// The test server's certificate, as `up.sh` saved it.
fn server_fingerprint() -> String {
    let pem = std::fs::read_to_string(state_dir().join("dav-cert.pem")).unwrap();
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
    passwords: Mutex<Vec<&'static str>>,
    password_retries: Mutex<Vec<bool>>,
    certificates: Mutex<Vec<CertificatePrompt>>,
    plaintext_asked: AtomicUsize,
}

impl Scripted {
    fn new(passwords: &[&'static str]) -> Arc<Self> {
        Arc::new(Self {
            certificate: HostKeyDecision::AcceptOnce,
            plaintext: HostKeyDecision::Reject,
            passwords: Mutex::new(passwords.to_vec()),
            password_retries: Mutex::new(Vec::new()),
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
        assert_eq!(account.user, "ferge");
        self.password_retries.lock().unwrap().push(retry);
        let mut queue = self.passwords.lock().unwrap();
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

/// Options for the HTTPS server (Basic login), or with `plain` the HTTP
/// one (Digest login).
fn options(plain: bool, known: &Path) -> WebDavOptions {
    let host = std::env::var("FERGE_TEST_HOST").unwrap_or_else(|_| "127.0.0.1".into());
    let mut target = WebDavTarget::new(&host).unwrap();
    target.https = !plain;
    target.port = Some(if plain {
        port("FERGE_TEST_DAV_PLAIN_PORT", 2480)
    } else {
        port("FERGE_TEST_DAV_PORT", 2443)
    });
    target.user = Some("ferge".into());
    let mut options = WebDavOptions::new(&target);
    options.tls_options = TlsOptions {
        system: SystemTrust::Platform,
        known: Some(KnownCertificates::at(known)),
    };
    options
}

async fn connect(
    options: WebDavOptions,
    interaction: &Arc<Scripted>,
) -> Result<WebDavRemote, Error> {
    WebDavRemote::connect(options, Arc::clone(interaction) as Arc<dyn Interaction>).await
}

/// A logged-in connection over HTTPS, or with `plain` over HTTP.
async fn session(plain: bool) -> (WebDavRemote, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let interaction = Arc::new(Scripted {
        plaintext: HostKeyDecision::AcceptOnce,
        ..Arc::into_inner(Scripted::new(&["ferge"])).unwrap()
    });
    let remote = connect(options(plain, &dir.path().join("known")), &interaction)
        .await
        .unwrap();
    (remote, dir)
}

fn path(text: &str) -> RemotePath {
    RemotePath::parse(text).unwrap()
}

fn name(text: &str) -> EntryName {
    EntryName::new(text).unwrap()
}

/// A folder of its own in the server's root, removed by `cleanup`.
async fn scratch(remote: &WebDavRemote, label: &str) -> RemotePath {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = path(&format!("/dav-test-{label}-{stamp}"));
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
    remote.delete_dir(dir).await.unwrap();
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

async fn write(remote: &dyn Remote, file: &RemotePath, data: &[u8]) -> Result<u64, Error> {
    remote
        .write(
            file,
            futures::stream::iter([Ok(Bytes::copy_from_slice(data))]).boxed(),
        )
        .await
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

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the WebDAV test server (./testserver/up.sh)"]
async fn asks_about_the_certificate_and_logs_in() {
    let dir = tempfile::tempdir().unwrap();
    let known = dir.path().join("known");
    let interaction = Scripted::new(&["ferge"]);
    let remote = connect(options(false, &known), &interaction).await.unwrap();
    let prompts = interaction.certificates.lock().unwrap().clone();
    assert_eq!(prompts.len(), 1);
    assert_eq!(prompts[0].fingerprint, server_fingerprint());
    assert_eq!(*interaction.password_retries.lock().unwrap(), [false]);
    assert_eq!(remote.home_dir().await.unwrap().as_str(), "/");
    assert_eq!(remote.label(), "ferge@127.0.0.1");
    assert_eq!(remote.account().unwrap().user, "ferge");

    // Apache leaves out links it does not follow.
    assert_eq!(
        names(&remote, &path("/tree")).await,
        [
            (".hidden".to_owned(), EntryKind::File),
            ("empty".to_owned(), EntryKind::Directory),
            ("hello.txt".to_owned(), EntryKind::File),
            ("nested".to_owned(), EntryKind::Directory),
            ("with space.txt".to_owned(), EntryKind::File),
            ("Ünïcödé ✓.txt".to_owned(), EntryKind::File),
        ]
    );
    let unicode = remote.stat(&path("/tree/Ünïcödé ✓.txt")).await.unwrap();
    assert_eq!((unicode.kind, unicode.size), (EntryKind::File, 13));
    assert!(unicode.modified.is_some());
    assert_eq!(
        read_all(&remote, &path("/tree/Ünïcödé ✓.txt"), 0)
            .await
            .len(),
        13
    );

    // A start folder in the address.
    let start = WebDavOptions {
        start: Some(path("/tree/nested")),
        password: Some(SecretString::from("ferge")),
        ..options(false, &known)
    };
    let nested = connect(start, &interaction).await.unwrap();
    assert_eq!(nested.home_dir().await.unwrap().as_str(), "/tree/nested");
    let file = WebDavOptions {
        start: Some(path("/tree/hello.txt")),
        password: Some(SecretString::from("ferge")),
        ..options(false, &known)
    };
    assert!(connect(file, &interaction).await.is_err(), "no folder");

    // Remembering it: no question the next time; a given password is tried
    // first.
    let remember = Arc::new(Scripted {
        certificate: HostKeyDecision::AcceptAndRemember,
        ..Arc::into_inner(Scripted::new(&["ferge"])).unwrap()
    });
    connect(options(false, &known), &remember).await.unwrap();
    let again = Scripted::new(&[]);
    let given = WebDavOptions {
        password: Some(SecretString::from("ferge")),
        ..options(false, &known)
    };
    connect(given, &again).await.unwrap();
    assert!(again.certificates.lock().unwrap().is_empty());
    assert!(again.password_retries.lock().unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the WebDAV test server (./testserver/up.sh)"]
async fn streams_a_large_folder() {
    let (remote, _dir) = session(false).await;
    let started = Instant::now();
    let mut stream = remote.list(&path("/many"));
    let first = stream.next().await.unwrap().unwrap();
    let first_after = started.elapsed();
    assert!(!first.is_empty() && first.len() <= 256, "{}", first.len());
    let mut total = first.len();
    let mut chunks = 1;
    while let Some(chunk) = stream.next().await {
        total += chunk.unwrap().len();
        chunks += 1;
    }
    let all_after = started.elapsed();
    assert_eq!(total, MANY_COUNT);
    assert!(chunks > 2, "{chunks}");
    assert!(
        first_after < all_after / 2,
        "first rows after {first_after:?}, all after {all_after:?}"
    );
    // A listing dropped half-way leaves the connection usable.
    let mut stream = remote.list(&path("/many"));
    stream.next().await.unwrap().unwrap();
    drop(stream);
    assert_eq!(
        read_all(&remote, &path("/tree/hello.txt"), 0).await.len(),
        34
    );
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the WebDAV test server (./testserver/up.sh)"]
async fn a_declined_certificate_or_password_fails_the_connection() {
    let dir = tempfile::tempdir().unwrap();
    let known = dir.path().join("known");
    let decline = Arc::new(Scripted {
        certificate: HostKeyDecision::Reject,
        ..Arc::into_inner(Scripted::new(&["ferge"])).unwrap()
    });
    let error = connect(options(false, &known), &decline).await.unwrap_err();
    assert!(
        matches!(error, Error::Certificate(CertificateError::Rejected { .. })),
        "{error:?}"
    );
    assert!(
        decline.password_retries.lock().unwrap().is_empty(),
        "no password sent"
    );

    let wrong = Scripted::new(&["wrong", "ferge"]);
    connect(options(false, &known), &wrong).await.unwrap();
    assert_eq!(*wrong.password_retries.lock().unwrap(), [false, true]);

    let none = Scripted::new(&[]);
    let error = connect(options(false, &known), &none).await.unwrap_err();
    assert!(error.is_authentication(), "{error:?}");

    let anonymous = WebDavOptions {
        user: None,
        ..options(false, &known)
    };
    let error = connect(anonymous, &Scripted::new(&[])).await.unwrap_err();
    assert!(
        error.to_string().contains("put the user in the address"),
        "{error}"
    );
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the WebDAV test server (./testserver/up.sh)"]
async fn asks_before_plain_http_and_logs_in_with_digest() {
    let dir = tempfile::tempdir().unwrap();
    let known = dir.path().join("known");
    let refuse = Scripted::new(&["ferge"]);
    let error = connect(options(true, &known), &refuse).await.unwrap_err();
    assert!(
        matches!(
            error,
            Error::Certificate(CertificateError::PlaintextRefused { .. })
        ),
        "{error:?}"
    );
    assert!(
        refuse.password_retries.lock().unwrap().is_empty(),
        "the password is not sent"
    );

    let allow = Arc::new(Scripted {
        plaintext: HostKeyDecision::AcceptAndRemember,
        ..Arc::into_inner(Scripted::new(&["wrong", "ferge", "ferge"])).unwrap()
    });
    let remote = connect(options(true, &known), &allow).await.unwrap();
    assert_eq!(*allow.password_retries.lock().unwrap(), [false, true]);
    assert_eq!(
        read_all(&remote, &path("/tree/hello.txt"), 0).await.len(),
        34
    );
    // Every request signs anew, uploads too.
    let dir = scratch(&remote, "digest").await;
    let file = dir.join(&name("a b.txt"));
    write(&remote, &file, b"digest").await.unwrap();
    assert_eq!(read_all(&remote, &file, 0).await, b"digest");
    cleanup(&remote, &dir).await;

    connect(options(true, &known), &allow).await.unwrap();
    assert_eq!(
        allow.plaintext_asked.load(Ordering::SeqCst),
        1,
        "remembered"
    );
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the WebDAV test server (./testserver/up.sh)"]
async fn reads_writes_and_changes_files() {
    let (remote, _dir) = session(false).await;
    let dir = scratch(&remote, "ops").await;
    let data: Vec<u8> = (0..3_000_000_u32).map(|i| (i % 251) as u8).collect();
    let capabilities = remote.capabilities();
    assert!(!capabilities.resume_writes && !capabilities.atomic_writes);

    // Writing, reading from an offset and past the end.
    let file = dir.join(&name("data.bin"));
    let written = remote
        .write(
            &file,
            futures::stream::iter(
                data.chunks(100_000)
                    .map(|chunk| Ok(Bytes::copy_from_slice(chunk)))
                    .collect::<Vec<_>>(),
            )
            .boxed(),
        )
        .await
        .unwrap();
    assert_eq!(written, data.len() as u64);
    assert_eq!(read_all(&remote, &file, 0).await, data);
    assert_eq!(
        read_all(&remote, &file, 1_000_000).await,
        &data[1_000_000..]
    );
    assert_eq!(read_all(&remote, &file, data.len() as u64).await, b"");
    let metadata = remote.stat(&file).await.unwrap();
    assert_eq!(
        (metadata.kind, metadata.size),
        (EntryKind::File, data.len() as u64)
    );
    assert!(matches!(
        remote.open_writer(&file, 0).await.err(),
        Some(Error::AlreadyExists { .. })
    ));
    assert!(matches!(
        remote.open_writer(&file, 10).await.err(),
        Some(Error::Unsupported(_))
    ));
    assert!(matches!(
        remote.set_modified(&file, UNIX_EPOCH).await,
        Err(Error::Unsupported(_))
    ));

    // The size the copy expects is held to.
    let mut writer = remote
        .open_writer(&dir.join(&name("short.bin")), 0)
        .await
        .unwrap();
    writer.expect_size(10);
    writer.write(Bytes::from_static(b"12345")).await.unwrap();
    assert!(writer.finish().await.is_err());
    let mut writer = remote
        .open_writer(&dir.join(&name("sized.bin")), 0)
        .await
        .unwrap();
    writer.expect_size(10);
    writer.write(Bytes::from_static(b"12345")).await.unwrap();
    writer.write(Bytes::from_static(b"67890")).await.unwrap();
    assert_eq!(writer.finish().await.unwrap(), 10);
    // An empty file.
    let writer = remote
        .open_writer(&dir.join(&name("empty")), 0)
        .await
        .unwrap();
    assert_eq!(writer.finish().await.unwrap(), 0);
    assert_eq!(
        remote.stat(&dir.join(&name("empty"))).await.unwrap().size,
        0
    );

    // An upload dropped half-way leaves nothing.
    let dropped = dir.join(&name("dropped.bin"));
    let mut writer = remote.open_writer(&dropped, 0).await.unwrap();
    writer.expect_size(data.len() as u64);
    writer
        .write(Bytes::copy_from_slice(&data[..1_000_000]))
        .await
        .unwrap();
    drop(writer);
    let deadline = Instant::now() + Duration::from_secs(5);
    while remote.stat(&dropped).await.is_ok() {
        assert!(Instant::now() < deadline, "the dropped upload stayed");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    cleanup(&remote, &dir).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the WebDAV test server (./testserver/up.sh)"]
async fn renames_and_deletes_without_harm() {
    let (remote, _dir) = session(false).await;
    let dir = scratch(&remote, "moves").await;
    let data: Vec<u8> = (0..300_000_u32).map(|i| (i % 251) as u8).collect();
    let file = dir.join(&name("data.bin"));
    write(&remote, &file, &data).await.unwrap();

    // Renaming never replaces, unless asked to, and never a folder.
    let other = dir.join(&name("other.bin"));
    write(&remote, &other, b"other").await.unwrap();
    assert!(matches!(
        remote.rename(&file, &other).await,
        Err(Error::AlreadyExists { .. })
    ));
    remote.rename_replace(&file, &other).await.unwrap();
    assert_eq!(read_all(&remote, &other, 0).await, data);
    assert!(matches!(
        remote.stat(&file).await,
        Err(Error::NotFound { .. })
    ));
    let folder = dir.join(&name("folder"));
    remote.mkdir(&folder).await.unwrap();
    write(&remote, &folder.join(&name("inside")), b"inside")
        .await
        .unwrap();
    assert!(matches!(
        remote.rename_replace(&other, &folder).await,
        Err(Error::AlreadyExists { .. })
    ));
    assert!(matches!(
        remote.rename(&other, &folder).await,
        Err(Error::AlreadyExists { .. })
    ));
    assert_eq!(
        names(&remote, &folder).await,
        [("inside".to_owned(), EntryKind::File)]
    );
    // Folders rename too.
    let moved = dir.join(&name("moved"));
    remote.rename(&folder, &moved).await.unwrap();
    assert_eq!(
        read_all(&remote, &moved.join(&name("inside")), 0).await,
        b"inside"
    );

    // Deleting a file never takes a folder, nor a folder its files.
    assert!(remote.delete_file(&moved).await.is_err());
    assert!(remote.delete_dir(&moved).await.is_err());
    assert!(remote.stat(&moved.join(&name("inside"))).await.is_ok());

    cleanup(&remote, &dir).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the WebDAV test server (./testserver/up.sh)"]
async fn names_with_any_characters_survive_every_operation() {
    let (remote, _dir) = session(false).await;
    let dir = scratch(&remote, "names").await;
    for text in [
        "a b",
        "ü ✓",
        "100%",
        "a?b",
        "a#b",
        "a&b=c+d",
        "semi;colon",
        "'quote\"",
        "<tag>",
        "back\\slash",
        "%2F",
        ".hidden",
    ] {
        let file = dir.join(&name(text));
        write(&remote, &file, text.as_bytes()).await.unwrap();
        assert_eq!(read_all(&remote, &file, 0).await, text.as_bytes(), "{text}");
        let renamed = dir.join(&name(&format!("{text} 2")));
        remote.rename(&file, &renamed).await.unwrap();
        assert_eq!(remote.stat(&renamed).await.unwrap().size, text.len() as u64);
        let folder = dir.join(&name(&format!("{text} dir")));
        remote.mkdir(&folder).await.unwrap();
        assert!(remote.stat(&folder).await.unwrap().is_dir(), "{text}");
    }
    let listed = names(&remote, &dir).await;
    assert_eq!(listed.len(), 24, "{listed:?}");
    assert!(listed.contains(&("a?b 2".to_owned(), EntryKind::File)));
    assert!(listed.contains(&("<tag> dir".to_owned(), EntryKind::Directory)));
    cleanup(&remote, &dir).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the WebDAV test server (./testserver/up.sh)"]
async fn makes_folders_and_tells_what_is_missing() {
    let (remote, _dir) = session(false).await;
    let dir = scratch(&remote, "folders").await;
    let sub = dir.join(&name("sub"));
    remote.mkdir(&sub).await.unwrap();
    assert!(matches!(
        remote.mkdir(&sub).await,
        Err(Error::AlreadyExists { .. })
    ));
    assert!(matches!(
        remote
            .mkdir(&dir.join(&name("missing")).join(&name("deeper")))
            .await,
        Err(Error::NotFound { .. })
    ));
    assert!(matches!(
        write(
            &remote,
            &dir.join(&name("missing")).join(&name("file")),
            b"x"
        )
        .await,
        Err(Error::NotFound { .. })
    ));
    assert!(remote.stat(&sub).await.unwrap().is_dir());
    assert!(matches!(
        remote.stat(&dir.join(&name("missing"))).await,
        Err(Error::NotFound { .. })
    ));
    assert!(matches!(
        remote.delete_file(&dir.join(&name("missing"))).await,
        Err(Error::NotFound { .. })
    ));
    assert!(matches!(
        remote.list(&dir.join(&name("missing"))).next().await,
        Some(Err(Error::NotFound { .. }))
    ));
    assert_eq!(
        remote.canonicalize(&sub).await.unwrap().as_str(),
        sub.as_str()
    );
    cleanup(&remote, &dir).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the WebDAV test server (./testserver/up.sh)"]
async fn transfers_trees_up_and_down() {
    let (remote, _dir) = session(false).await;
    let dav: Arc<dyn Remote> = Arc::new(remote.clone());
    let local: Arc<dyn Remote> = Arc::new(LocalRemote::new());
    let from = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(from.path().join("project/sub")).unwrap();
    std::fs::create_dir_all(from.path().join("project/empty")).unwrap();
    std::fs::write(from.path().join("project/a.txt"), b"alpha").unwrap();
    let big: Vec<u8> = (0..5_000_000_u32).map(|i| (i % 253) as u8).collect();
    std::fs::write(from.path().join("project/sub/big.bin"), &big).unwrap();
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
            target: Arc::clone(&dav),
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
            ("empty".to_owned(), EntryKind::Directory),
            ("sub".to_owned(), EntryKind::Directory)
        ],
        "no partial files left"
    );

    let back = tempfile::tempdir().unwrap();
    let id = queue.enqueue(
        TransferRequest {
            source: Arc::clone(&dav),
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
    assert_eq!(
        std::fs::read(back.path().join("project/a.txt")).unwrap(),
        b"alpha"
    );
    assert!(back.path().join("project/empty").is_dir());
    cleanup(&remote, &up).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the WebDAV test server (./testserver/up.sh)"]
async fn edit_round_trip() {
    let (remote, _dir) = session(false).await;
    let dir = scratch(&remote, "edit").await;
    edit_round::round_trip(Arc::new(remote.clone()), &dir).await;
    cleanup(&remote, &dir).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the WebDAV test server (./testserver/up.sh)"]
async fn sync_round_trip() {
    let (remote, _dir) = session(false).await;
    let dir = scratch(&remote, "sync").await;
    sync_round::round_trip(Arc::new(remote.clone()), &dir).await;
    cleanup(&remote, &dir).await;
}
