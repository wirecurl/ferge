//! The sync dialog: what to sync where and how, the comparison (a dry run
//! that changes nothing), its preview, and the start of the sync as a
//! transfer. See PLAN.md, phase 5.

use std::sync::Arc;

use ferge_core::sync::{IgnoreRules, SyncAction, SyncMode, SyncOptions, SyncPreview};
use ferge_core::{Remote, RemotePath};
use gpui::prelude::FluentBuilder as _;
use gpui::{
    AppContext as _, ClickEvent, Context, Entity, EventEmitter, InteractiveElement as _,
    IntoElement, ParentElement as _, Render, SharedString, StatefulInteractiveElement as _,
    Styled as _, Task, Window, div,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::checkbox::Checkbox;
use gpui_component::input::{Textarea, TextareaState};
use gpui_component::{ActiveTheme as _, Disableable as _, IconName, h_flex, v_flex};

use crate::appearance::Appearance;
use crate::format;
use crate::runtime;
use crate::style::{self, ControlSize, IconButton, TypeScale as _};

/// What ferge suggests ignoring before anything was chosen.
const SUGGESTED_IGNORE: &str = ".DS_Store\nThumbs.db\ndesktop.ini";

/// Paths a list of the preview shows at most.
const LISTED: usize = 200;

/// One side of a sync.
#[derive(Clone)]
pub(crate) struct Side {
    pub(crate) remote: Arc<dyn Remote>,
    pub(crate) path: RemotePath,
    pub(crate) label: String,
}

/// What the dialog asks the workspace for.
pub(crate) enum SyncEvent {
    /// Start syncing as `preview` shows.
    Start {
        source: Arc<dyn Remote>,
        target: Arc<dyn Remote>,
        preview: Arc<SyncPreview>,
    },
    Close,
}

enum Stage {
    Setup,
    /// The comparison runs on the I/O runtime; `abort` stops it.
    Comparing {
        abort: tokio::task::AbortHandle,
        _task: Task<()>,
    },
    Preview(Arc<SyncPreview>),
    Failed(SharedString),
}

pub(crate) struct SyncDialog {
    source: Side,
    target: Side,
    mode: SyncMode,
    ignore: Entity<TextareaState>,
    stage: Stage,
    /// The list of the preview that is open.
    open: Option<SyncAction>,
    /// Deleting most of the target was confirmed.
    confirmed: bool,
}

impl EventEmitter<SyncEvent> for SyncDialog {}

impl SyncDialog {
    pub(crate) fn new(
        source: Side,
        target: Side,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let remembered = cx
            .try_global::<Appearance>()
            .and_then(|appearance| appearance.settings().sync.ignore.clone())
            .unwrap_or_else(|| SUGGESTED_IGNORE.to_owned());
        let ignore = cx.new(|cx| {
            TextareaState::new(window, cx)
                .placeholder("Patterns to leave alone, one per line, such as *.tmp")
                .default_value(remembered)
        });
        Self {
            source,
            target,
            mode: SyncMode::Update,
            ignore,
            stage: Stage::Setup,
            open: None,
            confirmed: false,
        }
    }

    fn swap(&mut self, cx: &mut Context<Self>) {
        std::mem::swap(&mut self.source, &mut self.target);
        self.stage = Stage::Setup;
        cx.notify();
    }

    /// Compares the two sides on the I/O runtime; changes nothing.
    fn compare(&mut self, cx: &mut Context<Self>) {
        let patterns = self.ignore.read(cx).value().to_string();
        // The patterns used last are what the dialog starts with next time.
        let remembered = cx
            .try_global::<Appearance>()
            .and_then(|appearance| appearance.settings().sync.ignore.clone());
        if remembered.as_deref() != Some(patterns.as_str()) && cx.has_global::<Appearance>() {
            Appearance::change(
                ferge_core::settings::Change::SyncIgnore(Some(patterns.clone())),
                cx,
            );
        }
        let options = SyncOptions {
            mode: self.mode,
            ignore: IgnoreRules::parse(&patterns),
        };
        let (source, target) = (self.source.clone(), self.target.clone());
        let comparing = runtime::spawn(cx, async move {
            ferge_core::sync::compare(
                source.remote,
                &source.path,
                target.remote,
                &target.path,
                &options,
            )
            .await
        });
        let comparing_abort = comparing.abort_handle();
        let task = cx.spawn(async move |this, cx| {
            let result = comparing.await;
            let _ = this.update(cx, |dialog, cx| {
                dialog.stage = match result {
                    Ok(Ok(preview)) => Stage::Preview(Arc::new(preview)),
                    Ok(Err(error)) => Stage::Failed(error.to_string().into()),
                    Err(error) if error.is_cancelled() => return,
                    Err(error) => Stage::Failed(error.to_string().into()),
                };
                dialog.open = None;
                dialog.confirmed = false;
                cx.notify();
            });
        });
        self.stage = Stage::Comparing {
            abort: comparing_abort,
            _task: task,
        };
        cx.notify();
    }

    /// Back to the choices, stopping a comparison that runs.
    fn back(&mut self, cx: &mut Context<Self>) {
        self.stop_comparing();
        self.stage = Stage::Setup;
        cx.notify();
    }

    fn start(&mut self, cx: &mut Context<Self>) {
        if let Stage::Preview(preview) = &self.stage {
            cx.emit(SyncEvent::Start {
                source: Arc::clone(&self.source.remote),
                target: Arc::clone(&self.target.remote),
                preview: Arc::clone(preview),
            });
        }
    }

    /// What Enter does: compare, start what the preview shows, or go back
    /// after a failure.
    pub(crate) fn confirm(&mut self, cx: &mut Context<Self>) {
        match &self.stage {
            Stage::Setup => self.compare(cx),
            Stage::Preview(preview) if Self::can_start(preview, self.confirmed) => self.start(cx),
            Stage::Failed(_) => self.back(cx),
            Stage::Preview(_) | Stage::Comparing { .. } => {}
        }
    }

    /// Whether the preview has something to do, and deleting most of the
    /// target was confirmed where it asks for that.
    fn can_start(preview: &SyncPreview, confirmed: bool) -> bool {
        !preview.is_empty() && (!preview.deletes_much() || confirmed)
    }

    /// Closes the dialog, stopping a comparison that runs.
    pub(crate) fn close(&mut self, cx: &mut Context<Self>) {
        self.stop_comparing();
        cx.emit(SyncEvent::Close);
    }

    fn stop_comparing(&self) {
        if let Stage::Comparing { abort, .. } = &self.stage {
            abort.abort();
        }
    }

    fn render_sides(&self, cx: &mut Context<Self>) -> gpui::Div {
        let muted = cx.theme().muted_foreground;
        let side = |label: &'static str, side: &Side| {
            h_flex()
                .gap_2()
                .min_w_0()
                .child(
                    div()
                        .w(style::em(3.))
                        .text_small()
                        .text_color(muted)
                        .child(label),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_body()
                        .child(format!("{}  {}", side.label, side.path)),
                )
        };
        let editable = !matches!(self.stage, Stage::Comparing { .. });
        h_flex()
            .gap_2()
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_1()
                    .child(side("From", &self.source))
                    .child(side("To", &self.target)),
            )
            .when(editable, |this| {
                this.child(
                    IconButton::new("sync-swap", gpui_component_assets::IconName::ArrowUpDown)
                        .size(ControlSize::Compact)
                        .tooltip("Swap source and target")
                        .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.swap(cx))),
                )
            })
    }

    fn render_setup(&self, cx: &mut Context<Self>) -> gpui::Div {
        let muted = cx.theme().muted_foreground;
        let note = match self.mode {
            SyncMode::Update => "Copies new and changed files to the target. Deletes nothing.",
            SyncMode::Mirror => {
                "Makes the target like the source: copies, and deletes in the target what the \
                 source does not have."
            }
        };
        v_flex()
            .gap_3()
            .child(
                v_flex()
                    .gap_1()
                    .child(style::segmented(
                        "sync-mode",
                        ControlSize::Regular,
                        &[
                            (SyncMode::Update, "Update".into()),
                            (SyncMode::Mirror, "Mirror".into()),
                        ],
                        self.mode,
                        {
                            let this = cx.entity().downgrade();
                            move |mode, _, cx| {
                                let _ = this.update(cx, |dialog: &mut Self, cx| {
                                    dialog.mode = mode;
                                    cx.notify();
                                });
                            }
                        },
                        cx,
                    ))
                    .child(div().text_small().text_color(muted).child(note)),
            )
            .child(
                v_flex()
                    .gap_1()
                    .child(
                        div()
                            .text_small()
                            .text_color(muted)
                            .child("Ignore (as in .gitignore: *.tmp, node_modules/, /build)"),
                    )
                    .child(Textarea::new(&self.ignore).h(style::em(5.5))),
            )
            .child(
                h_flex()
                    .gap_2()
                    .justify_end()
                    .child(
                        Button::new("sync-cancel")
                            .label("Cancel")
                            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.close(cx))),
                    )
                    .child(
                        Button::new("sync-compare")
                            .primary()
                            .label("Compare")
                            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.compare(cx))),
                    ),
            )
    }

    /// A row per action of the preview, with its list when open.
    fn render_rows(&self, preview: &SyncPreview, cx: &mut Context<Self>) -> Vec<gpui::Div> {
        let muted = cx.theme().muted_foreground;
        let mut rows = Vec::new();
        for (action, label) in [
            (SyncAction::New, "New"),
            (SyncAction::Changed, "Changed"),
            (
                SyncAction::ReplacesNewer,
                "Replaces newer files in the target",
            ),
            (SyncAction::NewerInTarget, "Newer in the target, left alone"),
            (SyncAction::Delete, "Deleted in the target"),
            (
                SyncAction::Conflict,
                "File and folder of one name, left alone",
            ),
        ] {
            let items: Vec<_> = preview
                .items
                .iter()
                .filter(|item| item.action == action)
                .collect();
            if items.is_empty() {
                continue;
            }
            let bytes: u64 = items.iter().map(|item| item.bytes()).sum();
            let open = self.open == Some(action);
            let summary = if bytes > 0 {
                format!("{} · {}", format::count(items.len()), format::size(bytes))
            } else {
                format::count(items.len())
            };
            rows.push(
                v_flex()
                    .child(
                        h_flex()
                            .id(SharedString::from(format!("sync-row-{action:?}")))
                            .px_3()
                            .py_2()
                            .gap_2()
                            .cursor_pointer()
                            .child(
                                gpui_component::Icon::new(if open {
                                    IconName::ChevronDown
                                } else {
                                    IconName::ChevronRight
                                })
                                .size(style::em(1.))
                                .text_color(muted),
                            )
                            .child(div().flex_1().text_body().child(label))
                            .child(div().text_body().text_color(muted).child(summary))
                            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                                this.open = if this.open == Some(action) {
                                    None
                                } else {
                                    Some(action)
                                };
                                cx.notify();
                            })),
                    )
                    .when(open, |this| {
                        let shown = items.iter().take(LISTED).map(|item| {
                            div()
                                .pl(style::em(2.5))
                                .pr_3()
                                .text_small()
                                .text_color(muted)
                                .truncate()
                                .child(item.relative.clone())
                        });
                        let more = items.len().saturating_sub(LISTED);
                        this.pb_2().children(shown).when(more > 0, |this| {
                            this.child(
                                div()
                                    .pl(style::em(2.5))
                                    .text_small()
                                    .text_color(muted)
                                    .child(format!("… and {} more", format::count(more))),
                            )
                        })
                    }),
            );
        }
        rows
    }

    fn render_preview(&self, preview: &SyncPreview, cx: &mut Context<Self>) -> gpui::Div {
        let rows = self.render_rows(preview, cx);
        let theme = cx.theme();
        let (muted, danger) = (theme.muted_foreground, theme.danger);
        let folders = preview
            .folders
            .iter()
            .filter(|folder| !folder.is_empty())
            .count();
        let nothing = preview.is_empty();
        let asks = preview.deletes_much();
        let can_start = Self::can_start(preview, self.confirmed);
        v_flex()
            .gap_3()
            .when(nothing, |this| {
                this.child(
                    div()
                        .text_body()
                        .child("Nothing to do: the target is in sync."),
                )
            })
            .when(!rows.is_empty(), |this| {
                this.child(
                    div()
                        .id("sync-preview")
                        .max_h(style::em(22.))
                        .overflow_y_scroll()
                        .child(style::group(cx).children(rows)),
                )
            })
            .when(folders > 0, |this| {
                this.child(div().text_small().text_color(muted).child(if folders == 1 {
                    "1 new folder".to_owned()
                } else {
                    format!("{} new folders", format::count(folders))
                }))
            })
            .children(
                preview
                    .problems
                    .iter()
                    .take(5)
                    .map(|problem| div().text_small().text_color(muted).child(problem.clone())),
            )
            .when(asks, |this| {
                let deleted = preview.deleted_files();
                this.child(
                    v_flex()
                        .gap_1()
                        .child(div().text_body().text_color(danger).child(format!(
                            "This deletes {} of the {} files in the target.",
                            format::count(deleted),
                            format::count(preview.target_files)
                        )))
                        .child(
                            Checkbox::new("sync-confirm")
                                .label("Delete them")
                                .checked(self.confirmed)
                                .on_click(cx.listener(|this, checked: &bool, _, cx| {
                                    this.confirmed = *checked;
                                    cx.notify();
                                })),
                        ),
                )
            })
            .child(
                h_flex()
                    .gap_2()
                    .justify_end()
                    .child(
                        Button::new("sync-back")
                            .label("Back")
                            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.back(cx))),
                    )
                    .child(
                        Button::new("sync-start")
                            .primary()
                            .label(match preview.mode {
                                SyncMode::Update => "Update",
                                SyncMode::Mirror => "Mirror",
                            })
                            .disabled(!can_start)
                            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.start(cx))),
                    ),
            )
    }
}

impl Drop for SyncDialog {
    fn drop(&mut self) {
        // A comparison nobody waits for any more stops its listings.
        self.stop_comparing();
    }
}

impl Render for SyncDialog {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let (muted, danger) = (theme.muted_foreground, theme.danger);
        let body = match &self.stage {
            Stage::Setup => self.render_setup(cx),
            Stage::Comparing { .. } => v_flex()
                .gap_3()
                .child(div().text_body().text_color(muted).child("Comparing…"))
                .child(
                    h_flex().justify_end().child(
                        Button::new("sync-stop")
                            .label("Stop")
                            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.back(cx))),
                    ),
                ),
            Stage::Preview(preview) => {
                let preview = Arc::clone(preview);
                self.render_preview(&preview, cx)
            }
            Stage::Failed(error) => v_flex()
                .gap_3()
                .child(div().text_body().text_color(danger).child(error.clone()))
                .child(
                    h_flex().justify_end().child(
                        Button::new("sync-back")
                            .label("Back")
                            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.back(cx))),
                    ),
                ),
        };
        v_flex()
            .gap_3()
            .child(div().text_title().child("Sync folders"))
            .child(self.render_sides(cx))
            .child(body)
    }
}
