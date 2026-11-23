//! The dialog that creates or edits a favorite.

use std::path::PathBuf;

use crate::server_form::{self, Protocol};
use crate::style::{self, ControlSize, TypeScale as _};
use ferge_core::library::{BookmarkDraft, BookmarkId, FolderId, LibrarySnapshot};
use ferge_core::{Destination, RemotePath};
use gpui::prelude::FluentBuilder as _;
use gpui::{
    AppContext as _, ClickEvent, Context, Entity, EventEmitter, IntoElement, ParentElement as _,
    PathPromptOptions, Render, SharedString, Styled as _, Subscription, Window, div,
};
use gpui_component::button::{Button, ButtonVariants as _, DropdownButton};
use gpui_component::input::{Input, InputEvent, InputState};
use gpui_component::menu::PopupMenuItem;
use gpui_component::{ActiveTheme as _, h_flex, v_flex};

/// What the editor produced.
#[derive(Clone, Debug)]
pub(crate) enum EditorEvent {
    Save {
        id: Option<BookmarkId>,
        draft: BookmarkDraft,
    },
    Cancel,
}

impl EventEmitter<EditorEvent> for BookmarkEditor {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Server(Protocol),
    Local,
}

impl Kind {
    const CHOICES: [(Self, &'static str); 6] = [
        (Self::Server(Protocol::Sftp), "SFTP"),
        (Self::Server(Protocol::Ftp), "FTP"),
        (Self::Server(Protocol::Ftps), "FTPS"),
        (Self::Server(Protocol::S3), "S3"),
        (Self::Server(Protocol::WebDav), "WebDAV"),
        (Self::Local, "Local"),
    ];
}

pub(crate) struct BookmarkEditor {
    id: Option<BookmarkId>,
    kind: Kind,
    name: Entity<InputState>,
    host: Entity<InputState>,
    port: Entity<InputState>,
    user: Entity<InputState>,
    path: Entity<InputState>,
    /// S3 only.
    region: Entity<InputState>,
    key: Entity<InputState>,
    folder: Option<FolderId>,
    /// Every folder with its full path, for the folder menu.
    folders: Vec<(FolderId, SharedString)>,
    error: Option<SharedString>,
    _submits: Vec<Subscription>,
}

impl BookmarkEditor {
    /// Opens the editor for `draft`; `id` is set when editing an existing favorite.
    pub(crate) fn new(
        id: Option<BookmarkId>,
        draft: &BookmarkDraft,
        library: &LibrarySnapshot,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let field = |placeholder: &'static str,
                     value: String,
                     window: &mut Window,
                     cx: &mut Context<Self>| {
            cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder(placeholder)
                    .default_value(value)
            })
        };
        let kind = Protocol::of(&draft.destination).map_or(Kind::Local, Kind::Server);
        let [host, port, user, path, region] = server_form::fields(&draft.destination);
        let hints = match kind {
            Kind::Server(protocol) => protocol,
            Kind::Local => Protocol::Sftp,
        };
        let name = field("Defaults to the host", draft.name.clone(), window, cx);
        let host = field(hints.host_hint(), host, window, cx);
        let port = field(hints.port_hint(), port, window, cx);
        let user = field(hints.user_hint(), user, window, cx);
        let path = field(path_hint(kind), path, window, cx);
        let region = field("Automatic", region, window, cx);
        let key = field(
            "From ssh_config and the SSH agent",
            draft
                .identity_file
                .as_ref()
                .map(|path| path.display().to_string())
                .unwrap_or_default(),
            window,
            cx,
        );
        let mut submits = [&name, &host, &port, &user, &path, &region, &key]
            .into_iter()
            .map(|input| {
                cx.subscribe_in(input, window, |this, _, event: &InputEvent, _, cx| {
                    if let InputEvent::PressEnter { .. } = event {
                        this.save(cx);
                    }
                })
            })
            .collect::<Vec<_>>();
        submits.push(cx.subscribe_in(
            &host,
            window,
            |this, host, event: &InputEvent, window, cx| {
                // An address typed with a scheme picks the protocol.
                let named = server_form::named_protocol(&host.read(cx).value());
                if let InputEvent::Change = event
                    && let Kind::Server(chosen) = this.kind
                    && let Some(protocol) = named.filter(|protocol| *protocol != chosen)
                {
                    this.choose(Kind::Server(protocol), window, cx);
                    cx.notify();
                }
            },
        ));
        let folders = library
            .folders
            .iter()
            .map(|folder| (folder.id, library.folder_path(folder.id).into()))
            .collect::<Vec<(FolderId, SharedString)>>();
        let mut folders = folders;
        folders.sort_by_key(|(_, path)| path.to_lowercase());
        let first = if kind != Kind::Local && draft.name.is_empty() {
            &host
        } else {
            &name
        };
        first.update(cx, |input, cx| input.focus(window, cx));
        Self {
            id,
            kind,
            name,
            host,
            port,
            user,
            path,
            region,
            key,
            folder: draft.folder,
            folders,
            error: None,
            _submits: submits,
        }
    }

    /// Switches the kind of favorite; the hints follow the protocol.
    fn choose(&mut self, kind: Kind, window: &mut Window, cx: &mut Context<Self>) {
        self.kind = kind;
        if let Kind::Server(protocol) = kind {
            for (input, hint) in [
                (&self.host, protocol.host_hint()),
                (&self.port, protocol.port_hint()),
                (&self.user, protocol.user_hint()),
            ] {
                input.update(cx, |input, cx| input.set_placeholder(hint, window, cx));
            }
        }
        self.path.update(cx, |input, cx| {
            input.set_placeholder(path_hint(kind), window, cx);
        });
    }

    pub(crate) fn cancel(cx: &mut Context<Self>) {
        cx.emit(EditorEvent::Cancel);
    }

    fn save(&mut self, cx: &mut Context<Self>) {
        match self.draft(cx) {
            Ok(draft) => cx.emit(EditorEvent::Save { id: self.id, draft }),
            Err(error) => {
                self.error = Some(error.into());
                cx.notify();
            }
        }
    }

    fn draft(&self, cx: &Context<Self>) -> Result<BookmarkDraft, String> {
        let text = |input: &Entity<InputState>| input.read(cx).value().trim().to_owned();
        let path = text(&self.path);
        let (destination, identity_file) = match self.kind {
            Kind::Local => {
                let path = if path.is_empty() {
                    None
                } else {
                    Some(
                        RemotePath::parse(&path)
                            .map_err(|_| "The directory must be an absolute path like /srv/www.")?,
                    )
                };
                (Destination::Local { path }, None)
            }
            Kind::Server(protocol) => {
                let host = text(&self.host);
                if host.is_empty() {
                    return Err("Enter the server's host name or address.".into());
                }
                let region = match protocol {
                    Protocol::S3 => text(&self.region),
                    _ => String::new(),
                };
                let destination = server_form::destination(
                    protocol,
                    server_form::Fields {
                        server: &host,
                        port: &text(&self.port),
                        user: &text(&self.user),
                        path: &path,
                        region: &region,
                    },
                )?;
                let key = text(&self.key);
                let key =
                    (protocol == Protocol::Sftp && !key.is_empty()).then(|| expand_home(&key));
                if let Some(key) = &key
                    && !key.is_absolute()
                {
                    return Err("The key file must be an absolute path.".into());
                }
                (destination, key)
            }
        };
        let mut name = text(&self.name);
        if name.is_empty() {
            name = match &destination {
                Destination::Sftp(target) => target.host.clone(),
                Destination::Ftp(target) => target.host.clone(),
                Destination::S3(target) => target.bucket().unwrap_or(&target.host).to_owned(),
                Destination::WebDav(target) => target.host.clone(),
                Destination::Local { path } => path
                    .as_ref()
                    .and_then(|path| path.file_name().map(str::to_owned))
                    .unwrap_or_else(|| "Local files".to_owned()),
            };
        }
        Ok(BookmarkDraft {
            folder: self.folder,
            name,
            destination,
            identity_file,
        })
    }

    fn browse_key(window: &mut Window, cx: &mut Context<Self>) {
        let picked = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Choose a private key".into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(paths))) = picked.await else {
                return;
            };
            let Some(path) = paths.into_iter().next() else {
                return;
            };
            let _ = this.update_in(cx, |editor, window, cx| {
                editor.key.update(cx, |input, cx| {
                    input.set_value(path.display().to_string(), window, cx);
                });
            });
        })
        .detach();
    }

    fn folder_label(&self) -> SharedString {
        self.folder
            .and_then(|id| self.folders.iter().find(|(folder, _)| *folder == id))
            .map_or_else(|| "No folder".into(), |(_, path)| path.clone())
    }

    fn render_folder_menu(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let this = cx.entity().downgrade();
        let folders = self.folders.clone();
        let current = self.folder;
        DropdownButton::new("folder")
            .button(Button::new("folder-label").label(self.folder_label()))
            .dropdown_menu(move |menu, _, _| {
                let pick = |folder: Option<FolderId>| {
                    let this = this.clone();
                    move |_: &ClickEvent, _: &mut Window, cx: &mut gpui::App| {
                        let _ = this.update(cx, |editor: &mut Self, cx| {
                            editor.folder = folder;
                            cx.notify();
                        });
                    }
                };
                let mut menu = menu.item(
                    PopupMenuItem::new("No folder")
                        .checked(current.is_none())
                        .on_click(pick(None)),
                );
                for (id, path) in &folders {
                    menu = menu.item(
                        PopupMenuItem::new(path.clone())
                            .checked(current == Some(*id))
                            .on_click(pick(Some(*id))),
                    );
                }
                menu
            })
    }
    /// The fields of a server favorite; they follow the protocol.
    fn render_server_fields(&self, cx: &mut Context<Self>) -> gpui::Div {
        let muted = cx.theme().muted_foreground;
        let label = |text: &'static str| div().text_small().text_color(muted).child(text);
        let field = |text: &'static str, input: &Entity<InputState>| {
            v_flex()
                .flex_1()
                .gap_1()
                .child(label(text))
                .child(Input::new(input))
        };
        let kind = self.kind;
        let protocol = match kind {
            Kind::Server(protocol) => protocol,
            Kind::Local => Protocol::Sftp,
        };
        v_flex()
            .gap_3()
            .child(
                h_flex()
                    .gap_3()
                    .child(field(protocol.host_label(), &self.host))
                    .child(div().w(style::em(6.5)).child(field("Port", &self.port))),
            )
            .child(
                h_flex()
                    .gap_3()
                    .child(field(protocol.user_label(), &self.user))
                    .when(kind == Kind::Server(Protocol::S3), |this| {
                        this.child(div().w(style::em(10.)).child(field("Region", &self.region)))
                    }),
            )
            .when(kind == Kind::Server(Protocol::Sftp), |this| {
                this.child(
                    v_flex().gap_1().child(label("Private key")).child(
                        h_flex()
                            .gap_2()
                            .child(div().flex_1().child(Input::new(&self.key)))
                            .child(Button::new("browse-key").label("Browse…").on_click(
                                cx.listener(|_, _: &ClickEvent, window, cx| {
                                    Self::browse_key(window, cx);
                                }),
                            )),
                    ),
                )
            })
    }
}

impl Render for BookmarkEditor {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let folder_menu = self.render_folder_menu(cx);
        let theme = cx.theme();
        let (muted, danger) = (theme.muted_foreground, theme.danger);
        let label = |text: &'static str| div().text_small().text_color(muted).child(text);
        let field = |text: &'static str, input: &Entity<InputState>| {
            v_flex()
                .flex_1()
                .gap_1()
                .child(label(text))
                .child(Input::new(input))
        };
        let kind = self.kind;
        let server_fields = self.render_server_fields(cx);
        v_flex()
            .gap_3()
            .child(div().text_title().child(if self.id.is_some() {
                "Edit favorite"
            } else {
                "New favorite"
            }))
            .child(style::segmented(
                "kind",
                ControlSize::Regular,
                &Kind::CHOICES.map(|(kind, label)| (kind, label.into())),
                kind,
                {
                    let this = cx.entity().downgrade();
                    move |kind, window, cx| {
                        let _ = this.update(cx, |editor: &mut Self, cx| {
                            editor.choose(kind, window, cx);
                            cx.notify();
                        });
                    }
                },
                cx,
            ))
            .child(field("Name", &self.name))
            .when(kind != Kind::Local, |this| this.child(server_fields))
            .child(field(
                match kind {
                    Kind::Server(Protocol::S3) => "Bucket and folder",
                    _ => "Directory",
                },
                &self.path,
            ))
            .child(
                v_flex()
                    .gap_1()
                    .child(label("Folder"))
                    .child(h_flex().child(folder_menu)),
            )
            .children(
                self.error
                    .clone()
                    .map(|error| div().text_body().text_color(danger).child(error)),
            )
            .child(
                h_flex()
                    .gap_2()
                    .justify_end()
                    .child(
                        Button::new("editor-cancel")
                            .label("Cancel")
                            .on_click(cx.listener(|_, _: &ClickEvent, _, cx| Self::cancel(cx))),
                    )
                    .child(
                        Button::new("editor-save")
                            .primary()
                            .label("Save")
                            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.save(cx))),
                    ),
            )
    }
}

/// The hint in the directory field.
fn path_hint(kind: Kind) -> &'static str {
    match kind {
        Kind::Server(protocol @ (Protocol::S3 | Protocol::WebDav)) => protocol.path_hint(),
        _ => "Login or home directory",
    }
}

/// Expands a leading `~/` to the home directory.
fn expand_home(path: &str) -> PathBuf {
    match (path.strip_prefix("~/"), dirs::home_dir()) {
        (Some(rest), Some(home)) => home.join(rest),
        _ => PathBuf::from(path),
    }
}
