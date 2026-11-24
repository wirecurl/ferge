//! Editing files in a program of this computer: files of servers through
//! [`ferge_core::edit`] (a copy that is uploaded on every save), files of
//! this computer directly.
//!
//! The sessions live in a GPUI global next to the transfer queue, so that
//! any file list can start one and the transfer panel can show them.

use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use ferge_core::edit::{self, EditConflict, EditId, EditQuestions, EditSnapshot, Editing};
use ferge_core::{Remote, RemotePath};
use futures::channel::mpsc;
use gpui::{App, Global};

use crate::appearance::Appearance;
use crate::prompts::{Prompter, TaggedPrompt};
use crate::runtime;

/// Which program opens a file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Program {
    /// The editor from the settings, or the desktop's editor for text.
    Editor,
    /// One the user picks in the system's chooser.
    Chosen,
}

/// The editing sessions of the window.
pub(crate) struct Edits {
    editing: Editing,
    prompter: Prompter,
}

impl Global for Edits {}

/// Asks about files changed on the server in a dialog.
#[derive(Debug)]
struct DialogQuestions {
    prompter: Prompter,
}

#[async_trait]
impl EditQuestions for DialogQuestions {
    async fn replace_changed(&self, conflict: EditConflict) -> bool {
        self.prompter.edit_conflict(conflict).await
    }
}

impl Edits {
    /// Creates the sessions' home; questions go through `prompts`. Returns
    /// the sessions' changes. `ephemeral` (benchmarks) keeps the copies in a
    /// temporary folder of this process.
    pub(crate) fn install(
        prompts: mpsc::UnboundedSender<TaggedPrompt>,
        ephemeral: bool,
        cx: &mut App,
    ) -> tokio::sync::mpsc::UnboundedReceiver<EditId> {
        let dir = if ephemeral {
            std::env::temp_dir().join(format!("ferge-edit-{}", std::process::id()))
        } else {
            dirs::cache_dir()
                .unwrap_or_else(std::env::temp_dir)
                .join("ferge")
                .join("edit")
        };
        if !ephemeral {
            // What earlier runs left; disk I/O, not on the UI thread.
            let leftovers = dir.clone();
            runtime::spawn(cx, async move { edit::clean_up(&leftovers).await });
        }
        let prompter = Prompter::new(prompts, None);
        let questions = Arc::new(DialogQuestions {
            prompter: prompter.clone(),
        });
        let (editing, events) = Editing::new(dir, questions);
        cx.set_global(Self { editing, prompter });
        Self::follow_settings(cx);
        cx.observe_global::<Appearance>(Self::follow_settings)
            .detach();
        events
    }

    fn follow_settings(cx: &mut App) {
        let check = cx
            .try_global::<Appearance>()
            .is_none_or(|appearance| appearance.settings().edit.check_conflicts);
        cx.global::<Self>().editing.set_check_conflicts(check);
    }

    /// The core's sessions, e.g. to end those of a closing connection.
    pub(crate) fn editing(cx: &App) -> Editing {
        cx.global::<Self>().editing.clone()
    }

    pub(crate) fn snapshot(cx: &App) -> Vec<EditSnapshot> {
        cx.try_global::<Self>()
            .map(|edits| edits.editing.snapshot())
            .unwrap_or_default()
    }

    /// Opens `path` of `remote` in the editor: directly on this computer,
    /// else as a copy that goes back to the server on every save. Problems
    /// are shown as notifications.
    pub(crate) fn open(remote: Arc<dyn Remote>, path: RemotePath, cx: &App) {
        Self::start(remote, path, Program::Editor, cx);
    }

    /// Like [`Edits::open`], in a program the user picks in the system's
    /// chooser.
    pub(crate) fn open_with(remote: Arc<dyn Remote>, path: RemotePath, cx: &App) {
        Self::start(remote, path, Program::Chosen, cx);
    }

    fn start(remote: Arc<dyn Remote>, path: RemotePath, program: Program, cx: &App) {
        let edits = cx.global::<Self>();
        let (editing, prompter) = (edits.editing.clone(), edits.prompter.clone());
        let editor = cx
            .try_global::<Appearance>()
            .and_then(|appearance| appearance.settings().edit.editor.clone());
        runtime::spawn(cx, async move {
            let name = crate::format::shown(path.file_name().unwrap_or(path.as_str()));
            let local = if remote.is_local() {
                PathBuf::from(path.as_str())
            } else {
                match editing.open(remote, path).await {
                    Ok(local) => local,
                    Err(error) => {
                        prompter.notice(format!("Could not open {name} for editing: {error}"));
                        return;
                    }
                }
            };
            let opened = match program {
                Program::Editor => edit::editor::open(local, editor)
                    .await
                    .map_err(|error| error.to_string()),
                Program::Chosen => edit::open_with::open_with(local)
                    .await
                    .map_err(|error| error.to_string()),
            };
            if let Err(error) = opened {
                prompter.notice(format!("Could not open {name}: {error}"));
            }
        });
    }

    /// Opens the copy of a session in the editor again.
    pub(crate) fn reopen(snapshot: &EditSnapshot, cx: &App) {
        let prompter = cx.global::<Self>().prompter.clone();
        let editor = cx
            .try_global::<Appearance>()
            .and_then(|appearance| appearance.settings().edit.editor.clone());
        let (local, name) = (snapshot.local.clone(), snapshot.name.clone());
        runtime::spawn(cx, async move {
            if let Err(error) = edit::editor::open(local, editor).await {
                prompter.notice(format!(
                    "Could not open {} in an editor: {error}",
                    crate::format::shown(&name)
                ));
            }
        });
    }

    pub(crate) fn retry(id: EditId, cx: &App) {
        cx.global::<Self>().editing.retry(id);
    }

    pub(crate) fn end(id: EditId, cx: &App) {
        cx.global::<Self>().editing.end(id);
    }
}
