//! Editing a file of a server in a program of this computer.
//!
//! [`Editing::open`] downloads the file into a private folder of its own,
//! under its own name (so the editor picks the right mode), and watches it.
//! Every save is uploaded without asking, as Transmit does: to a
//! `.ferge-part` file next to it that then replaces the file (or atomically
//! where the server writes atomically), with the owner, group and
//! permission bits the file had; where those cannot be kept, into the file
//! itself (see `replace`). Before each upload the server's file is looked
//! at once; if someone else changed it since it was opened or last
//! uploaded, and conflicts are checked ([`Editing::set_check_conflicts`]),
//! the user is asked whether to replace it. Otherwise nobody is asked
//! anything.
//!
//! A session ends when the user stops it or the connection closes
//! ([`Editing::end_using`]); changes not uploaded yet are uploaded first.
//! Each session holds its connection [in use](crate::remote::InUse), so a
//! connection that closes waits for that last upload. The folder goes once
//! everything in it is on the server; a copy with changes that never made it
//! there is kept, and found again by [`clean_up`] after a restart.

pub mod editor;
pub mod open_with;

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime};

use async_trait::async_trait;
use futures::StreamExt as _;
use notify::{EventKind, RecursiveMode, Watcher as _};
use sha2::{Digest as _, Sha256};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::sync::{mpsc, oneshot};

use crate::entry::{EntryKind, Metadata};
use crate::error::{Error, Result};
use crate::path::{EntryName, RemotePath};
use crate::remote::{InUse, Remote};
use crate::transfer::PART_SUFFIX;

/// Quiet time after the last change before uploading: editors save in
/// several steps (a temporary file, a rename, the times).
const SETTLE: Duration = Duration::from_millis(300);

/// A copy with changes that never reached the server is kept this long
/// after its session ended, in case someone still wants them.
const KEEP_UNSAVED: Duration = Duration::from_hours(30 * 24);

/// Size of the pieces a file is uploaded in.
const CHUNK: usize = 256 * 1024;

/// Next to each session's folder: what it edits and what was last uploaded.
const RECORD_SUFFIX: &str = ".json";

/// Identifies an editing session.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct EditId(u64);

impl EditId {
    pub fn get(self) -> u64 {
        self.0
    }
}

/// Where a session stands.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EditState {
    /// Waiting for the first save.
    Watching,
    Uploading,
    /// The last save is on the server.
    Uploaded(SystemTime),
    /// The server's file changed since it was opened, and the user kept
    /// it: the last save is not on the server.
    Kept,
    Failed(String),
    /// Uploading what is left before the session ends.
    Ending,
}

/// A session as the user sees it.
#[derive(Clone, Debug)]
pub struct EditSnapshot {
    pub id: EditId,
    pub name: String,
    /// The server, as [`Remote::label`] has it.
    pub label: String,
    pub path: RemotePath,
    /// The copy the editor works on.
    pub local: PathBuf,
    pub state: EditState,
}

/// What the question about a file changed on the server shows.
#[derive(Clone, Debug)]
pub struct EditConflict {
    pub name: String,
    pub label: String,
    pub path: RemotePath,
    /// The server's file when it was opened or last uploaded.
    pub opened: Metadata,
    /// The server's file now; `None` if it is gone.
    pub now: Option<Metadata>,
}

/// Asks the user what [`Editing`] cannot decide.
#[async_trait]
pub trait EditQuestions: Send + Sync + fmt::Debug {
    /// The server's file changed since it was opened (or was deleted).
    /// `true` replaces it with the edited copy, `false` keeps it.
    async fn replace_changed(&self, conflict: EditConflict) -> bool;
}

/// The editing sessions of this process. Cheap to clone.
#[derive(Clone, Debug)]
pub struct Editing {
    shared: Arc<Shared>,
}

#[derive(Debug)]
struct Shared {
    /// Holds one folder per session.
    dir: PathBuf,
    questions: Arc<dyn EditQuestions>,
    check_conflicts: AtomicBool,
    next_id: AtomicU64,
    sessions: Mutex<Vec<Arc<Session>>>,
    events: mpsc::UnboundedSender<EditId>,
}

impl Shared {
    fn sessions(&self) -> std::sync::MutexGuard<'_, Vec<Arc<Session>>> {
        self.sessions.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn changed(&self, id: EditId) {
        let _ = self.events.send(id);
    }
}

#[derive(Debug)]
struct Session {
    id: EditId,
    remote: Arc<dyn Remote>,
    /// The file as the user opened it (a link stays a link).
    opened_as: RemotePath,
    /// The file written: what a link leads to.
    path: RemotePath,
    name: String,
    folder: PathBuf,
    local: PathBuf,
    state: Mutex<EditState>,
    commands: mpsc::UnboundedSender<Command>,
}

impl Session {
    fn state(&self) -> EditState {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn set_state(&self, shared: &Shared, state: EditState) {
        *self.state.lock().unwrap_or_else(PoisonError::into_inner) = state;
        shared.changed(self.id);
    }

    fn snapshot(&self) -> EditSnapshot {
        EditSnapshot {
            id: self.id,
            name: self.name.clone(),
            label: self.remote.label().to_owned(),
            path: self.path.clone(),
            local: self.local.clone(),
            state: self.state(),
        }
    }
}

#[derive(Debug)]
enum Command {
    /// Look at the copy again and upload it if it is not on the server,
    /// asking again about a server file the user kept.
    Retry,
    /// Upload a save that is still settling, and answer once the copy is
    /// up or cannot go (before ferge quits).
    Flush(oneshot::Sender<()>),
    /// Upload what is left, then end.
    End,
}

impl Editing {
    /// Sessions keep their copies below `dir`. Returns the sessions'
    /// changes, as the id of the session that changed.
    pub fn new(
        dir: PathBuf,
        questions: Arc<dyn EditQuestions>,
    ) -> (Self, mpsc::UnboundedReceiver<EditId>) {
        let (events, receiver) = mpsc::unbounded_channel();
        let editing = Self {
            shared: Arc::new(Shared {
                dir,
                questions,
                check_conflicts: AtomicBool::new(true),
                next_id: AtomicU64::new(1),
                sessions: Mutex::new(Vec::new()),
                events,
            }),
        };
        (editing, receiver)
    }

    /// Whether to ask before replacing a file someone else changed.
    pub fn set_check_conflicts(&self, check: bool) {
        self.shared.check_conflicts.store(check, Ordering::Relaxed);
    }

    /// The sessions, oldest first.
    pub fn snapshot(&self) -> Vec<EditSnapshot> {
        self.shared
            .sessions()
            .iter()
            .map(|session| session.snapshot())
            .collect()
    }

    /// Starts editing `path` on `remote`: downloads it and watches the
    /// copy, whose path is returned for an editor to open. A file that is
    /// edited already is not downloaded again; its copy is returned.
    /// Must be called within a tokio runtime.
    pub async fn open(&self, remote: Arc<dyn Remote>, path: RemotePath) -> Result<PathBuf> {
        if let Some(session) = self
            .shared
            .sessions()
            .iter()
            .find(|session| Arc::ptr_eq(&session.remote, &remote) && session.opened_as == path)
        {
            return Ok(session.local.clone());
        }
        let in_use = InUse::new(&remote);
        // Replacing a link would turn it into a file: what it leads to is
        // edited instead.
        let target = if remote.lstat(&path).await?.kind == EntryKind::Symlink {
            remote.canonicalize(&path).await?
        } else {
            path.clone()
        };
        let metadata = remote.stat_file(&target).await?;
        if metadata.kind != EntryKind::File {
            return Err(Error::Remote {
                path: target,
                message: "only files can be edited".into(),
            });
        }
        let name = target
            .file_name()
            .ok_or_else(|| Error::InvalidPath(target.as_str().into()))?
            .to_owned();
        let id = EditId(self.shared.next_id.fetch_add(1, Ordering::Relaxed));
        let folder = self.shared.dir.join(folder_name(id));
        let local = folder.join(&name);
        let record = record_path(&folder);
        create_private_folder(&self.shared.dir, &folder).await?;
        let downloaded = async {
            download(remote.as_ref(), &target, &local).await?;
            let synced = Fingerprint::of(&local)
                .await
                .map_err(|source| local_error(&local, source))?;
            write_record(&record, remote.label(), &target, &synced).await;
            Ok::<_, Error>(synced)
        }
        .await;
        let synced = match downloaded {
            Ok(synced) => synced,
            Err(error) => {
                remove_session_files(&folder).await;
                return Err(error);
            }
        };
        let (commands, command_receiver) = mpsc::unbounded_channel();
        let session = Arc::new(Session {
            id,
            remote,
            opened_as: path,
            path: target,
            name,
            folder,
            local: local.clone(),
            state: Mutex::new(EditState::Watching),
            commands,
        });
        let changes = match watch(&session.folder, &session.name) {
            Ok(changes) => changes,
            Err(error) => {
                remove_session_files(&session.folder).await;
                return Err(local_error(&session.folder, std::io::Error::other(error)));
            }
        };
        self.shared.sessions().push(Arc::clone(&session));
        self.shared.changed(id);
        tokio::spawn(run(
            Arc::clone(&self.shared),
            session,
            Watch {
                _watcher: changes.0,
                changes: changes.1,
            },
            command_receiver,
            Synced {
                server: metadata,
                local: synced,
                declined: None,
            },
            in_use,
        ));
        Ok(local)
    }

    /// Looks at the copy of `id` again and uploads it if it is not on the
    /// server (after a failure, or after keeping the server's file).
    pub fn retry(&self, id: EditId) {
        if let Some(session) = self.find(id) {
            let _ = session.commands.send(Command::Retry);
        }
    }

    /// Uploads what every session has not uploaded yet: a save still
    /// settling, one being uploaded. Returns once each is up or could not
    /// go; then [`Editing::unsaved`] tells which copies hold more than the
    /// server.
    pub async fn flush(&self) {
        let waiting: Vec<_> = self
            .shared
            .sessions()
            .iter()
            .filter_map(|session| {
                let (sender, receiver) = oneshot::channel();
                session.commands.send(Command::Flush(sender)).ok()?;
                Some(receiver)
            })
            .collect();
        for answer in waiting {
            let _ = answer.await;
        }
    }

    /// The sessions whose copy holds changes that are not on the server, or
    /// that are uploading them right now.
    pub fn unsaved(&self) -> Vec<EditSnapshot> {
        self.snapshot()
            .into_iter()
            .filter(|snapshot| {
                matches!(
                    snapshot.state,
                    EditState::Uploading
                        | EditState::Kept
                        | EditState::Failed(_)
                        | EditState::Ending
                )
            })
            .collect()
    }

    /// Ends the session `id`, once what is not on the server yet is.
    pub fn end(&self, id: EditId) {
        if let Some(session) = self.find(id) {
            let _ = session.commands.send(Command::End);
        }
    }

    /// Ends the sessions on `remote`, whose connection is closing. They
    /// upload what is left first; the connection waits for them.
    pub fn end_using(&self, remote: &Arc<dyn Remote>) {
        for session in self.shared.sessions().iter() {
            if Arc::ptr_eq(&session.remote, remote) {
                let _ = session.commands.send(Command::End);
            }
        }
    }

    fn find(&self, id: EditId) -> Option<Arc<Session>> {
        self.shared
            .sessions()
            .iter()
            .find(|session| session.id == id)
            .cloned()
    }
}

/// `<process>-<session>-<time>`: unique among processes and restarts.
fn folder_name(id: EditId) -> String {
    let nanos = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |time| time.as_nanos());
    format!("{}-{}-{nanos}", std::process::id(), id.0)
}

fn record_path(folder: &Path) -> PathBuf {
    let mut name = folder.file_name().unwrap_or_default().to_os_string();
    name.push(RECORD_SUFFIX);
    folder.with_file_name(name)
}

fn local_error(path: &Path, source: std::io::Error) -> Error {
    Error::Io {
        context: format!("{}: {source}", path.display()),
        source,
    }
}

/// Creates `dir` (readable only by the user) and `folder` in it.
async fn create_private_folder(dir: &Path, folder: &Path) -> Result<()> {
    let mut builder = tokio::fs::DirBuilder::new();
    builder.recursive(true).mode(0o700);
    builder
        .create(dir)
        .await
        .map_err(|source| local_error(dir, source))?;
    let mut builder = tokio::fs::DirBuilder::new();
    builder.mode(0o700);
    builder
        .create(folder)
        .await
        .map_err(|source| local_error(folder, source))
}

/// Reads `path` from `remote` into a new file `local`, readable only by the
/// user.
async fn download(remote: &dyn Remote, path: &RemotePath, local: &Path) -> Result<()> {
    let mut file = tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(local)
        .await
        .map_err(|source| local_error(local, source))?;
    let mut stream = remote.read(path).await?;
    while let Some(chunk) = stream.next().await {
        file.write_all(&chunk?)
            .await
            .map_err(|source| local_error(local, source))?;
    }
    file.sync_all()
        .await
        .map_err(|source| local_error(local, source))
}

/// What a copy holds, to tell a save that changed something from one that
/// did not (`:w` without changes).
#[derive(Clone, Debug, PartialEq, Eq)]
struct Fingerprint {
    size: u64,
    modified: Option<SystemTime>,
    hash: [u8; 32],
}

impl Fingerprint {
    async fn of(path: &Path) -> std::io::Result<Self> {
        let mut file = tokio::fs::File::open(path).await?;
        let metadata = file.metadata().await?;
        let mut hasher = Sha256::new();
        let mut buffer = vec![0; CHUNK];
        loop {
            let read = file.read(&mut buffer).await?;
            if read == 0 {
                break;
            }
            hasher.update(&buffer[..read]);
        }
        Ok(Self {
            size: metadata.len(),
            modified: metadata.modified().ok(),
            hash: hasher.finalize().into(),
        })
    }
}

/// What is known to be the same on both sides.
#[derive(Debug)]
struct Synced {
    /// The server's file as last seen by ferge (opened or uploaded).
    server: Metadata,
    /// The copy as it was then.
    local: Fingerprint,
    /// The copy the user last decided not to upload over a changed server
    /// file: not asked about again until it changes or the user retries.
    declined: Option<[u8; 32]>,
}

struct Watch {
    _watcher: notify::RecommendedWatcher,
    changes: mpsc::Receiver<()>,
}

/// Watches `folder` for changes to `name`. The folder rather than the file:
/// many editors save by writing a new file and renaming it over the old.
fn watch(
    folder: &Path,
    name: &str,
) -> notify::Result<(notify::RecommendedWatcher, mpsc::Receiver<()>)> {
    let name = std::ffi::OsString::from(name);
    let (sender, receiver) = mpsc::channel(1);
    let mut watcher = notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
        let Ok(event) = event else {
            return;
        };
        let relevant = !matches!(event.kind, EventKind::Access(_))
            && event
                .paths
                .iter()
                .any(|path| path.file_name() == Some(name.as_os_str()));
        if relevant {
            // A full channel already holds a pending change.
            let _ = sender.try_send(());
        }
    })?;
    watcher.watch(folder, RecursiveMode::NonRecursive)?;
    Ok((watcher, receiver))
}

async fn run(
    shared: Arc<Shared>,
    session: Arc<Session>,
    mut watch: Watch,
    mut commands: mpsc::UnboundedReceiver<Command>,
    mut synced: Synced,
    in_use: InUse,
) {
    // Whether the copy holds something the server does not.
    let mut unsaved = false;
    loop {
        let (mut ending, mut retry, mut flushed) = (false, false, None);
        tokio::select! {
            change = watch.changes.recv() => {
                if change.is_some() {
                    // Wait until the editor is done saving.
                    while let Ok(Some(())) = tokio::time::timeout(SETTLE, watch.changes.recv()).await {}
                } else {
                    ending = true;
                }
            }
            command = commands.recv() => match command {
                Some(Command::Retry) => retry = true,
                Some(Command::Flush(answer)) => flushed = Some(answer),
                Some(Command::End) | None => ending = true,
            },
        }
        if ending {
            session.set_state(&shared, EditState::Ending);
        }
        if retry {
            synced.declined = None;
        }
        let outcome = sync_copy(&shared, &session, &mut synced).await;
        if let Some(answer) = flushed {
            let _ = answer.send(());
        }
        match outcome {
            Outcome::Same => unsaved = false,
            Outcome::Missing => {}
            Outcome::Uploaded => {
                unsaved = false;
                session.set_state(&shared, EditState::Uploaded(SystemTime::now()));
            }
            Outcome::Kept => {
                unsaved = true;
                session.set_state(&shared, EditState::Kept);
            }
            Outcome::Failed(message) => {
                unsaved = true;
                session.set_state(&shared, EditState::Failed(message));
            }
        }
        if ending {
            break;
        }
    }
    drop(in_use);
    if unsaved {
        tracing::warn!(
            copy = %session.local.display(),
            "an edited copy with changes that are not on the server is kept"
        );
    } else {
        remove_session_files(&session.folder).await;
    }
    shared.sessions().retain(|other| other.id != session.id);
    shared.changed(session.id);
}

/// What looking at the copy came to.
#[derive(Debug, PartialEq, Eq)]
enum Outcome {
    /// It holds what the server got last.
    Same,
    /// It is not there (between an editor's delete and rename, or deleted
    /// on purpose); the next change says more.
    Missing,
    Uploaded,
    /// The server's file changed and the user kept it.
    Kept,
    Failed(String),
}

/// Uploads the copy if it holds something else than what the server got
/// last.
async fn sync_copy(shared: &Shared, session: &Session, synced: &mut Synced) -> Outcome {
    let local = &session.local;
    // By content: size and time can stay the same across a save within
    // one tick of the file system's clock.
    let current = match Fingerprint::of(local).await {
        Ok(current) => current,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Outcome::Missing,
        Err(error) => return Outcome::Failed(local_error(local, error).to_string()),
    };
    if current.hash == synced.local.hash {
        // Saved without a change.
        return Outcome::Same;
    }
    if synced.declined == Some(current.hash) {
        // The user kept the server's file over this very copy.
        return Outcome::Kept;
    }
    if session.state() != EditState::Ending {
        session.set_state(shared, EditState::Uploading);
    }
    match upload(shared, session, &synced.server).await {
        Ok(Some(server)) => {
            tracing::info!(path = %session.path, server = session.remote.label(), "uploaded an edited file");
            write_record(
                &record_path(&session.folder),
                session.remote.label(),
                &session.path,
                &current,
            )
            .await;
            *synced = Synced {
                server,
                local: current,
                declined: None,
            };
            Outcome::Uploaded
        }
        Ok(None) => {
            synced.declined = Some(current.hash);
            Outcome::Kept
        }
        Err(error) => {
            tracing::warn!(path = %session.path, %error, "could not upload an edited file");
            Outcome::Failed(error.to_string())
        }
    }
}

/// Uploads the copy over `path`. Returns the server's file afterwards, or
/// `None` if it changed since `seen` and the user kept it.
async fn upload(shared: &Shared, session: &Session, seen: &Metadata) -> Result<Option<Metadata>> {
    let remote = session.remote.as_ref();
    let path = &session.path;
    let now = match remote.stat_file(path).await {
        Ok(now) => Some(now),
        Err(Error::NotFound { .. }) => None,
        Err(error) => return Err(error),
    };
    let unchanged = now
        .as_ref()
        .is_some_and(|now| now.size == seen.size && now.modified == seen.modified);
    if !unchanged && shared.check_conflicts.load(Ordering::Relaxed) {
        let conflict = EditConflict {
            name: session.name.clone(),
            label: remote.label().to_owned(),
            path: path.clone(),
            opened: seen.clone(),
            now: now.clone(),
        };
        if !shared.questions.replace_changed(conflict).await {
            return Ok(None);
        }
    }
    let mut permissions = now
        .as_ref()
        .and_then(|now| now.permissions)
        .or(seen.permissions);
    if permissions.is_none() && now.is_some() && remote.capabilities().permissions {
        permissions = listed_permissions(remote, path).await;
    }
    replace(remote, path, &session.local, permissions, now.is_some()).await?;
    remote.stat_file(path).await.map(Some)
}

/// The permission bits of `path` as the listing of its folder has them:
/// some servers tell them only there (vsftpd answers `stat` with the size
/// and time alone).
async fn listed_permissions(remote: &dyn Remote, path: &RemotePath) -> Option<u32> {
    let (parent, name) = (path.parent()?, path.file_name()?);
    let mut listing = remote.list(&parent);
    while let Some(chunk) = listing.next().await {
        if let Some(entry) = chunk
            .ok()?
            .into_iter()
            .find(|entry| entry.name.as_str() == name)
        {
            return entry.metadata.permissions;
        }
    }
    None
}

/// Writes `local` over `path` (or as a new file if `!exists`) so that the
/// server never holds half of it: atomically where the server writes so,
/// else through `<name>.ferge-part`, which gets the file's owner, group and
/// `permissions` before it replaces the file.
///
/// Where the part file cannot get the owner and group back (the file
/// belongs to someone else, and only root can give a file away) or cannot
/// be created at all (a folder the user may not write, with a file they
/// may), the file is written over in place instead, as editors do then: it
/// keeps its owner, group, permissions and links, at the price of holding
/// part of the new contents while it is written.
async fn replace(
    remote: &dyn Remote,
    path: &RemotePath,
    local: &Path,
    permissions: Option<u32>,
    exists: bool,
) -> Result<()> {
    let capabilities = remote.capabilities();
    if capabilities.atomic_writes {
        let writer = if exists {
            remote.open_replacing_writer(path).await?
        } else {
            remote.open_writer(path, 0).await?
        };
        return send(writer, local).await.map(|_| ());
    }
    let owner = if exists {
        remote.owner(path).await.ok().flatten()
    } else {
        None
    };
    let part = part_path(path).ok_or_else(|| Error::InvalidPath(path.as_str().into()))?;
    let writer = match remote.open_writer(&part, 0).await {
        // Left by an upload that did not finish.
        Err(Error::AlreadyExists { .. }) => {
            remote.delete_file(&part).await?;
            remote.open_writer(&part, 0).await?
        }
        Err(error @ Error::PermissionDenied { .. }) if exists => {
            return overwrite(remote, path, local)
                .await
                .map_err(|other| match other {
                    Error::Unsupported(_) => error,
                    other => other,
                });
        }
        writer => writer?,
    };
    let written = async {
        send(writer, local).await?;
        if let Some(owner) = owner
            && remote.owner(&part).await.ok().flatten() != Some(owner)
            && let Err(error) = remote.chown(&part, owner).await
        {
            tracing::debug!(%path, %error, "the owner cannot be kept: writing in place");
            return Ok(false);
        }
        // After the owner: changing it may clear set-id bits.
        if capabilities.permissions
            && let Some(permissions) = permissions
        {
            remote.chmod(&part, permissions).await?;
        }
        if exists {
            remote.rename_replace(&part, path).await?;
        } else {
            remote.rename(&part, path).await?;
        }
        Ok(true)
    }
    .await;
    if !matches!(written, Ok(true))
        && let Err(error) = remote.delete_file(&part).await
    {
        tracing::debug!(%part, %error, "could not remove the partial file of an edit");
    }
    match written {
        Ok(true) => Ok(()),
        Ok(false) => overwrite(remote, path, local).await,
        Err(error) => Err(error),
    }
}

/// Writes `local` into the existing file `path` in place.
async fn overwrite(remote: &dyn Remote, path: &RemotePath, local: &Path) -> Result<()> {
    let writer = remote.open_overwriting_writer(path).await?;
    send(writer, local).await.map(|_| ())
}

/// Streams `local` into `writer` and finishes it.
async fn send(mut writer: Box<dyn crate::remote::FileWriter>, local: &Path) -> Result<u64> {
    let mut file = tokio::fs::File::open(local)
        .await
        .map_err(|source| local_error(local, source))?;
    if let Ok(metadata) = file.metadata().await {
        writer.expect_size(metadata.len());
    }
    loop {
        let mut buffer = vec![0; CHUNK];
        let read = file
            .read(&mut buffer)
            .await
            .map_err(|source| local_error(local, source))?;
        if read == 0 {
            break;
        }
        buffer.truncate(read);
        writer.write(buffer.into()).await?;
    }
    writer.finish().await
}

/// `<name>.ferge-part` next to `path`.
fn part_path(path: &RemotePath) -> Option<RemotePath> {
    let parent = path.parent()?;
    let name = EntryName::new(&format!("{}{PART_SUFFIX}", path.file_name()?)).ok()?;
    Some(parent.join(&name))
}

/// Notes next to the folder what it edits and what was last uploaded, so
/// that [`clean_up`] can tell a copy with lost changes from one without.
async fn write_record(record: &Path, label: &str, path: &RemotePath, synced: &Fingerprint) {
    let modified = synced
        .modified
        .and_then(|time| time.duration_since(SystemTime::UNIX_EPOCH).ok())
        .map(|time| time.as_nanos().to_string());
    let text = serde_json::json!({
        "server": label,
        "path": path.as_str(),
        "size": synced.size,
        "modified": modified,
        "sha256": hex(&synced.hash),
    })
    .to_string();
    if let Err(error) = tokio::fs::write(record, text).await {
        tracing::debug!(record = %record.display(), %error, "could not note an edit");
    }
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes.iter().fold(String::new(), |mut text, byte| {
        let _ = write!(text, "{byte:02x}");
        text
    })
}

async fn remove_session_files(folder: &Path) {
    if let Err(error) = tokio::fs::remove_dir_all(folder).await
        && error.kind() != std::io::ErrorKind::NotFound
    {
        tracing::debug!(folder = %folder.display(), %error, "could not remove an edit folder");
    }
    let _ = tokio::fs::remove_file(record_path(folder)).await;
}

/// Removes what sessions of earlier runs left in `dir`: copies whose last
/// state is on the server, and copies with lost changes after
/// [`KEEP_UNSAVED`]. Run once at startup, before any session starts.
pub async fn clean_up(dir: &Path) {
    let Ok(mut entries) = tokio::fs::read_dir(dir).await else {
        return;
    };
    let own = format!("{}-", std::process::id());
    while let Ok(Some(entry)) = entries.next_entry().await {
        let folder = entry.path();
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if name.ends_with(RECORD_SUFFIX) || name.starts_with(&own) {
            continue;
        }
        if !entry.file_type().await.is_ok_and(|kind| kind.is_dir()) {
            continue;
        }
        if leftover_is_uploaded(&folder).await || older_than(&folder, KEEP_UNSAVED).await {
            remove_session_files(&folder).await;
        } else {
            tracing::warn!(
                folder = %folder.display(),
                "an edited copy from an earlier run has changes that are not on the server"
            );
        }
    }
}

/// Whether the one file in `folder` is what its record says was uploaded.
async fn leftover_is_uploaded(folder: &Path) -> bool {
    let Ok(record) = tokio::fs::read(record_path(folder)).await else {
        return false;
    };
    let Ok(record) = serde_json::from_slice::<serde_json::Value>(&record) else {
        return false;
    };
    let Some(name) = record["path"]
        .as_str()
        .and_then(|path| path.rsplit('/').next())
        .filter(|name| EntryName::is_valid(name))
    else {
        return false;
    };
    let Ok(now) = Fingerprint::of(&folder.join(name)).await else {
        // No copy at all: nothing to keep.
        return true;
    };
    record["sha256"].as_str() == Some(hex(&now.hash).as_str())
}

async fn older_than(folder: &Path, age: Duration) -> bool {
    tokio::fs::metadata(folder)
        .await
        .and_then(|metadata| metadata.modified())
        .ok()
        .and_then(|modified| modified.elapsed().ok())
        .is_some_and(|elapsed| elapsed > age)
}

#[cfg(test)]
mod tests;
