//! Whether destinations are free, from one listing of their folder instead
//! of a question per file: many small files into one folder on a server
//! otherwise cost a round trip each (on S3 two requests) before a single
//! byte moves.
//!
//! A listing only ever says "free": a name it shows is checked file by file
//! as before, so that a conflict is asked about with what is there now. A
//! file that appears after the listing is caught when it is written (the
//! write or the final rename refuses to replace it), and that file is
//! checked one by one then (see [`TargetListings::take_vouched`]).

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, PoisonError};

use futures::StreamExt as _;
use tokio::sync::OnceCell;

use super::plan::Plan;
use crate::path::RemotePath;
use crate::remote::Remote;

/// Files going into a folder from which on it is listed.
const MANY: usize = 16;

/// Entries per file going there that a listing may have before it is given
/// up as larger than the work (a few files into a huge folder).
const ENTRIES_PER_FILE: usize = 50;

type Names = Arc<OnceCell<Option<HashSet<String>>>>;

#[derive(Debug, Default)]
pub(super) struct TargetListings {
    /// Files still to copy, by the folder they go into.
    counts: HashMap<RemotePath, usize>,
    folders: Mutex<HashMap<RemotePath, Names>>,
    /// Files whose destination a listing called free.
    vouched: Mutex<HashSet<usize>>,
}

impl TargetListings {
    /// For the files of `plan` at `pending`, going to `target`. Nothing is
    /// listed for this computer, where asking per file is cheap.
    pub(super) fn new(plan: &Plan, pending: &[usize], target: &dyn Remote) -> Self {
        let mut counts = HashMap::new();
        if !target.is_local() {
            for &index in pending {
                if let Some(parent) = plan.files[index].target.parent() {
                    *counts.entry(parent).or_insert(0) += 1;
                }
            }
        }
        Self {
            counts,
            ..Self::default()
        }
    }

    /// Whether `path`, the destination of file `index`, is free as the
    /// listing of its folder says. `false` if the folder is not listed
    /// (few files go there, it is too large, listing failed) or has the
    /// name: then it is asked about the file itself.
    pub(super) async fn is_free(
        &self,
        target: &dyn Remote,
        index: usize,
        path: &RemotePath,
    ) -> bool {
        let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
            return false;
        };
        let count = self.counts.get(&parent).copied().unwrap_or(0);
        if count < MANY {
            return false;
        }
        let cell = Arc::clone(
            self.folders
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .entry(parent.clone())
                .or_default(),
        );
        let most = count.saturating_mul(ENTRIES_PER_FILE).max(1_000);
        let names = cell.get_or_init(|| names(target, &parent, most)).await;
        let free = names.as_ref().is_some_and(|names| !names.contains(name));
        if free {
            self.vouched
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(index);
        }
        free
    }

    /// Whether file `index`'s destination was called free by a listing
    /// (and forgets it): then a refusal to replace means the listing was
    /// out of date, and the file is to be checked by itself.
    pub(super) fn take_vouched(&self, index: usize) -> bool {
        self.vouched
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&index)
    }
}

/// The names in `folder`; `None` if it cannot be listed or has more than
/// `most` entries.
async fn names(target: &dyn Remote, folder: &RemotePath, most: usize) -> Option<HashSet<String>> {
    let mut names = HashSet::new();
    let mut listing = target.list(folder);
    while let Some(chunk) = listing.next().await {
        for entry in chunk.ok()? {
            names.insert(entry.name.as_str().to_owned());
        }
        if names.len() > most {
            return None;
        }
    }
    Some(names)
}
