//! The server panel of a pane: saved servers in folders, the hosts from
//! `~/.ssh/config`, recent connections and this computer, plus a Quick
//! Connect form. Double-clicking a server connects this pane.

use std::collections::HashSet;
use std::time::SystemTime;

use ferge_core::library::{BookmarkId, FolderId};
use ferge_core::{Destination, SftpTarget};
use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, App, AppContext as _, ClickEvent, Context, ElementId, Entity,
    InteractiveElement as _, IntoElement, ParentElement as _, SharedString,
    StatefulInteractiveElement as _, Styled as _, Subscription, Window, div,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::checkbox::Checkbox;
use gpui_component::input::{Input, InputEvent, InputState};
use gpui_component::menu::{ContextMenuExt as _, PopupMenuItem};
use gpui_component::{ActiveTheme as _, Icon, IconName, h_flex, v_flex};
use secrecy::SecretString;

use super::{ConnectRequest, Session, SessionEvent};
use crate::server_form::{self, Protocol};
use crate::style::{self, ControlSize, Palette as _, TypeScale as _, em};

/// Something in the server panel that needs one of the window's dialogs.
#[derive(Clone, Debug)]
pub(crate) enum LibraryAction {
    /// Create a favorite, prefilled with `destination` if given.
    NewFavorite {
        folder: Option<FolderId>,
        destination: Option<Destination>,
    },
    EditFavorite(BookmarkId),
    DuplicateFavorite(BookmarkId),
    DeleteFavorite(BookmarkId),
    NewFolder {
        parent: Option<FolderId>,
    },
    RenameFolder(FolderId),
    DeleteFolder(FolderId),
    ClearHistory,
    ForgetRecent(Destination),
}

/// Which part of the panel is shown.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Tab {
    Servers,
    QuickConnect,
}

/// A row that can be selected in the server list.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Row {
    Favorite(BookmarkId),
    Host(SharedString),
    Recent(usize, Destination),
    Local,
}

/// Indentation per folder level, in rem.
const INDENT: f32 = 1.25;

/// Recent connections listed.
const RECENT_SHOWN: usize = 8;

pub(super) struct ServerPanel {
    tab: Tab,
    search: Entity<InputState>,
    quick: QuickConnect,
    collapsed: HashSet<FolderId>,
    selected: Option<Row>,
    _search_events: Subscription,
}

impl ServerPanel {
    pub(super) fn new(window: &mut Window, cx: &mut Context<Session>) -> Self {
        let search = cx.new(|cx| InputState::new(window, cx).placeholder("Search servers"));
        let search_events = cx.subscribe_in(
            &search,
            window,
            |this, _, event: &InputEvent, window, cx| match event {
                InputEvent::Change => cx.notify(),
                InputEvent::PressEnter { secondary, .. } => {
                    if let Some(row) = this.highlighted_row(cx) {
                        this.open_row(&row, *secondary, window, cx);
                    }
                }
                _ => {}
            },
        );
        Self {
            tab: Tab::Servers,
            search,
            quick: QuickConnect::new(window, cx),
            collapsed: HashSet::new(),
            selected: None,
            _search_events: search_events,
        }
    }

    pub(super) fn search(&self) -> &Entity<InputState> {
        &self.search
    }

    pub(super) fn tab(&self) -> Tab {
        self.tab
    }

    pub(super) fn show(&mut self, tab: Tab, window: &mut Window, cx: &mut Context<Session>) {
        self.tab = tab;
        self.focus(window, cx);
        cx.notify();
    }

    pub(super) fn focus(&self, window: &mut Window, cx: &mut Context<Session>) {
        match self.tab {
            Tab::Servers => self.search.update(cx, |input, cx| input.focus(window, cx)),
            Tab::QuickConnect => self.quick.focus(window, cx),
        }
    }

    pub(super) fn focus_quick_connect(&mut self, window: &mut Window, cx: &mut Context<Session>) {
        self.tab = Tab::QuickConnect;
        self.quick.focus(window, cx);
        cx.notify();
    }

    fn query(&self, cx: &App) -> String {
        self.search.read(cx).value().trim().to_lowercase()
    }
}

/// The Quick Connect form.
struct QuickConnect {
    protocol: Protocol,
    host: Entity<InputState>,
    port: Entity<InputState>,
    user: Entity<InputState>,
    password: Entity<InputState>,
    path: Entity<InputState>,
    /// S3 only.
    region: Entity<InputState>,
    remember: bool,
    error: Option<SharedString>,
    _submits: Vec<Subscription>,
}

impl QuickConnect {
    fn new(window: &mut Window, cx: &mut Context<Session>) -> Self {
        let field = |placeholder: &'static str,
                     masked: bool,
                     window: &mut Window,
                     cx: &mut Context<Session>| {
            cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder(placeholder)
                    .masked(masked)
            })
        };
        let protocol = Protocol::Sftp;
        let host = field(protocol.host_hint(), false, window, cx);
        let port = field(protocol.port_hint(), false, window, cx);
        let user = field(protocol.user_hint(), false, window, cx);
        let password = field("Asked for when needed", true, window, cx);
        let path = field(protocol.path_hint(), false, window, cx);
        let region = field("Automatic", false, window, cx);
        let mut submits = [&host, &port, &user, &password, &path, &region]
            .into_iter()
            .map(|input| {
                cx.subscribe_in(input, window, |this, _, event: &InputEvent, window, cx| {
                    if let InputEvent::PressEnter { .. } = event {
                        this.quick_connect(window, cx);
                    }
                })
            })
            .collect::<Vec<_>>();
        submits.push(
            cx.subscribe_in(&host, window, |this, _, event: &InputEvent, window, cx| {
                if let InputEvent::Change = event {
                    this.servers.quick.follow_scheme(window, cx);
                }
            }),
        );
        Self {
            protocol,
            host,
            port,
            user,
            password,
            path,
            region,
            remember: false,
            error: None,
            _submits: submits,
        }
    }

    fn focus(&self, window: &mut Window, cx: &mut Context<Session>) {
        self.host.update(cx, |input, cx| input.focus(window, cx));
    }

    /// The destination described by the form.
    fn destination(&self, cx: &App) -> Result<Destination, String> {
        let text = |input: &Entity<InputState>| input.read(cx).value().trim().to_owned();
        let (server, port, user, path) = (
            text(&self.host),
            text(&self.port),
            text(&self.user),
            text(&self.path),
        );
        let region = match self.protocol {
            Protocol::S3 => text(&self.region),
            _ => String::new(),
        };
        server_form::destination(
            self.protocol,
            server_form::Fields {
                server: &server,
                port: &port,
                user: &user,
                path: &path,
                region: &region,
            },
        )
    }

    /// Switches to the protocol an address typed into the server field
    /// names by its scheme.
    fn follow_scheme(&mut self, window: &mut Window, cx: &mut Context<Session>) {
        let named = server_form::named_protocol(&self.host.read(cx).value());
        if let Some(protocol) = named.filter(|protocol| *protocol != self.protocol) {
            self.choose(protocol, window, cx);
            cx.notify();
        }
    }

    /// Switches the protocol; the hints follow.
    fn choose(&mut self, protocol: Protocol, window: &mut Window, cx: &mut App) {
        self.protocol = protocol;
        for (input, hint) in [
            (&self.host, protocol.host_hint()),
            (&self.port, protocol.port_hint()),
            (&self.user, protocol.user_hint()),
            (&self.path, protocol.path_hint()),
        ] {
            input.update(cx, |input, cx| input.set_placeholder(hint, window, cx));
        }
    }

    fn password(&self, cx: &App) -> Option<SecretString> {
        let password = self.password.read(cx).value();
        (!password.is_empty()).then(|| SecretString::from(password.to_string()))
    }
}

impl Session {
    fn quick_connect(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let quick = &mut self.servers.quick;
        match quick.destination(cx) {
            Ok(destination) => {
                quick.error = None;
                let request = ConnectRequest {
                    password: quick.password(cx),
                    remember_password: quick.remember,
                    ..ConnectRequest::to(destination)
                };
                // The password lives on in the request only.
                quick
                    .password
                    .update(cx, |input, cx| input.set_value("", window, cx));
                self.connect(request, window, cx);
            }
            Err(error) => {
                quick.error = Some(error.into());
                cx.notify();
            }
        }
    }

    fn quick_save(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        match self.servers.quick.destination(cx) {
            Ok(destination) => {
                self.servers.quick.error = None;
                cx.emit(SessionEvent::Library(LibraryAction::NewFavorite {
                    folder: None,
                    destination: Some(destination),
                }));
            }
            Err(error) => self.servers.quick.error = Some(error.into()),
        }
        cx.notify();
    }

    /// Connects this pane to the row, or opens it in a new tab.
    fn open_row(&mut self, row: &Row, new_tab: bool, window: &mut Window, cx: &mut Context<Self>) {
        let request = match row {
            Row::Favorite(id) => {
                let Some(bookmark) = self.library.bookmark(*id) else {
                    return;
                };
                ConnectRequest {
                    bookmark: Some(*id),
                    identity_file: bookmark.identity_file.clone(),
                    ..ConnectRequest::to(bookmark.destination.clone())
                }
            }
            // An alias from ssh_config, never an address to parse.
            Row::Host(alias) => match SftpTarget::new(alias) {
                Ok(target) => ConnectRequest::to(Destination::Sftp(target)),
                Err(error) => {
                    cx.emit(SessionEvent::Failed(format!(
                        "Cannot connect to “{alias}”: {error}"
                    )));
                    return;
                }
            },
            Row::Recent(index, _) => {
                let Some(recent) = self.library.history.get(*index) else {
                    return;
                };
                let bookmark = recent.bookmark.and_then(|id| self.library.bookmark(id));
                ConnectRequest {
                    bookmark: bookmark.map(|bookmark| bookmark.id),
                    identity_file: bookmark.and_then(|bookmark| bookmark.identity_file.clone()),
                    ..ConnectRequest::to(recent.destination.clone())
                }
            }
            Row::Local => ConnectRequest::to(Destination::Local { path: None }),
        };
        if new_tab {
            cx.emit(SessionEvent::OpenInNewTab(request));
        } else {
            self.connect(request, window, cx);
        }
    }

    /// The rows of the server list in display order, for the keyboard.
    fn visible_rows(&self, cx: &App) -> Vec<Row> {
        let query = self.servers.query(cx);
        let matches = |name: &str, address: &str| {
            query.is_empty()
                || name.to_lowercase().contains(&query)
                || address.to_lowercase().contains(&query)
        };
        let mut rows = Vec::new();
        self.collect_favorites(None, &query, &mut rows);
        rows.extend(
            self.ssh_hosts
                .iter()
                .filter(|host| matches(host, host))
                .map(|host| Row::Host(host.clone())),
        );
        rows.extend(
            self.library
                .history
                .iter()
                .enumerate()
                .filter(|(_, recent)| !matches!(recent.destination, Destination::Local { .. }))
                .take(RECENT_SHOWN)
                .filter(|(_, recent)| {
                    let name = recent
                        .bookmark
                        .and_then(|id| self.library.bookmark(id))
                        .map_or_else(|| recent.destination.title(), |b| b.name.clone());
                    matches(&name, &recent.destination.address())
                })
                .map(|(index, recent)| Row::Recent(index, recent.destination.clone())),
        );
        if matches("this computer local files", "") {
            rows.push(Row::Local);
        }
        rows
    }

    fn collect_favorites(&self, folder: Option<FolderId>, query: &str, rows: &mut Vec<Row>) {
        let subfolders: Vec<FolderId> = self.library.subfolders(folder).map(|f| f.id).collect();
        for id in subfolders {
            if !query.is_empty() || !self.servers.collapsed.contains(&id) {
                self.collect_favorites(Some(id), query, rows);
            }
        }
        rows.extend(
            self.library
                .bookmarks_in(folder)
                .filter(|bookmark| {
                    query.is_empty()
                        || bookmark.name.to_lowercase().contains(query)
                        || bookmark
                            .destination
                            .address()
                            .to_lowercase()
                            .contains(query)
                })
                .map(|bookmark| Row::Favorite(bookmark.id)),
        );
    }

    /// The selected row if it is visible; while searching, the first match.
    fn highlighted_row(&self, cx: &App) -> Option<Row> {
        let rows = self.visible_rows(cx);
        match &self.servers.selected {
            Some(selected) if rows.contains(selected) => Some(selected.clone()),
            _ if !self.servers.query(cx).is_empty() => rows.into_iter().next(),
            _ => None,
        }
    }

    /// Moves the selection in the server list by `delta` rows.
    pub(super) fn move_server_selection(&mut self, delta: isize, cx: &mut Context<Self>) {
        let rows = self.visible_rows(cx);
        if rows.is_empty() {
            return;
        }
        let current = self
            .highlighted_row(cx)
            .and_then(|row| rows.iter().position(|candidate| *candidate == row));
        let next = match current {
            Some(index) => index.saturating_add_signed(delta).min(rows.len() - 1),
            None if delta < 0 => rows.len() - 1,
            None => 0,
        };
        self.servers.selected = Some(rows[next].clone());
        cx.notify();
    }

    pub(super) fn render_servers(
        &self,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let content = match self.servers.tab {
            Tab::Servers => self.render_server_list(cx).into_any_element(),
            Tab::QuickConnect => self.render_quick_connect(cx).into_any_element(),
        };
        div()
            .id("server-panel")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .child(
                div()
                    .px(style::BAR_PADDING)
                    .pt_1()
                    .pb(style::BAR_PADDING)
                    .child(content),
            )
    }

    fn render_quick_connect(&self, cx: &mut Context<Self>) -> gpui::Div {
        let theme = cx.theme();
        let (muted, danger) = (theme.muted_foreground, theme.danger);
        let quick = &self.servers.quick;
        let field = |label: &'static str, input: &Entity<InputState>| {
            v_flex()
                .flex_1()
                .gap_1()
                .child(div().text_small().text_color(muted).child(label))
                .child(Input::new(input))
        };
        v_flex()
            .w_full()
            .max_w(em(36.))
            .gap_3()
            .child(style::section_title("Connect to a server", cx).pb_0())
            .child(
                h_flex()
                    .gap_3()
                    .child(style::segmented(
                        "quick-protocol",
                        ControlSize::Compact,
                        &Protocol::CHOICES.map(|(protocol, label)| (protocol, label.into())),
                        quick.protocol,
                        {
                            let this = cx.entity().downgrade();
                            move |protocol, window, cx| {
                                let _ = this.update(cx, |session: &mut Self, cx| {
                                    session.servers.quick.choose(protocol, window, cx);
                                    cx.notify();
                                });
                            }
                        },
                        cx,
                    ))
                    .child(
                        div()
                            .text_small()
                            .text_color(muted)
                            .child(quick.protocol.note()),
                    ),
            )
            .child(
                h_flex()
                    .gap_3()
                    .child(field(quick.protocol.host_label(), &quick.host))
                    .child(div().w(em(6.)).child(field("Port", &quick.port))),
            )
            .child(
                h_flex()
                    .gap_3()
                    .child(field(quick.protocol.user_label(), &quick.user))
                    .child(field(quick.protocol.secret_label(), &quick.password)),
            )
            .child(
                h_flex()
                    .gap_3()
                    .child(field(quick.protocol.path_label(), &quick.path))
                    .when(quick.protocol == Protocol::S3, |this| {
                        this.child(div().w(em(10.)).child(field("Region", &quick.region)))
                    }),
            )
            .children(
                quick
                    .error
                    .clone()
                    .map(|error| div().text_body().text_color(danger).child(error)),
            )
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        Checkbox::new("quick-remember")
                            .label(match quick.protocol {
                                Protocol::S3 => "Remember secret key",
                                _ => "Remember password",
                            })
                            .checked(quick.remember)
                            .on_click(cx.listener(|this, checked: &bool, _, cx| {
                                this.servers.quick.remember = *checked;
                                cx.notify();
                            })),
                    )
                    .child(div().flex_1())
                    .child(
                        Button::new("quick-save")
                            .label("Add to favorites…")
                            .on_click(cx.listener(Self::quick_save)),
                    )
                    .child(
                        Button::new("quick-connect")
                            .primary()
                            .label("Connect")
                            .loading(self.is_connecting())
                            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                                this.quick_connect(window, cx);
                            })),
                    ),
            )
    }

    fn render_server_list(&self, cx: &mut Context<Self>) -> gpui::Div {
        let query = self.servers.query(cx);
        let muted = cx.theme().muted_foreground;
        let matches = |name: &str, address: &str| {
            query.is_empty()
                || name.to_lowercase().contains(&query)
                || address.to_lowercase().contains(&query)
        };

        let highlight = self.highlighted_row(cx);
        let mut favorites = Vec::new();
        self.render_folder(None, 0, &query, highlight.as_ref(), cx, &mut favorites);
        let library_empty = self.library.bookmarks.is_empty() && self.library.folders.is_empty();

        let hosts: Vec<AnyElement> = self
            .ssh_hosts
            .iter()
            .filter(|host| matches(host, host))
            .enumerate()
            .map(|(index, host)| {
                let row = Row::Host(host.clone());
                Self::render_row(
                    ElementId::NamedInteger("host".into(), index as u64),
                    highlight.as_ref() == Some(&row),
                    row,
                    IconName::SquareTerminal,
                    host.clone(),
                    "from ~/.ssh/config".into(),
                    0,
                    cx,
                )
            })
            .collect();

        let recent = self.render_recent(&query, highlight.as_ref(), cx);

        let local = matches("this computer local files", "").then(|| {
            Self::render_row(
                "local".into(),
                highlight.as_ref() == Some(&Row::Local),
                Row::Local,
                IconName::HardDrive,
                "This computer".into(),
                "Your home folder".into(),
                0,
                cx,
            )
        });

        let hint = (library_empty && query.is_empty()).then(|| {
            div().px_1().text_small().text_color(muted).child(
                "Save servers you use often with + above, or with “Add to favorites” in a \
                 connected pane.",
            )
        });
        v_flex()
            .w_full()
            .gap_4()
            .children(match hint {
                Some(hint) => Some(
                    v_flex()
                        .child(style::section_title("Favorites", cx))
                        .child(hint),
                ),
                None => section("Favorites", favorites, cx),
            })
            .children(section("SSH config", hosts, cx))
            .children(section("Recent", recent, cx))
            .children(section("This computer", local.into_iter().collect(), cx))
    }

    /// Recent connections to servers matching `query`.
    fn render_recent(
        &self,
        query: &str,
        highlight: Option<&Row>,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        self.library
            .history
            .iter()
            .enumerate()
            .filter(|(_, recent)| !matches!(recent.destination, Destination::Local { .. }))
            .take(RECENT_SHOWN)
            .filter_map(|(index, recent)| {
                let bookmark = recent.bookmark.and_then(|id| self.library.bookmark(id));
                let name = bookmark.map_or_else(
                    || recent.destination.title(),
                    |bookmark| bookmark.name.clone(),
                );
                let address = recent.destination.address();
                let matches = query.is_empty()
                    || name.to_lowercase().contains(query)
                    || address.to_lowercase().contains(query);
                matches.then(|| {
                    let row = Row::Recent(index, recent.destination.clone());
                    Self::render_row(
                        ElementId::NamedInteger("recent".into(), index as u64),
                        highlight == Some(&row),
                        row,
                        server_form::icon(Some(&recent.destination)),
                        name.into(),
                        format!("{address} · {}", ago(recent.connected_at)).into(),
                        0,
                        cx,
                    )
                })
            })
            .collect()
    }

    /// Appends the rows of `folder` (`None`: the top level) to `rows`.
    fn render_folder(
        &self,
        folder: Option<FolderId>,
        depth: usize,
        query: &str,
        highlight: Option<&Row>,
        cx: &mut Context<Self>,
        rows: &mut Vec<AnyElement>,
    ) {
        let subfolders: Vec<(FolderId, String)> = self
            .library
            .subfolders(folder)
            .map(|folder| (folder.id, folder.name.clone()))
            .collect();
        for (id, name) in subfolders {
            // While searching, folders are open so matches are visible.
            let open = !query.is_empty() || !self.servers.collapsed.contains(&id);
            rows.push(Self::render_folder_row(id, name, open, depth, cx));
            if open {
                self.render_folder(Some(id), depth + 1, query, highlight, cx, rows);
            }
        }
        let bookmarks: Vec<_> = self
            .library
            .bookmarks_in(folder)
            .filter(|bookmark| {
                query.is_empty()
                    || bookmark.name.to_lowercase().contains(query)
                    || bookmark
                        .destination
                        .address()
                        .to_lowercase()
                        .contains(query)
            })
            .map(|bookmark| {
                (
                    bookmark.id,
                    bookmark.name.clone(),
                    bookmark.destination.clone(),
                )
            })
            .collect();
        for (id, name, destination) in bookmarks {
            let icon = server_form::icon(Some(&destination));
            rows.push(Self::render_row(
                ElementId::Name(format!("favorite-{id:?}").into()),
                highlight == Some(&Row::Favorite(id)),
                Row::Favorite(id),
                icon,
                name.into(),
                destination.address().into(),
                depth,
                cx,
            ));
        }
    }

    fn render_folder_row(
        id: FolderId,
        name: String,
        open: bool,
        depth: usize,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let (muted, hover, folder) = (theme.muted_foreground, theme.hover_fill(), theme.blue);
        let this = cx.entity().downgrade();
        h_flex()
            .id(ElementId::Name(format!("folder-{id:?}").into()))
            .h(em(2.25))
            .pl(indent(depth))
            .pr_2()
            .gap_2()
            .cursor_pointer()
            .hover(|style| style.bg(hover))
            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                if !this.servers.collapsed.remove(&id) {
                    this.servers.collapsed.insert(id);
                }
                cx.notify();
            }))
            .child(
                Icon::new(if open {
                    IconName::ChevronDown
                } else {
                    IconName::ChevronRight
                })
                .size(em(0.75))
                .text_color(muted),
            )
            .child(
                Icon::new(if open {
                    IconName::FolderOpen
                } else {
                    IconName::Folder
                })
                .text_color(folder),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .font_weight(gpui::FontWeight::MEDIUM)
                    .child(name),
            )
            .context_menu(move |menu, _, _| {
                let send = |action: LibraryAction| {
                    let this = this.clone();
                    move |_: &ClickEvent, _: &mut Window, cx: &mut App| {
                        let _ =
                            this.update(cx, |_, cx| cx.emit(SessionEvent::Library(action.clone())));
                    }
                };
                menu.item(PopupMenuItem::new("New favorite here…").on_click(send(
                    LibraryAction::NewFavorite {
                        folder: Some(id),
                        destination: None,
                    },
                )))
                .item(
                    PopupMenuItem::new("New folder inside…")
                        .on_click(send(LibraryAction::NewFolder { parent: Some(id) })),
                )
                .separator()
                .item(PopupMenuItem::new("Rename…").on_click(send(LibraryAction::RenameFolder(id))))
                .item(PopupMenuItem::new("Delete…").on_click(send(LibraryAction::DeleteFolder(id))))
            })
            .into_any_element()
    }

    /// A two-line row: name and address. Click selects, double-click connects.
    #[expect(
        clippy::too_many_arguments,
        reason = "the parts of one row; a struct would only rename them"
    )]
    fn render_row(
        id: ElementId,
        selected: bool,
        row: Row,
        icon: impl Into<Icon>,
        name: SharedString,
        detail: SharedString,
        depth: usize,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let (muted, hover, active, badge) = (
            theme.muted_foreground,
            theme.hover_fill(),
            theme.list_active,
            theme.track_fill(),
        );
        let this = cx.entity().downgrade();
        let clicked = row.clone();
        h_flex()
            .id(id)
            .h(em(3.25))
            .pl(indent(depth))
            .pr_2()
            .gap_3()
            .cursor_pointer()
            .when(selected, |this| this.bg(active))
            .when(!selected, |this| this.hover(|style| style.bg(hover)))
            .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                this.servers.selected = Some(clicked.clone());
                if event.click_count() >= 2 {
                    let new_tab = event.modifiers().secondary(cx);
                    this.open_row(&clicked, new_tab, window, cx);
                }
                cx.notify();
            }))
            .child(
                div()
                    .size(em(2.))
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(style::RADIUS)
                    .bg(badge)
                    .child(icon.into().size(em(1.)).text_color(muted)),
            )
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .child(div().text_body().truncate().child(name))
                    .child(
                        div()
                            .text_small()
                            .text_color(muted)
                            .truncate()
                            .child(detail),
                    ),
            )
            .context_menu(move |menu, _, _| row_menu(menu, &this, &row))
            .into_any_element()
    }
}

/// The context menu of a server row.
fn row_menu(
    menu: gpui_component::menu::PopupMenu,
    this: &gpui::WeakEntity<Session>,
    row: &Row,
) -> gpui_component::menu::PopupMenu {
    let open = |new_tab: bool| {
        let (this, row) = (this.clone(), row.clone());
        move |_: &ClickEvent, window: &mut Window, cx: &mut App| {
            let _ = this.update(cx, |session, cx| {
                session.open_row(&row, new_tab, window, cx);
            });
        }
    };
    let send = |action: LibraryAction| {
        let this = this.clone();
        move |_: &ClickEvent, _: &mut Window, cx: &mut App| {
            let _ = this.update(cx, |_, cx| cx.emit(SessionEvent::Library(action.clone())));
        }
    };
    let menu = menu
        .item(PopupMenuItem::new("Connect").on_click(open(false)))
        .item(PopupMenuItem::new("Connect in new tab").on_click(open(true)))
        .separator();
    match row {
        Row::Favorite(id) => menu
            .item(PopupMenuItem::new("Edit…").on_click(send(LibraryAction::EditFavorite(*id))))
            .item(
                PopupMenuItem::new("Duplicate")
                    .on_click(send(LibraryAction::DuplicateFavorite(*id))),
            )
            .item(PopupMenuItem::new("Delete…").on_click(send(LibraryAction::DeleteFavorite(*id)))),
        Row::Host(alias) => match SftpTarget::new(alias) {
            Ok(target) => menu.item(PopupMenuItem::new("Add to favorites…").on_click(send(
                LibraryAction::NewFavorite {
                    folder: None,
                    destination: Some(Destination::Sftp(target)),
                },
            ))),
            Err(_) => menu,
        },
        Row::Recent(_, destination) => menu
            .item(PopupMenuItem::new("Add to favorites…").on_click(send(
                LibraryAction::NewFavorite {
                    folder: None,
                    destination: Some(destination.clone()),
                },
            )))
            .item(
                PopupMenuItem::new("Remove from recent")
                    .on_click(send(LibraryAction::ForgetRecent(destination.clone()))),
            ),
        Row::Local => menu,
    }
}

fn indent(depth: usize) -> gpui::Rems {
    #[expect(clippy::cast_precision_loss, reason = "folder depth is small")]
    let depth = depth.min(8) as f32;
    em(0.75 + INDENT * depth)
}

/// A titled group of rows; nothing at all without rows.
fn section(title: &'static str, rows: Vec<AnyElement>, cx: &App) -> Option<gpui::Div> {
    if rows.is_empty() {
        return None;
    }
    let group = style::group(cx).children(
        rows.into_iter()
            .enumerate()
            .map(|(index, row)| style::divided(div().child(row), index, cx)),
    );
    Some(v_flex().child(style::section_title(title, cx)).child(group))
}

/// "just now", "5 min ago", "3 h ago", "2 days ago".
fn ago(time: SystemTime) -> String {
    let seconds = SystemTime::now()
        .duration_since(time)
        .map_or(0, |elapsed| elapsed.as_secs());
    match seconds {
        0..60 => "just now".to_owned(),
        60..3_600 => format!("{} min ago", seconds / 60),
        3_600..86_400 => format!("{} h ago", seconds / 3_600),
        86_400..172_800 => "yesterday".to_owned(),
        _ => format!("{} days ago", seconds / 86_400),
    }
}
