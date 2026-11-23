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

#[derive(Debug)]
struct Inner {
    options: WebDavOptions,
    client: reqwest::Client,
    /// `https://host:port`.
    base: String,
    /// How requests are signed, if the server asked for a login.
    login: Option<Login>,
    label: String,
    home: RemotePath,
}

/// The most an answer may hold that is read whole (a `PROPFIND` of one
/// entry, an error document).
const ANSWER_LIMIT: usize = 1024 * 1024;

/// Entries handed on at a time while a listing arrives.
const BATCH: usize = 256;

/// The most a listing may send between two `<` or `>`: no name or date is
/// that long, and the XML reader would hold all of it.
const RUN_LIMIT: usize = 1024 * 1024;

impl WebDavRemote {
    /// Connects: settles TLS (asking about an untrusted certificate, or
    /// about plain HTTP), finds the start folder and logs in if the server
    /// asks for it (asking for the password).
    pub async fn connect(
        options: WebDavOptions,
        interaction: Arc<dyn Interaction>,
    ) -> Result<Self> {
        let interaction = interaction.as_ref();
        let server = ServerId::new(&options.host, options.port());
        let base = base_url(options.https, &options.host, options.port());
        let home = options.start.clone().unwrap_or_else(RemotePath::root);
        let probe_url = folder_url(&base, &home);
        let (client, first) = if options.https {
            let (found, _) = tls::establish(&server, &options.tls_options, interaction, |tls| {
                let (options, probe_url) = (&options, &probe_url);
                async move {
                    let client = client(Some(&tls), options)?;
                    // Any answer settles TLS; the login comes next.
                    let answer = propfind(&client, probe_url, "0", None).await?;
                    Ok((client, answer))
                }
            })
            .await?;
            found
        } else {
            tls::allow_plaintext(
                &server,
                "WebDAV",
                "the address asks for plain HTTP (dav://)",
                &options.tls_options,
                interaction,
            )
            .await?;
            let client = client(None, &options)?;
            let answer = propfind(&client, &probe_url, "0", None).await?;
            (client, answer)
        };
        let (login, answer) = log_in(&client, &options, &probe_url, first, interaction).await?;
        let found = check_answer(&answer, &home)?;
        if !found.is_dir() {
            return Err(Error::Remote {
                path: home,
                message: "is not a folder".into(),
            });
        }
        let label = match &options.user {
            Some(user) if login.is_some() => format!("{user}@{}", options.host),
            _ => options.host.clone(),
        };
        tracing::info!(
            remote = %label,
            login = login.as_ref().map_or("none", Login::scheme),
            "WebDAV connection ready"
        );
        Ok(Self {
            inner: Arc::new(Inner {
                options,
                client,
                base,
                login,
                label,
                home,
            }),
        })
    }

    /// The account logged in; `None` if the server asked for no login.
    pub fn account(&self) -> Option<Account> {
        self.inner.login.as_ref()?;
        self.inner.options.account()
    }

    /// Sends a request for `path` (a folder's URL ends in `/`), signed if
    /// logged in. A digest nonce the server found stale is renewed and the
    /// request sent once more.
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
        for attempt in 0..2 {
            let mut request = self.inner.client.request(method.clone(), &url);
            for (name, value) in headers {
                request = request.header(*name, value);
            }
            if let Some(login) = &self.inner.login {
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
                if attempt == 0
                    && let Some(login) = &self.inner.login
                    && login.renew(&challenges)
                {
                    continue;
                }
                return Err(self.refused());
            }
            return Ok(response);
        }
        Err(self.refused())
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
        // `DELETE` takes a folder whole; ferge deletes only empty ones.
        let mut entries = self.list(path);
        while let Some(batch) = entries.next().await {
            if !batch?.is_empty() {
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
    use quick_xml::events::Event;
    use tokio::io::BufReader;
    use tokio_util::io::StreamReader;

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
    let body = response.bytes_stream().map(move |chunk| {
        let chunk = chunk.map_err(|error| {
            std::io::Error::other(once_connected(transport_error(&base, error)))
        })?;
        // Bytes since the last `<` or `>`: the XML reader would hold them.
        if !track_run(&mut run, &chunk) {
            return Err(std::io::Error::other(
                "an element of the listing is too long",
            ));
        }
        Ok(chunk)
    });
    let mut reader =
        quick_xml::reader::NsReader::from_reader(BufReader::new(StreamReader::new(body)));
    let mut multistatus = propfind::Multistatus::default();
    let mut batch = Vec::with_capacity(BATCH);
    let mut total = 0_usize;
    let mut buffer = Vec::new();
    loop {
        let (namespace, event) = reader
            .read_resolved_event_into_async(&mut buffer)
            .await
            .map_err(|error| listing_error(path, &error))?;
        if matches!(event, Event::Eof) {
            break;
        }
        if let Some(found) = multistatus.event(&namespace, &event)
            && let Some(name) = child_name(&found.href, path)
        {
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
        buffer.clear();
    }
    let _ = sender.send(Ok(batch)).await;
    Ok(())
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
/// for the folder itself and for names ferge cannot use.
fn child_name(href: &str, folder: &RemotePath) -> Option<EntryName> {
    let path = href_path(href)?;
    let trimmed = path.trim_end_matches('/');
    if trimmed == folder.as_str().trim_end_matches('/') {
        return None;
    }
    let name = trimmed.rsplit('/').next()?;
    match EntryName::new(name) {
        Ok(name) => Some(name),
        Err(error) => {
            tracing::debug!(href, %error, "leaving out an entry of a WebDAV listing");
            None
        }
    }
}

/// The decoded path of an `href`, which may be a whole URL.
fn href_path(href: &str) -> Option<String> {
    let path = match href.split_once("://") {
        Some((_, rest)) => &rest[rest.find('/')?..],
        None => href,
    };
    let path = path.split(['?', '#']).next()?;
    let mut decoded = Vec::with_capacity(path.len());
    let bytes = path.as_bytes();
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
    headers: http::HeaderMap,
    body: Bytes,
}

async fn read_answer(mut response: reqwest::Response, base: &str) -> Result<Answer> {
    let status = response.status().as_u16();
    let headers = response.headers().clone();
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
        headers,
        body: body.freeze(),
    })
}

/// A `PROPFIND` of `url` with `depth`, read whole, signed with
/// `authorization` if given.
async fn propfind(
    client: &reqwest::Client,
    url: &str,
    depth: &str,
    authorization: Option<String>,
) -> Result<Answer> {
    let mut request = client
        .request(
            reqwest::Method::from_bytes(b"PROPFIND")
                .map_err(|error| Error::protocol("PROPFIND", error))?,
            url,
        )
        .header("Depth", depth)
        .header(http::header::CONTENT_TYPE, "application/xml; charset=utf-8")
        .body(propfind::REQUEST);
    if let Some(authorization) = authorization {
        request = request.header(http::header::AUTHORIZATION, authorization);
    }
    let base = url.split('/').take(3).collect::<Vec<_>>().join("/");
    let response = request
        .send()
        .await
        .map_err(|error| transport_error(&base, error))?;
    read_answer(response, &base).await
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

/// Logs in if the server asks for it (`first` is its answer to a request
/// without a login): with the given password, then asking, three times
/// at most. Returns the login and the server's answer to the request with
/// it.
async fn log_in(
    client: &reqwest::Client,
    options: &WebDavOptions,
    url: &str,
    first: Answer,
    interaction: &dyn Interaction,
) -> Result<(Option<Login>, Answer)> {
    if first.status != 401 {
        return Ok((None, first));
    }
    let Some(account) = options.account() else {
        return Err(Error::Remote {
            path: options.start.clone().unwrap_or_else(RemotePath::root),
            message: "the server asks for a login; put the user in the address (user@host)".into(),
        });
    };
    let failed = || Error::AuthenticationFailed {
        user: account.user.clone(),
        host: options.host.clone(),
    };
    let mut challenges = auth::challenges(&first.headers);
    let mut password = options.password.clone();
    let mut attempt = 0;
    loop {
        let secret = match password.take() {
            Some(secret) => secret,
            None => interaction
                .password(&account, attempt > 0)
                .await
                .ok_or_else(failed)?,
        };
        let Some(login) = Login::new(&account.user, secret, &challenges) else {
            let offered: Vec<_> = challenges.iter().map(|c| c.scheme.as_str()).collect();
            return Err(Error::Remote {
                path: options.start.clone().unwrap_or_else(RemotePath::root),
                message: format!(
                    "the server asks for a login ferge does not speak ({})",
                    offered.join(", ")
                ),
            });
        };
        let answer = propfind(
            client,
            url,
            "0",
            Some(login.authorization("PROPFIND", uri_of(url))),
        )
        .await?;
        if answer.status != 401 {
            return Ok((Some(login), answer));
        }
        attempt += 1;
        if attempt >= 3 {
            return Err(failed());
        }
        challenges = auth::challenges(&answer.headers);
    }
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
    found
        .into_iter()
        .find(|found| {
            href_path(&found.href).is_some_and(|href| {
                href.trim_end_matches('/') == path.as_str().trim_end_matches('/')
            })
        })
        .map(|found| found.metadata)
        .ok_or_else(|| Error::NotFound { path: path.clone() })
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
    use super::*;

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
