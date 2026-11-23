//! WebDAV (RFC 4918) over HTTPS or, after the user agreed, plain HTTP.
//!
//! ferge speaks it itself over reqwest with its own TLS settings rather
//! than through OpenDAL, which holds a whole upload in memory, reads a
//! listing only once all of it arrived and replaces when renaming:
//!
//! - Listings are `PROPFIND` with depth 1, read as they arrive.
//! - Uploads stream (`PUT`, with the size where known), refuse to replace
//!   (`If-None-Match: *`, and a check first for servers that ignore it) and
//!   cannot go on where they stopped: WebDAV has no way to append.
//! - Renaming is `MOVE` with `Overwrite: F`, or `T` only when asked to
//!   replace a file (never a folder, which `T` would delete whole).
//! - Logging in is Digest or Basic, as the server asks.
//!
//! Paths are the paths of the server's URLs. Times are kept where the
//! server takes them as it is written to (`X-OC-Mtime`, Nextcloud and
//! ownCloud); WebDAV has no way to set them afterwards.

mod auth;
mod propfind;
mod writer;

use std::sync::Arc;
use std::time::{Duration, SystemTime};

use async_trait::async_trait;
use bytes::Bytes;
use futures::StreamExt as _;
use secrecy::SecretString;
use tokio::sync::mpsc;

use self::auth::Login;
use super::{
    ByteStream, Capabilities, FileWriter, LISTING_LIMIT, ListStream, Remote, too_many_entries,
};
use crate::destination::{Destination, Protocol, WebDavTarget};
use crate::entry::{Entry, Metadata};
use crate::error::{Error, Result};
use crate::interaction::{Account, Interaction};
use crate::path::{EntryName, RemotePath};
use crate::tls::{self, ServerId, TlsClient, TlsOptions};

/// How to connect to a WebDAV server.
#[derive(Clone, Debug)]
pub struct WebDavOptions {
    /// Host name or address.
    pub host: String,
    pub port: Option<u16>,
    /// HTTPS, or plain HTTP after the user agreed.
    pub https: bool,
    /// The user to log in as, if the server asks for a login.
    pub user: Option<String>,
    /// The password to try before asking.
    pub password: Option<SecretString>,
    /// The folder the session starts in; `/` if unset.
    pub start: Option<RemotePath>,
    pub tls_options: TlsOptions,
    /// Upper bound for establishing a connection.
    pub connect_timeout: Duration,
    /// Upper bound for silence while waiting for an answer or data.
    pub read_timeout: Duration,
}

impl WebDavOptions {
    /// Options for `target` with all defaults.
    pub fn new(target: &WebDavTarget) -> Self {
        Self {
            host: target.host.clone(),
            port: target.port,
            https: target.https,
            user: target.user.clone(),
            password: None,
            start: target.path.clone(),
            tls_options: TlsOptions::default(),
            connect_timeout: Duration::from_secs(15),
            read_timeout: Duration::from_secs(60),
        }
    }

    fn port(&self) -> u16 {
        self.port.unwrap_or(if self.https { 443 } else { 80 })
    }

    /// The account logged in as, if a user is given.
    fn account(&self) -> Option<Account> {
        Some(Account {
            protocol: Protocol::WebDav,
            user: self.user.clone()?,
            host: self.host.clone(),
            port: self.port(),
        })
    }
}

/// A connection to a WebDAV server.
#[derive(Clone, Debug)]
pub struct WebDavRemote {
    inner: Arc<Inner>,
}

struct Inner {
    options: WebDavOptions,
    client: reqwest::Client,
    /// `https://host:port`.
    base: String,
    /// How requests are signed, once the server asked for a login: when
    /// connecting, or later where the start folder is open to anyone but
    /// other places are not.
    login: std::sync::RwLock<Option<Arc<Login>>>,
    /// Held while a login is settled, so that one question is asked at a
    /// time; whether the given password was tried.
    asking: tokio::sync::Mutex<bool>,
    interaction: Arc<dyn Interaction>,
    label: String,
    home: RemotePath,
}

impl std::fmt::Debug for Inner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Inner")
            .field("base", &self.base)
            .field("label", &self.label)
            .field("home", &self.home)
            .finish_non_exhaustive()
    }
}

/// The most an answer may hold that is read whole (a `PROPFIND` of one
/// entry, an error document).
const ANSWER_LIMIT: usize = 1024 * 1024;

/// Entries handed on at a time while a listing arrives.
const BATCH: usize = 256;

/// The most a listing may send between two `<` or `>`: no name or date is
/// that long, and the XML reader would hold all of it.
const RUN_LIMIT: usize = 1024 * 1024;

/// The deepest a listing may nest its elements (a multistatus needs six):
/// the XML reader holds the name of every element still open.
const DEPTH_LIMIT: usize = 32;

/// Requests a login or a renewed nonce may take at most, the password
/// asked for three times.
const ATTEMPTS: u32 = 4;

impl WebDavRemote {
    /// Connects: settles TLS (asking about an untrusted certificate, or
    /// about plain HTTP), finds the start folder and logs in if the server
    /// asks for it (asking for the password).
    pub async fn connect(
        options: WebDavOptions,
        interaction: Arc<dyn Interaction>,
    ) -> Result<Self> {
        let server = ServerId::new(&options.host, options.port());
        let base = base_url(options.https, &options.host, options.port());
        let home = options.start.clone().unwrap_or_else(RemotePath::root);
        let client = if options.https {
            let probe_url = folder_url(&base, &home);
            let (client, _) =
                tls::establish(&server, &options.tls_options, interaction.as_ref(), |tls| {
                    let (options, probe_url) = (&options, &probe_url);
                    async move {
                        let client = client(Some(&tls), options)?;
                        // Any answer settles TLS; the login comes next.
                        probe(&client, probe_url).await?;
                        Ok(client)
                    }
                })
                .await?;
            client
        } else {
            tls::allow_plaintext(
                &server,
                "WebDAV",
                "the address asks for plain HTTP (dav://)",
                &options.tls_options,
                interaction.as_ref(),
            )
            .await?;
            client(None, &options)?
        };
        let label = match &options.user {
            Some(user) => format!("{user}@{}", options.host),
            None => options.host.clone(),
        };
        let remote = Self {
            inner: Arc::new(Inner {
                options,
                client,
                base,
                login: std::sync::RwLock::new(None),
                asking: tokio::sync::Mutex::new(false),
                interaction,
                label,
                home: home.clone(),
            }),
        };
        // The start folder, logging in if the server asks.
        if !remote.metadata(&home).await?.is_dir() {
            return Err(Error::Remote {
                path: home,
                message: "is not a folder".into(),
            });
        }
        tracing::info!(
            remote = %remote.inner.label,
            login = remote.login().as_deref().map_or("none", Login::scheme),
            "WebDAV connection ready"
        );
        Ok(remote)
    }

    /// The account logged in; `None` while the server asked for no login.
    pub fn account(&self) -> Option<Account> {
        self.login()?;
        self.inner.options.account()
    }

    /// The login in use, if any.
    fn login(&self) -> Option<Arc<Login>> {
        self.inner
            .login
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Settles a login after a request sent with `used` was refused with
    /// `challenges`: renews a stale digest nonce, or logs in (with the
    /// given password first, then asking), so that the request can be sent
    /// again. Fails once that is no use.
    async fn after_refusal(
        &self,
        used: Option<&Arc<Login>>,
        challenges: &[auth::Challenge],
        attempt: &mut u32,
    ) -> Result<()> {
        *attempt += 1;
        if *attempt > ATTEMPTS {
            return Err(self.refused());
        }
        if let Some(used) = used
            && used.renew(challenges)
        {
            return Ok(());
        }
        let mut given_tried = self.inner.asking.lock().await;
        let current = self.login();
        if current.as_ref().map(Arc::as_ptr) != used.map(Arc::as_ptr) {
            // Another request logged in meanwhile.
            return Ok(());
        }
        // A login the server took before is refused here: this place is
        // not for this user.
        if used.is_some_and(|login| login.is_verified()) {
            return Err(self.refused());
        }
        let options = &self.inner.options;
        let Some(account) = options.account() else {
            return Err(Error::Remote {
                path: self.inner.home.clone(),
                message: "the server asks for a login; put the user in the address (user@host)"
                    .into(),
            });
        };
        if !Login::can_answer(challenges) {
            let offered: Vec<_> = challenges.iter().map(|c| c.scheme.as_str()).collect();
            return Err(Error::Remote {
                path: self.inner.home.clone(),
                message: format!(
                    "the server asks for a login ferge does not speak ({})",
                    offered.join(", ")
                ),
            });
        }
        let password = match &options.password {
            Some(given) if !*given_tried => {
                *given_tried = true;
                given.clone()
            }
            _ => self
                .inner
                .interaction
                .password(&account, used.is_some())
                .await
                .ok_or_else(|| self.refused())?,
        };
        let login =
            Login::new(&account.user, password, challenges).ok_or_else(|| self.refused())?;
        *self
            .inner
            .login
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Arc::new(login));
        Ok(())
    }

    /// Sends a request for `path` (a folder's URL ends in `/`), signed if
    /// logged in. Where the server asks for a login or a new nonce, it is
    /// settled and the request sent again.
    async fn send(
        &self,
        method: &str,
        path: &RemotePath,
        folder: bool,
        headers: &[(&str, String)],
        body: Bytes,
    ) -> Result<reqwest::Response> {
        let url = if folder {
            folder_url(&self.inner.base, path)
        } else {
            file_url(&self.inner.base, path)
        };
        let method = reqwest::Method::from_bytes(method.as_bytes())
            .map_err(|error| Error::protocol("building a WebDAV request", error))?;
        let mut attempt = 0;
        loop {
            let used = self.login();
            let mut request = self.inner.client.request(method.clone(), &url);
            for (name, value) in headers {
                request = request.header(*name, value);
            }
            if let Some(login) = &used {
                request = request.header(
                    http::header::AUTHORIZATION,
                    login.authorization(method.as_str(), uri_of(&url)),
                );
            }
            let response = request
                .body(body.clone())
                .send()
                .await
                .map_err(|error| once_connected(transport_error(&self.inner.base, error)))?;
            if response.status() == reqwest::StatusCode::UNAUTHORIZED {
                let challenges = auth::challenges(response.headers());
                self.after_refusal(used.as_ref(), &challenges, &mut attempt)
                    .await?;
                continue;
            }
            if let Some(login) = &used {
                login.mark_verified();
            }
            return Ok(response);
        }
    }

    /// The error for a request the server refused to let in.
    fn refused(&self) -> Error {
        Error::AuthenticationFailed {
            user: self.inner.options.user.clone().unwrap_or_default(),
            host: self.inner.options.host.clone(),
        }
    }

    /// Metadata of `path` (`PROPFIND`, depth 0).
    async fn metadata(&self, path: &RemotePath) -> Result<Metadata> {
        let mut response = self
            .send(
                "PROPFIND",
                path,
                false,
                &propfind_headers("0"),
                Bytes::from_static(propfind::REQUEST.as_bytes()),
            )
            .await?;
        // A folder asked for without its `/`: some servers point there.
        if response.status().is_redirection() && !path.is_root() {
            response = self
                .send(
                    "PROPFIND",
                    path,
                    true,
                    &propfind_headers("0"),
                    Bytes::from_static(propfind::REQUEST.as_bytes()),
                )
                .await?;
        }
        let answer = read_answer(response, &self.inner.base).await?;
        check_answer(&answer, path)
    }

    /// Fails with [`Error::AlreadyExists`] if anything is at `path`.
    async fn ensure_free(&self, path: &RemotePath) -> Result<()> {
        match self.metadata(path).await {
            Ok(_) => Err(Error::AlreadyExists { path: path.clone() }),
            Err(Error::NotFound { .. }) => Ok(()),
            Err(error) => Err(error),
        }
    }

    /// `MOVE`s `from` to `to`, replacing a file there only if `replace`.
    async fn move_to(&self, from: &RemotePath, to: &RemotePath, replace: bool) -> Result<()> {
        let folder = self.metadata(from).await?.is_dir();
        let destination = if folder {
            folder_url(&self.inner.base, to)
        } else {
            file_url(&self.inner.base, to)
        };
        let headers = [
            ("Destination", destination),
            ("Overwrite", if replace { "T" } else { "F" }.to_owned()),
        ];
        let response = self
            .send("MOVE", from, folder, &headers, Bytes::new())
            .await?;
        match response.status().as_u16() {
            200..=299 => Ok(()),
            412 => Err(Error::AlreadyExists { path: to.clone() }),
            // The folder of `to` is missing.
            409 => Err(Error::NotFound {
                path: to.parent().unwrap_or_else(RemotePath::root),
            }),
            _ => Err(status_error(&response, from)),
        }
    }

    /// Deletes `path` (`DELETE`).
    async fn delete(&self, path: &RemotePath, folder: bool) -> Result<()> {
        let response = self.send("DELETE", path, folder, &[], Bytes::new()).await?;
        match response.status().as_u16() {
            200..=299 => Ok(()),
            _ => Err(status_error(&response, path)),
        }
    }
}

#[async_trait]
impl Remote for WebDavRemote {
    fn label(&self) -> &str {
        &self.inner.label
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            resume_writes: false,
            atomic_writes: false,
            set_modified: false,
            permissions: false,
            rename_folders: true,
        }
    }

    fn destination(&self) -> Option<Destination> {
        let options = &self.inner.options;
        let mut target = WebDavTarget::new(&options.host).ok()?;
        target.port = Some(options.port());
        target.user.clone_from(&options.user);
        target.https = options.https;
        Some(Destination::WebDav(target))
    }

    async fn home_dir(&self) -> Result<RemotePath> {
        Ok(self.inner.home.clone())
    }

    async fn canonicalize(&self, path: &RemotePath) -> Result<RemotePath> {
        // No links in WebDAV: a path is what it says, if it is there.
        self.metadata(path).await?;
        Ok(path.clone())
    }

    fn list(&self, path: &RemotePath) -> ListStream {
        let (sender, mut receiver) = mpsc::channel(4);
        let remote = self.clone();
        let path = path.clone();
        tokio::spawn(async move {
            if let Err(error) = list_into(&remote, &path, &sender).await {
                let _ = sender.send(Err(error)).await;
            }
        });
        futures::stream::poll_fn(move |cx| receiver.poll_recv(cx)).boxed()
    }

    async fn stat(&self, path: &RemotePath) -> Result<Metadata> {
        self.metadata(path).await
    }

    async fn lstat(&self, path: &RemotePath) -> Result<Metadata> {
        self.metadata(path).await
    }

    async fn read_from(&self, path: &RemotePath, offset: u64) -> Result<ByteStream> {
        let headers = if offset > 0 {
            vec![("Range", format!("bytes={offset}-"))]
        } else {
            Vec::new()
        };
        let response = self
            .send("GET", path, false, &headers, Bytes::new())
            .await?;
        let skip = match response.status().as_u16() {
            206 => 0,
            // The whole file: the server ignored the range.
            200 => offset,
            // Nothing after `offset`: the file ends there.
            416 if offset > 0 => return Ok(futures::stream::empty().boxed()),
            _ => return Err(status_error(&response, path)),
        };
        let base = self.inner.base.clone();
        let mut skip = skip;
        Ok(response
            .bytes_stream()
            .map(move |chunk| chunk.map_err(|error| once_connected(transport_error(&base, error))))
            .filter_map(move |chunk| {
                let chunk = match chunk {
                    Ok(chunk) if skip > 0 => {
                        let cut = usize::try_from(skip).unwrap_or(usize::MAX).min(chunk.len());
                        skip -= cut as u64;
                        let rest = chunk.slice(cut..);
                        (!rest.is_empty()).then_some(Ok(rest))
                    }
                    other => Some(other),
                };
                std::future::ready(chunk)
            })
            .boxed())
    }

    async fn open_writer(&self, path: &RemotePath, offset: u64) -> Result<Box<dyn FileWriter>> {
        if offset > 0 {
            return Err(Error::Unsupported("going on with an upload over WebDAV"));
        }
        // Servers that ignore `If-None-Match` would replace what is there.
        // The check also renews a digest nonce about to go stale, which the
        // upload could not (its body is gone once sent).
        self.ensure_free(path).await?;
        Ok(Box::new(writer::DavWriter::new(self.clone(), path.clone())))
    }

    async fn rename(&self, from: &RemotePath, to: &RemotePath) -> Result<()> {
        // Servers that ignore `Overwrite: F` would replace the target.
        self.ensure_free(to).await?;
        self.move_to(from, to, false).await
    }

    async fn rename_replace(&self, from: &RemotePath, to: &RemotePath) -> Result<()> {
        // `Overwrite: T` deletes a folder in the way, with all it holds.
        match self.metadata(to).await {
            Ok(existing) if existing.is_dir() => {
                return Err(Error::AlreadyExists { path: to.clone() });
            }
            Ok(_) | Err(Error::NotFound { .. }) => {}
            Err(error) => return Err(error),
        }
        self.move_to(from, to, true).await
    }

    async fn set_modified(&self, _path: &RemotePath, _time: SystemTime) -> Result<()> {
        Err(Error::Unsupported("setting times over WebDAV"))
    }

    async fn delete_file(&self, path: &RemotePath) -> Result<()> {
        // `DELETE` takes a folder too, with everything in it.
        if self.metadata(path).await?.is_dir() {
            return Err(Error::Remote {
                path: path.clone(),
                message: "is a folder".into(),
            });
        }
        self.delete(path, false).await
    }

    async fn delete_dir(&self, path: &RemotePath) -> Result<()> {
        // `DELETE` takes a folder whole; ferge deletes only empty ones. Every
        // entry counts, also those ferge would not show.
        let mut responses = Responses::open(self, path).await?;
        while let Some(found) = responses.next().await? {
            let itself = href_path(&found.href).is_some_and(|href| {
                href.trim_end_matches('/') == path.as_str().trim_end_matches('/')
            });
            if !itself {
                return Err(Error::Remote {
                    path: path.clone(),
                    message: "the folder is not empty".into(),
                });
            }
        }
        self.delete(path, true).await
    }

    async fn mkdir(&self, path: &RemotePath) -> Result<()> {
        let response = self.send("MKCOL", path, true, &[], Bytes::new()).await?;
        match response.status().as_u16() {
            200..=299 => Ok(()),
            405 => Err(Error::AlreadyExists { path: path.clone() }),
            409 => Err(Error::NotFound {
                path: path.parent().unwrap_or_else(RemotePath::root),
            }),
            _ => Err(status_error(&response, path)),
        }
    }

    async fn chmod(&self, _path: &RemotePath, _mode: u32) -> Result<()> {
        Err(Error::Unsupported("permissions over WebDAV"))
    }
}

/// Lists `path` into `sender`, batch by batch as the answer arrives.
async fn list_into(
    remote: &WebDavRemote,
    path: &RemotePath,
    sender: &mpsc::Sender<Result<Vec<Entry>>>,
) -> Result<()> {
    let mut responses = Responses::open(remote, path).await?;
    let mut batch = Vec::with_capacity(BATCH);
    let mut total = 0_usize;
    while let Some(found) = responses.next().await? {
        let Some(name) = child_name(&found.href, path) else {
            continue;
        };
        total += 1;
        if total > LISTING_LIMIT {
            return Err(too_many_entries(path));
        }
        batch.push(Entry {
            name,
            metadata: found.metadata,
        });
        if batch.len() >= BATCH {
            let full = std::mem::replace(&mut batch, Vec::with_capacity(BATCH));
            if sender.send(Ok(full)).await.is_err() {
                // The listing was dropped.
                return Ok(());
            }
        }
    }
    let _ = sender.send(Ok(batch)).await;
    Ok(())
}

/// The responses of a `PROPFIND` of a folder with depth 1, read one at a
/// time as the answer arrives.
struct Responses {
    reader: quick_xml::reader::NsReader<
        tokio::io::BufReader<
            tokio_util::io::StreamReader<
                futures::stream::BoxStream<'static, std::io::Result<Bytes>>,
                Bytes,
            >,
        >,
    >,
    multistatus: propfind::Multistatus,
    buffer: Vec<u8>,
    path: RemotePath,
}

impl Responses {
    async fn open(remote: &WebDavRemote, path: &RemotePath) -> Result<Self> {
        let response = remote
            .send(
                "PROPFIND",
                path,
                true,
                &propfind_headers("1"),
                Bytes::from_static(propfind::REQUEST.as_bytes()),
            )
            .await?;
        if response.status().as_u16() != 207 {
            return Err(status_error(&response, path));
        }
        let base = remote.inner.base.clone();
        let mut run = 0_usize;
        let body = response
            .bytes_stream()
            .map(move |chunk| {
                let chunk = chunk.map_err(|error| {
                    std::io::Error::other(once_connected(transport_error(&base, error)))
                })?;
                // Bytes since the last `<` or `>`: the XML reader would hold
                // them.
                if !track_run(&mut run, &chunk) {
                    return Err(std::io::Error::other(
                        "an element of the listing is too long",
                    ));
                }
                Ok(chunk)
            })
            .boxed();
        Ok(Self {
            reader: quick_xml::reader::NsReader::from_reader(tokio::io::BufReader::new(
                tokio_util::io::StreamReader::new(body),
            )),
            multistatus: propfind::Multistatus::default(),
            buffer: Vec::new(),
            path: path.clone(),
        })
    }

    /// The next response; `None` at the end of the answer.
    async fn next(&mut self) -> Result<Option<propfind::Found>> {
        loop {
            self.buffer.clear();
            let (namespace, event) = self
                .reader
                .read_resolved_event_into_async(&mut self.buffer)
                .await
                .map_err(|error| listing_error(&self.path, &error))?;
            if matches!(event, quick_xml::events::Event::Eof) {
                return Ok(None);
            }
            let found = self.multistatus.event(&namespace, &event);
            if self.multistatus.depth() > DEPTH_LIMIT {
                return Err(Error::Remote {
                    path: self.path.clone(),
                    message: "the listing nests deeper than WebDAV does".into(),
                });
            }
            if found.is_some() {
                return Ok(found);
            }
        }
    }
}

/// Carries `run`, the bytes since the last `<` or `>`, over `chunk`;
/// `false` once it goes past [`RUN_LIMIT`].
fn track_run(run: &mut usize, chunk: &[u8]) -> bool {
    let mut segments = chunk.split(|byte| matches!(byte, b'<' | b'>'));
    if let Some(first) = segments.next() {
        *run += first.len();
    }
    for segment in segments {
        if *run > RUN_LIMIT {
            return false;
        }
        *run = segment.len();
    }
    *run <= RUN_LIMIT
}

/// What went wrong while reading a listing: the connection (passed on as
/// it was), or the XML.
fn listing_error(path: &RemotePath, error: &quick_xml::Error) -> Error {
    if let quick_xml::Error::Io(io) = error
        && let Some(inner) = io.get_ref()
        && let Some(error) = inner.downcast_ref::<Error>()
    {
        return match error {
            Error::Disconnected => Error::Disconnected,
            Error::Timeout(what) => Error::Timeout(what),
            other => Error::Remote {
                path: path.clone(),
                message: other.to_string(),
            },
        };
    }
    Error::Remote {
        path: path.clone(),
        message: format!("the listing could not be read: {error}"),
    }
}

/// The name of the entry `href` names in a listing of `folder`; `None`
/// for the folder itself, for anything not right in it, and for names
/// ferge cannot use. The `href` is split before it is decoded: `a%2Fb` is
/// one name, which ferge cannot use, not a folder `a`.
fn child_name(href: &str, folder: &RemotePath) -> Option<EntryName> {
    let raw = href_raw_path(href)?.trim_end_matches('/');
    let (parent, name) = raw.rsplit_once('/')?;
    let (parent, name) = (percent_decode(parent)?, percent_decode(name)?);
    if parent.trim_end_matches('/') != folder.as_str().trim_end_matches('/') {
        tracing::debug!(
            href,
            "leaving out an entry of a WebDAV listing from elsewhere"
        );
        return None;
    }
    match EntryName::new(&name) {
        Ok(name) => Some(name),
        Err(error) => {
            tracing::debug!(href, %error, "leaving out an entry of a WebDAV listing");
            None
        }
    }
}

/// The path of an `href`, which may be a whole URL, still encoded.
fn href_raw_path(href: &str) -> Option<&str> {
    let path = match href.split_once("://") {
        Some((_, rest)) => &rest[rest.find('/')?..],
        None => href,
    };
    path.split(['?', '#']).next()
}

/// The decoded path of an `href`.
fn href_path(href: &str) -> Option<String> {
    percent_decode(href_raw_path(href)?)
}

/// Decodes `%XX` escapes; `None` for broken ones or text that is not
/// UTF-8.
fn percent_decode(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let hex = std::str::from_utf8(bytes.get(index + 1..index + 3)?).ok()?;
            decoded.push(u8::from_str_radix(hex, 16).ok()?);
            index += 3;
        } else {
            decoded.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(decoded).ok()
}

/// The HTTP client for one server. With TLS, it trusts what
/// [`crate::tls::establish`] settled on for it.
fn client(tls: Option<&TlsClient>, options: &WebDavOptions) -> Result<reqwest::Client> {
    let mut builder = reqwest::Client::builder()
        // Several connections carry large transfers better than one
        // multiplexed HTTP/2 connection.
        .http1_only()
        // Straight to the server, as SFTP and FTP go: a proxy from the
        // environment would see the requests, and its certificate would be
        // taken for the server's.
        .no_proxy()
        // Credentials must not wander off to another host.
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(options.connect_timeout)
        .read_timeout(options.read_timeout)
        .pool_idle_timeout(Duration::from_secs(50))
        .tcp_nodelay(true)
        .user_agent(concat!("ferge/", env!("CARGO_PKG_VERSION")));
    if let Some(tls) = tls {
        builder = builder.tls_backend_preconfigured(tls.http_config());
    }
    builder
        .build()
        .map_err(|error| Error::protocol("setting up HTTP", error))
}

/// An answer read whole (at most [`ANSWER_LIMIT`]).
#[derive(Debug)]
struct Answer {
    status: u16,
    body: Bytes,
}

async fn read_answer(mut response: reqwest::Response, base: &str) -> Result<Answer> {
    let status = response.status().as_u16();
    let mut body = bytes::BytesMut::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|error| once_connected(transport_error(base, error)))?
    {
        if body.len() + chunk.len() > ANSWER_LIMIT {
            return Err(Error::protocol(
                "reading the WebDAV server's answer",
                "the answer is larger than 1 MiB",
            ));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(Answer {
        status,
        body: body.freeze(),
    })
}

/// A `PROPFIND` of `url` with depth 0 without a login: any answer at all
/// tells that TLS works.
async fn probe(client: &reqwest::Client, url: &str) -> Result<()> {
    let method = reqwest::Method::from_bytes(b"PROPFIND")
        .map_err(|error| Error::protocol("PROPFIND", error))?;
    let base = url.split('/').take(3).collect::<Vec<_>>().join("/");
    let response = client
        .request(method, url)
        .header("Depth", "0")
        .header(http::header::CONTENT_TYPE, "application/xml; charset=utf-8")
        .body(propfind::REQUEST)
        .send()
        .await
        .map_err(|error| transport_error(&base, error))?;
    // The answer is not needed; reading it lets the connection be reused.
    read_answer(response, &base).await.map(drop)
}

fn propfind_headers(depth: &str) -> [(&'static str, String); 2] {
    [
        ("Depth", depth.to_owned()),
        (
            http::header::CONTENT_TYPE.as_str(),
            "application/xml; charset=utf-8".to_owned(),
        ),
    ]
}

/// The metadata in a `PROPFIND` answer about `path`, or the error the
/// answer stands for.
fn check_answer(answer: &Answer, path: &RemotePath) -> Result<Metadata> {
    match answer.status {
        207 => {}
        404 | 410 => return Err(Error::NotFound { path: path.clone() }),
        403 => return Err(Error::PermissionDenied { path: path.clone() }),
        405 | 501 => {
            return Err(Error::Remote {
                path: path.clone(),
                message: "the server does not speak WebDAV there".into(),
            });
        }
        status => {
            return Err(Error::Remote {
                path: path.clone(),
                message: format!("the server answered with HTTP status {status}"),
            });
        }
    }
    let found = propfind::parse_all(&answer.body)?;
    // The answer about `path` itself; with depth 0 there is only that one.
    // An answer naming it otherwise (a server that ignores case) still says
    // something is there: never take that for nothing.
    let itself = found.iter().position(|found| {
        href_path(&found.href)
            .is_some_and(|href| href.trim_end_matches('/') == path.as_str().trim_end_matches('/'))
    });
    match itself.or_else(|| (!found.is_empty()).then_some(0)) {
        Some(index) => Ok(found[index].metadata.clone()),
        None => Err(Error::Remote {
            path: path.clone(),
            message: "the server's answer names nothing".into(),
        }),
    }
}

/// The error for an unexpected answer about `path`.
fn status_error(response: &reqwest::Response, path: &RemotePath) -> Error {
    let path = path.clone();
    match response.status().as_u16() {
        404 | 410 => Error::NotFound { path },
        403 => Error::PermissionDenied { path },
        423 => Error::Remote {
            path,
            message: "is locked on the server".into(),
        },
        507 => Error::Remote {
            path,
            message: "the server has no space left".into(),
        },
        status => Error::Remote {
            path,
            message: format!("the server answered with HTTP status {status}"),
        },
    }
}

/// `https://host:port`, the port left out where it is the default.
fn base_url(https: bool, host: &str, port: u16) -> String {
    let scheme = if https { "https" } else { "http" };
    let default = if https { 443 } else { 80 };
    let host = if host.contains(':') {
        format!("[{host}]")
    } else {
        host.to_owned()
    };
    if port == default {
        format!("{scheme}://{host}")
    } else {
        format!("{scheme}://{host}:{port}")
    }
}

/// The URL of the file `path`.
fn file_url(base: &str, path: &RemotePath) -> String {
    format!("{base}{}", encode_path(path.as_str()))
}

/// The URL of the folder `path`, which ends in `/`.
fn folder_url(base: &str, path: &RemotePath) -> String {
    let mut url = file_url(base, path);
    if !url.ends_with('/') {
        url.push('/');
    }
    url
}

/// The path of `url` as sent in the request line, for digest logins.
fn uri_of(url: &str) -> &str {
    let after_scheme = url.split_once("://").map_or(url, |(_, rest)| rest);
    after_scheme
        .find('/')
        .map_or("/", |slash| &after_scheme[slash..])
}

/// Percent-encodes a path segment by segment: everything but letters,
/// digits and `-._~`.
fn encode_path(path: &str) -> String {
    use std::fmt::Write as _;
    let mut encoded = String::with_capacity(path.len());
    for byte in path.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~' | b'/') {
            encoded.push(char::from(byte));
        } else {
            let _ = write!(encoded, "%{byte:02X}");
        }
    }
    encoded
}

/// A failure to reach the server or to read its answer.
fn transport_error(target: &str, error: reqwest::Error) -> Error {
    if error.is_connect() {
        Error::Connect {
            target: target.to_owned(),
            source: std::io::Error::other(error.without_url()),
        }
    } else if error.is_timeout() {
        Error::Timeout("WebDAV request")
    } else if error.is_request() || error.is_body() || error.is_decode() {
        tracing::debug!(error = %error.without_url(), "WebDAV connection broke");
        Error::Disconnected
    } else {
        Error::protocol("talking to the WebDAV server", error.without_url())
    }
}

/// `error` of a request made once connected: the server not being there
/// any more is a lost connection, which transfers wait out.
fn once_connected(error: Error) -> Error {
    match error {
        Error::Connect { target, source } => {
            tracing::debug!(%target, %source, "WebDAV server not reachable");
            Error::Disconnected
        }
        error => error,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use async_trait::async_trait;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    use super::*;
    use crate::interaction::{HostKeyDecision, HostKeyPrompt, KeyboardPrompt};

    /// Gives the password `p` and notes every question.
    #[derive(Debug, Default)]
    struct Asked(Mutex<Vec<bool>>);

    #[async_trait]
    impl Interaction for Asked {
        async fn confirm_host_key(&self, _prompt: HostKeyPrompt) -> HostKeyDecision {
            HostKeyDecision::Reject
        }
        async fn key_passphrase(
            &self,
            _key_file: &std::path::Path,
            _retry: bool,
        ) -> Option<SecretString> {
            None
        }
        async fn password(&self, _account: &Account, retry: bool) -> Option<SecretString> {
            self.0.lock().unwrap().push(retry);
            Some(SecretString::from("p"))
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
    }

    /// A server that lets anyone read `/` but asks for a Basic login (`me`,
    /// `p`) before writing: it answers a `PUT` without one at once, before
    /// the body, as Apache does. Returns its port and the bodies it took.
    async fn writes_need_a_login() -> (u16, Arc<Mutex<Vec<(String, usize)>>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let taken = Arc::new(Mutex::new(Vec::new()));
        let stored = Arc::clone(&taken);
        let login = format!(
            "Basic {}",
            <base64ct::Base64 as base64ct::Encoding>::encode_string(b"me:p")
        );
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let (stored, login) = (Arc::clone(&stored), login.clone());
                tokio::spawn(async move {
                    let mut head = Vec::new();
                    let mut byte = [0; 1];
                    while !head.ends_with(b"\r\n\r\n") {
                        if socket.read(&mut byte).await.unwrap_or(0) == 0 {
                            return;
                        }
                        head.push(byte[0]);
                    }
                    let head = String::from_utf8_lossy(&head).into_owned();
                    let mut words = head.split_whitespace();
                    let (method, target) = (words.next().unwrap_or(""), words.next().unwrap_or(""));
                    let header = |name: &str| {
                        head.lines().find_map(|line| {
                            let (key, value) = line.split_once(':')?;
                            key.eq_ignore_ascii_case(name)
                                .then(|| value.trim().to_owned())
                        })
                    };
                    let length: usize = header("content-length")
                        .and_then(|length| length.parse().ok())
                        .unwrap_or(0);
                    let signed = header("authorization").as_deref() == Some(login.as_str());
                    let answer = match (method, target, signed) {
                        ("PROPFIND", "/", _) => {
                            let body = r#"<multistatus xmlns="DAV:"><response><href>/</href><propstat><prop><resourcetype><collection/></resourcetype></prop></propstat></response></multistatus>"#;
                            format!(
                                "HTTP/1.1 207 Multi-Status\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                body.len()
                            )
                        }
                        ("PROPFIND", _, _) => "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".into(),
                        (_, _, false) => "HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: Basic realm=\"x\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".into(),
                        (_, target, true) => {
                            let mut body = vec![0; length];
                            if socket.read_exact(&mut body).await.is_err() {
                                return;
                            }
                            stored.lock().unwrap().push((format!("{method} {target}"), length));
                            "HTTP/1.1 201 Created\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".into()
                        }
                    };
                    let _ = socket.write_all(answer.as_bytes()).await;
                    let _ = socket.shutdown().await;
                    // Whatever is still on its way, as Apache reads it away.
                    let mut rest = [0; 16384];
                    while socket.read(&mut rest).await.unwrap_or(0) > 0 {}
                });
            }
        });
        (port, taken)
    }

    #[tokio::test]
    async fn logs_in_when_writing_needs_it_and_sends_the_upload_again() {
        let (port, taken) = writes_need_a_login().await;
        let dir = tempfile::tempdir().unwrap();
        let known = dir.path().join("known");
        std::fs::write(&known, format!("127.0.0.1:{port} plaintext\n")).unwrap();
        let mut target = WebDavTarget::new("127.0.0.1").unwrap();
        target.port = Some(port);
        target.https = false;
        target.user = Some("me".into());
        let mut options = WebDavOptions::new(&target);
        options.tls_options = TlsOptions {
            system: crate::tls::SystemTrust::Platform,
            known: Some(crate::tls::KnownCertificates::at(&known)),
        };
        let asked = Arc::new(Asked::default());
        let remote = WebDavRemote::connect(options, Arc::clone(&asked) as Arc<dyn Interaction>)
            .await
            .unwrap();
        assert!(asked.0.lock().unwrap().is_empty(), "reading needs no login");
        assert!(remote.account().is_none());

        // The upload goes out without a login, is refused at once and sent
        // again whole once the password is known.
        let file = RemotePath::parse("/f").unwrap();
        let mut writer = remote.open_writer(&file, 0).await.unwrap();
        writer.expect_size(300_000);
        for _ in 0..3 {
            writer.write(Bytes::from(vec![7; 100_000])).await.unwrap();
        }
        assert_eq!(writer.finish().await.unwrap(), 300_000);
        assert_eq!(*asked.0.lock().unwrap(), [false]);
        assert_eq!(remote.account().unwrap().user, "me");
        remote
            .mkdir(&RemotePath::parse("/d").unwrap())
            .await
            .unwrap();
        assert_eq!(asked.0.lock().unwrap().len(), 1, "asked once");
        assert_eq!(
            *taken.lock().unwrap(),
            [("PUT /f".to_owned(), 300_000), ("MKCOL /d/".to_owned(), 0)]
        );
    }

    #[test]
    fn names_come_from_hrefs_of_any_form() {
        let folder = RemotePath::parse("/dav/a b").unwrap();
        assert_eq!(
            child_name("/dav/a%20b/", &folder),
            None,
            "the folder itself"
        );
        assert_eq!(child_name("/dav/a%20b", &folder), None);
        assert_eq!(
            child_name("https://example.org:8443/dav/a%20b/c%C3%A4.txt", &folder)
                .map(|name| name.as_str().to_owned()),
            Some("cä.txt".to_owned())
        );
        assert_eq!(
            child_name("/dav/a%20b/sub/", &folder).map(|name| name.as_str().to_owned()),
            Some("sub".to_owned())
        );
        assert_eq!(child_name("/dav/a%20b/%FF", &folder), None, "not UTF-8");
        assert_eq!(child_name("/dav/a%20b/..", &folder), None);
        assert_eq!(child_name("/dav/a%20b/%2", &folder), None);
        assert_eq!(
            child_name("/dav/a%20b/c%2Fd", &folder),
            None,
            "one name, with a slash"
        );
        assert_eq!(
            child_name("/elsewhere/secret", &folder),
            None,
            "not in the folder"
        );
        assert_eq!(
            child_name("/many", &RemotePath::root()).map(|name| name.as_str().to_owned()),
            Some("many".to_owned())
        );
        assert_eq!(child_name("/", &RemotePath::root()), None);
    }

    #[test]
    fn urls() {
        let path = RemotePath::parse("/a b/ä?#%").unwrap();
        assert_eq!(
            file_url("https://h", &path),
            "https://h/a%20b/%C3%A4%3F%23%25"
        );
        assert_eq!(folder_url("http://h:8", &RemotePath::root()), "http://h:8/");
        assert_eq!(
            folder_url("http://h", &RemotePath::parse("/x").unwrap()),
            "http://h/x/"
        );
        assert_eq!(uri_of("https://[::1]:8443/a%20b/"), "/a%20b/");
        assert_eq!(base_url(true, "::1", 443), "https://[::1]");
        let mut run = 0;
        assert!(track_run(&mut run, b"ab<cde>f"));
        assert_eq!(run, 1);
        assert!(track_run(&mut run, &vec![b'x'; RUN_LIMIT - 1]));
        assert!(!track_run(&mut run, b"yy<"), "too long before the `<`");
        let mut run = 0;
        assert!(!track_run(&mut run, &vec![b'x'; RUN_LIMIT + 1]));
    }
}
