//! Syncing a target folder to a source folder: a comparison that changes
//! nothing (the preview), then a transfer that does what it showed (see
//! [`crate::transfer::TransferQueue::enqueue_sync`]).
//!
//! Two files are the same if they have the same size and the source is not
//! newer than the target (with [`TOLERANCE`]); see PLAN.md, phase 5, for
//! why a newer target counts as the same.

mod ignore;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use futures::StreamExt as _;
use futures::stream::FuturesUnordered;

pub use self::ignore::IgnoreRules;
use crate::entry::{Entry, EntryKind, Metadata};
use crate::error::{Error, Result};
use crate::path::{EntryName, RemotePath};
use crate::remote::Remote;

/// How far two modification times may differ and still count as the same
/// (FAT keeps two seconds, FTP's `LIST` often only minutes past the day).
pub const TOLERANCE: Duration = Duration::from_secs(2);

/// Folders listed at the same time.
const PARALLEL_FOLDERS: usize = 8;

/// Entries a comparison looks at most, on both sides together.
const COMPARE_LIMIT: usize = 2_000_000;

/// Above this many deletions that are also more than half of the target's
/// files, mirroring asks for a confirmation of its own.
const MASS_DELETE_MINIMUM: usize = 20;

/// What a sync does to the target.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SyncMode {
    /// Copies new and changed files; deletes nothing.
    Update,
    /// Also deletes what the source does not have.
    Mirror,
}

/// What to sync, and how.
#[derive(Clone, Debug)]
pub struct SyncOptions {
    pub mode: SyncMode,
    pub ignore: IgnoreRules,
}

/// Why a file is copied, or not.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum SyncAction {
    /// Not in the target: copied.
    New,
    /// Another size, or newer in the source: copied over it.
    Changed,
    /// Newer in the target with another size: mirroring copies over it.
    ReplacesNewer,
    /// Newer in the target with another size: updating leaves it.
    NewerInTarget,
    /// Only in the target: mirroring deletes it.
    Delete,
    /// A file on one side and a folder on the other: left alone.
    Conflict,
}

impl SyncAction {
    /// Whether the action copies the file.
    pub fn copies(self) -> bool {
        matches!(self, Self::New | Self::Changed | Self::ReplacesNewer)
    }
}

/// One file (or, for deletions and conflicts, a folder) the sync does
/// something with or tells about.
#[derive(Clone, Debug, PartialEq)]
pub struct SyncItem {
    /// The path below the synced folders, `a/b/name`.
    pub relative: String,
    pub action: SyncAction,
    pub kind: EntryKind,
    pub source: Option<Metadata>,
    pub target: Option<Metadata>,
}

impl SyncItem {
    /// Bytes the item copies.
    pub fn bytes(&self) -> u64 {
        match (&self.source, self.action.copies()) {
            (Some(source), true) => source.size,
            _ => 0,
        }
    }
}

/// The outcome of a comparison: what a sync would do, and nothing done yet.
#[derive(Clone, Debug)]
pub struct SyncPreview {
    pub source_dir: RemotePath,
    pub target_dir: RemotePath,
    pub mode: SyncMode,
    /// Sorted by path.
    pub items: Vec<SyncItem>,
    /// Folders to make in the target, parents first, relative.
    pub folders: Vec<String>,
    /// Files in the target that were compared (not ignored).
    pub target_files: usize,
    /// Things that did not stop the comparison: links to folders, lines
    /// of the patterns that were not used.
    pub problems: Vec<String>,
    /// What stays in the target although the source does not have it
    /// (ignored, links): its folders are not deleted.
    kept: Vec<String>,
    /// Whether the target's listings show the times files were given
    /// (it sets them); S3 and WebDAV show when they were uploaded.
    target_keeps_times: bool,
}

impl SyncPreview {
    /// How many items have `action`.
    pub fn count(&self, action: SyncAction) -> usize {
        self.items
            .iter()
            .filter(|item| item.action == action)
            .count()
    }

    /// Bytes the sync copies.
    pub fn bytes(&self) -> u64 {
        self.items.iter().map(SyncItem::bytes).sum()
    }

    /// Whether the sync would change nothing.
    pub fn is_empty(&self) -> bool {
        self.folders.is_empty()
            && !self
                .items
                .iter()
                .any(|item| item.action.copies() || item.action == SyncAction::Delete)
    }

    /// Whether mirroring would delete so much of the target that it asks
    /// for a confirmation of its own.
    pub fn deletes_much(&self) -> bool {
        let deletions = self
            .items
            .iter()
            .filter(|item| item.action == SyncAction::Delete && item.kind != EntryKind::Directory)
            .count();
        deletions >= MASS_DELETE_MINIMUM && deletions * 2 > self.target_files
    }

    /// The absolute path of `relative` below the source folder.
    pub fn source_path(&self, relative: &str) -> Result<RemotePath> {
        join(&self.source_dir, relative)
    }

    /// The absolute path of `relative` below the target folder.
    pub fn target_path(&self, relative: &str) -> Result<RemotePath> {
        join(&self.target_dir, relative)
    }
}

/// `base` joined with the relative path `relative`.
fn join(base: &RemotePath, relative: &str) -> Result<RemotePath> {
    relative
        .split('/')
        .filter(|segment| !segment.is_empty())
        .try_fold(base.clone(), |path, segment| {
            Ok(path.join(&EntryName::new(segment)?))
        })
}

/// One folder of the comparison: its relative path and whether each side
/// has it.
struct Folder {
    relative: String,
    source: bool,
    target: bool,
}

/// Compares `source_dir` on `source` with `target_dir` on `target` and
/// tells what a sync would do. Changes nothing. A folder of the source that
/// cannot be read ends the comparison: taking it for empty would delete
/// everything below it in the target.
pub async fn compare(
    source: Arc<dyn Remote>,
    source_dir: &RemotePath,
    target: Arc<dyn Remote>,
    target_dir: &RemotePath,
    options: &SyncOptions,
) -> Result<SyncPreview> {
    if !source.stat(source_dir).await?.is_dir() {
        return Err(Error::Remote {
            path: source_dir.clone(),
            message: "is not a folder".into(),
        });
    }
    let target_exists = match target.stat(target_dir).await {
        Ok(metadata) if metadata.is_dir() => true,
        Ok(_) => {
            return Err(Error::Remote {
                path: target_dir.clone(),
                message: "is not a folder".into(),
            });
        }
        Err(Error::NotFound { .. }) => false,
        Err(error) => return Err(error),
    };
    let mut preview = SyncPreview {
        source_dir: source_dir.clone(),
        target_dir: target_dir.clone(),
        mode: options.mode,
        items: Vec::new(),
        folders: Vec::new(),
        target_files: 0,
        problems: options.ignore.problems.clone(),
        kept: Vec::new(),
        target_keeps_times: target.capabilities().set_modified,
    };
    if !target_exists {
        preview.folders.push(String::new());
    }
    let mut seen = 0_usize;
    let mut pending = vec![Folder {
        relative: String::new(),
        source: true,
        target: target_exists,
    }];
    let mut running = FuturesUnordered::new();
    loop {
        while running.len() < PARALLEL_FOLDERS
            && let Some(folder) = pending.pop()
        {
            let (source, target) = (Arc::clone(&source), Arc::clone(&target));
            let (source_dir, target_dir) = (source_dir.clone(), target_dir.clone());
            running.push(async move {
                let listed = list_both(
                    source.as_ref(),
                    &source_dir,
                    target.as_ref(),
                    &target_dir,
                    &folder,
                )
                .await;
                (folder, listed)
            });
        }
        let Some((folder, listed)) = running.next().await else {
            break;
        };
        let (source_entries, target_entries) = listed?;
        seen += source_entries.len() + target_entries.len();
        if seen > COMPARE_LIMIT {
            return Err(Error::Remote {
                path: source_dir.clone(),
                message: "more than 2,000,000 files and folders to compare".into(),
            });
        }
        let roots = Roots {
            source: source.as_ref(),
            source_dir,
            target: target.as_ref(),
            target_dir,
        };
        let subfolders = compare_folder(
            &roots,
            &folder,
            source_entries,
            target_entries,
            options,
            &mut preview,
        )
        .await?;
        pending.extend(subfolders);
    }
    // A folder that keeps something is not deleted.
    let kept = std::mem::take(&mut preview.kept);
    preview.items.retain(|item| {
        item.action != SyncAction::Delete
            || item.kind != EntryKind::Directory
            || !kept
                .iter()
                .any(|path| path.starts_with(&format!("{}/", item.relative)))
    });
    preview.items.sort_by(|a, b| a.relative.cmp(&b.relative));
    // Parents before their children.
    preview.folders.sort();
    Ok(preview)
}

/// The entries of `folder` on both sides that it exists on, listed at the
/// same time.
async fn list_both(
    source: &dyn Remote,
    source_dir: &RemotePath,
    target: &dyn Remote,
    target_dir: &RemotePath,
    folder: &Folder,
) -> Result<(Vec<Entry>, Vec<Entry>)> {
    let list = |remote: &dyn Remote, base: &RemotePath, present: bool| {
        let path = join(base, &folder.relative);
        let stream = match (&path, present) {
            (Ok(path), true) => Some(remote.list(path)),
            _ => None,
        };
        async move {
            let Some(mut stream) = stream else {
                return path.map(|_| Vec::new());
            };
            let mut entries = Vec::new();
            while let Some(chunk) = stream.next().await {
                entries.extend(chunk?);
            }
            Ok(entries)
        }
    };
    let (source_entries, target_entries) = futures::join!(
        list(source, source_dir, folder.source),
        list(target, target_dir, folder.target)
    );
    Ok((source_entries?, target_entries?))
}

/// What one side has under a name, links to files taken as files.
#[derive(Clone)]
enum Side {
    File(Metadata),
    Folder(Metadata),
}

/// Compares the entries of one folder, adds what the sync does to
/// `preview`, and returns the subfolders to compare next.
/// Both sides of a comparison.
struct Roots<'a> {
    source: &'a dyn Remote,
    source_dir: &'a RemotePath,
    target: &'a dyn Remote,
    target_dir: &'a RemotePath,
}

async fn compare_folder(
    roots: &Roots<'_>,
    folder: &Folder,
    source_entries: Vec<Entry>,
    target_entries: Vec<Entry>,
    options: &SyncOptions,
    preview: &mut SyncPreview,
) -> Result<Vec<Folder>> {
    let relative = |name: &str| {
        if folder.relative.is_empty() {
            name.to_owned()
        } else {
            format!("{}/{name}", folder.relative)
        }
    };
    let mut names: BTreeMap<String, (Option<Side>, Option<Side>)> = BTreeMap::new();
    for entry in source_entries {
        let path = relative(entry.name.as_str());
        let side = match entry.kind() {
            EntryKind::File => Some(Side::File(entry.metadata)),
            EntryKind::Directory => Some(Side::Folder(entry.metadata)),
            EntryKind::Symlink => match roots.source.stat(&join(roots.source_dir, &path)?).await {
                Ok(metadata) if metadata.is_dir() => {
                    preview
                        .problems
                        .push(format!("{path}: linked folder skipped"));
                    None
                }
                Ok(metadata) => Some(Side::File(metadata)),
                Err(error) => {
                    preview.problems.push(format!("{path}: {error}"));
                    None
                }
            },
            EntryKind::Other => {
                preview
                    .problems
                    .push(format!("{path}: not a regular file, skipped"));
                None
            }
        };
        if let Some(side) = side {
            names.entry(entry.name.as_str().to_owned()).or_default().0 = Some(side);
        }
    }
    for entry in target_entries {
        // Links and odd entries in the target are left alone: a sync
        // neither writes through them nor deletes them.
        let side = match entry.kind() {
            EntryKind::File => Side::File(entry.metadata),
            EntryKind::Directory => Side::Folder(entry.metadata),
            EntryKind::Symlink | EntryKind::Other => {
                let path = relative(entry.name.as_str());
                preview.kept.push(path.clone());
                if !options.ignore.ignores(&path, false) {
                    names.entry(entry.name.as_str().to_owned()).or_default().1 =
                        Some(Side::File(Metadata {
                            kind: EntryKind::Other,
                            ..entry.metadata
                        }));
                }
                continue;
            }
        };
        names.entry(entry.name.as_str().to_owned()).or_default().1 = Some(side);
    }
    let mut subfolders = Vec::new();
    for (name, sides) in names {
        let path = relative(&name);
        let is_folder = matches!(
            sides,
            (Some(Side::Folder(_)), _) | (None, Some(Side::Folder(_)))
        );
        if name.ends_with(".ferge-part") || options.ignore.ignores(&path, is_folder) {
            if sides.1.is_some() {
                preview.kept.push(path);
            }
            continue;
        }
        let sides = match sides {
            (Some(Side::File(source)), Some(Side::File(target)))
                if needs_exact_time(&source, &target) =>
            {
                // A listing that tells minutes or days only (FTP's LIST):
                // the file itself tells the time.
                let exact = match roots.target.stat(&join(roots.target_dir, &path)?).await {
                    Ok(exact) if exact.kind == EntryKind::File => exact,
                    _ => target,
                };
                (Some(Side::File(source)), Some(Side::File(exact)))
            }
            sides => sides,
        };
        subfolders.extend(decide(path, sides, options.mode, preview));
    }
    Ok(subfolders)
}

/// Adds what the sync does with `path`, which `sides` have, to
/// `preview`; returns the folder to compare next, if it is one.
fn decide(
    path: String,
    sides: (Option<Side>, Option<Side>),
    mode: SyncMode,
    preview: &mut SyncPreview,
) -> Option<Folder> {
    match sides {
        (Some(Side::File(source)), None) => {
            preview
                .items
                .push(item(path, SyncAction::New, Some(source), None));
        }
        (Some(Side::File(source)), Some(Side::File(target))) => {
            if target.kind == EntryKind::File {
                preview.target_files += 1;
            }
            if target.kind != EntryKind::File {
                // A link or something odd in the target: never written
                // through.
                preview.items.push(SyncItem {
                    kind: EntryKind::File,
                    ..item(path, SyncAction::Conflict, Some(source), Some(target))
                });
            } else if let Some(action) =
                file_action(&source, &target, mode, preview.target_keeps_times)
            {
                preview
                    .items
                    .push(item(path, action, Some(source), Some(target)));
            }
        }
        (None, Some(Side::File(target))) => {
            if target.kind == EntryKind::File {
                preview.target_files += 1;
                if mode == SyncMode::Mirror {
                    preview
                        .items
                        .push(item(path, SyncAction::Delete, None, Some(target)));
                }
            }
        }
        (Some(Side::Folder(_)), None) => {
            preview.folders.push(path.clone());
            return Some(Folder {
                relative: path,
                source: true,
                target: false,
            });
        }
        (Some(Side::Folder(_)), Some(Side::Folder(_))) => {
            return Some(Folder {
                relative: path,
                source: true,
                target: true,
            });
        }
        (None, Some(Side::Folder(target))) => {
            // Only listed to delete what is in it.
            if mode == SyncMode::Mirror {
                preview.items.push(SyncItem {
                    kind: EntryKind::Directory,
                    ..item(path.clone(), SyncAction::Delete, None, Some(target))
                });
                return Some(Folder {
                    relative: path,
                    source: false,
                    target: true,
                });
            }
        }
        (Some(source), Some(target)) => {
            let (Side::File(source) | Side::Folder(source)) = source;
            let (Side::File(target) | Side::Folder(target)) = target;
            preview.items.push(SyncItem {
                kind: source.kind,
                ..item(path, SyncAction::Conflict, Some(source), Some(target))
            });
        }
        (None, None) => {}
    }
    None
}

fn item(
    relative: String,
    action: SyncAction,
    source: Option<Metadata>,
    target: Option<Metadata>,
) -> SyncItem {
    SyncItem {
        relative,
        action,
        kind: EntryKind::File,
        source,
        target,
    }
}

/// Whether the target's time of a file may be cut to minutes or days by
/// its listing, and that alone makes the source look newer.
fn needs_exact_time(source: &Metadata, target: &Metadata) -> bool {
    let (Some(source_time), Some(target_time)) = (source.modified, target.modified) else {
        return false;
    };
    let whole_minute = target_time
        .duration_since(std::time::UNIX_EPOCH)
        .is_ok_and(|since| since.as_secs() % 60 == 0 && since.subsec_nanos() == 0);
    target.kind == EntryKind::File
        && source.size == target.size
        && whole_minute
        && compare_times(source_time, target_time) == std::cmp::Ordering::Greater
}

/// What to do with a file both sides have; `None` if they are the same.
/// A target newer with another size was changed there, if its times are
/// the files' own (`target_keeps_times`); where they tell when a file was
/// uploaded, another size just means changed.
fn file_action(
    source: &Metadata,
    target: &Metadata,
    mode: SyncMode,
    target_keeps_times: bool,
) -> Option<SyncAction> {
    let order = match (source.modified, target.modified) {
        (Some(source), Some(target)) => compare_times(source, target),
        // Without times, only the size tells.
        _ => std::cmp::Ordering::Equal,
    };
    match (source.size == target.size, order) {
        (true, std::cmp::Ordering::Greater)
        | (false, std::cmp::Ordering::Greater | std::cmp::Ordering::Equal) => {
            Some(SyncAction::Changed)
        }
        (true, _) => None,
        (false, std::cmp::Ordering::Less) if !target_keeps_times => Some(SyncAction::Changed),
        (false, std::cmp::Ordering::Less) => Some(match mode {
            SyncMode::Update => SyncAction::NewerInTarget,
            SyncMode::Mirror => SyncAction::ReplacesNewer,
        }),
    }
}

/// How `source` compares to `target`, equal within [`TOLERANCE`].
fn compare_times(source: SystemTime, target: SystemTime) -> std::cmp::Ordering {
    match source.duration_since(target) {
        Ok(later) if later > TOLERANCE => std::cmp::Ordering::Greater,
        Err(earlier) if earlier.duration() > TOLERANCE => std::cmp::Ordering::Less,
        Ok(_) | Err(_) => std::cmp::Ordering::Equal,
    }
}

#[cfg(test)]
mod tests;
