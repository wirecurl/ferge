//! Uploads to WebDAV: one `PUT` whose body streams from the writes, with
//! the size where the copy knows it (some servers take no chunked uploads,
//! and some PHP setups store them empty). Nothing counts as written before
//! the server answered, as an upload that broke off cannot be continued.
//!
//! A server that asks for a login, or for a new digest nonce, answers
//! before it reads the body. The first [`REPLAY_LIMIT`] bytes are kept for
//! that, so the upload is sent again once the login is settled.

use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use bytes::Bytes;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use super::auth::{self, Challenge, Login};
use super::{WebDavRemote, once_connected, status_error, transport_error};
use crate::error::{Error, Result};
use crate::path::RemotePath;
use crate::remote::FileWriter;

/// Chunks on their way into the request body.
const QUEUED: usize = 4;

/// What an upload keeps to send again after the server asked for a login.
const REPLAY_LIMIT: usize = 8 * 1024 * 1024;

/// How a `PUT` ended.
enum Put {
    Done,
    /// The server asked for a login (or a new nonce): sent with `used`.
    Refused {
        used: Option<Arc<Login>>,
        challenges: Vec<Challenge>,
    },
}

pub(super) struct DavWriter {
    remote: WebDavRemote,
    path: RemotePath,
    size: Option<u64>,
    modified: Option<SystemTime>,
    sender: Option<mpsc::Sender<std::io::Result<Bytes>>>,
    request: Option<JoinHandle<Result<Put>>>,
    /// What was written, while it is small enough to send again.
    replay: Option<Vec<Bytes>>,
    replay_bytes: usize,
    written: u64,
    /// Logins and nonces settled for this upload.
    attempts: u32,
}

impl DavWriter {
    pub(super) fn new(remote: WebDavRemote, path: RemotePath) -> Self {
        Self {
            remote,
            path,
            size: None,
            modified: None,
            sender: None,
            request: None,
            replay: Some(Vec::new()),
            replay_bytes: 0,
            written: 0,
            attempts: 0,
        }
    }

    /// Starts the `PUT`, its body fed through a channel.
    fn start(&mut self) {
        let (sender, mut receiver) = mpsc::channel::<std::io::Result<Bytes>>(QUEUED);
        let body =
            reqwest::Body::wrap_stream(futures::stream::poll_fn(move |cx| receiver.poll_recv(cx)));
        let mut headers = vec![
            // Never replace: the copy renames into place itself.
            ("If-None-Match", "*".to_owned()),
            ("Content-Type", "application/octet-stream".to_owned()),
        ];
        if let Some(size) = self.size {
            headers.push(("Content-Length", size.to_string()));
        }
        // Nextcloud and ownCloud keep this as the file's time.
        if let Some(seconds) = self
            .modified
            .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        {
            headers.push(("X-OC-Mtime", seconds.as_secs().to_string()));
        }
        let (remote, path) = (self.remote.clone(), self.path.clone());
        if let Some(request) = self.request.take() {
            request.abort();
        }
        self.request = Some(tokio::spawn(async move {
            put(&remote, &path, &headers, body).await
        }));
        self.sender = Some(sender);
    }

    /// Hands `chunk` to the request; `false` if it ended already.
    async fn send(&mut self, chunk: Bytes) -> bool {
        match &self.sender {
            Some(sender) => sender.send(Ok(chunk)).await.is_ok(),
            None => false,
        }
    }

    /// The outcome of the request, once it ended.
    async fn outcome(&mut self) -> Result<Put> {
        self.sender = None;
        match self.request.take() {
            Some(request) => request.await.unwrap_or(Err(Error::Disconnected)),
            None => Ok(Put::Done),
        }
    }

    /// Settles the login the server asked for and sends what was written so
    /// far again, as long as it was kept; again if the server asks again.
    async fn send_again(
        &mut self,
        mut used: Option<Arc<Login>>,
        mut challenges: Vec<Challenge>,
    ) -> Result<()> {
        loop {
            let Some(chunks) = self.replay.clone() else {
                return Err(self.remote.refused());
            };
            self.remote
                .after_refusal(used.as_ref(), &challenges, &mut self.attempts)
                .await?;
            self.start();
            let mut ended = false;
            for chunk in chunks {
                if !self.send(chunk).await {
                    ended = true;
                    break;
                }
            }
            if !ended {
                return Ok(());
            }
            match self.outcome().await? {
                Put::Done => return Err(ended_early()),
                Put::Refused {
                    used: again,
                    challenges: asked,
                } => (used, challenges) = (again, asked),
            }
        }
    }
}

/// Sends the `PUT` of `path` with `body`.
async fn put(
    remote: &WebDavRemote,
    path: &RemotePath,
    headers: &[(&str, String)],
    body: reqwest::Body,
) -> Result<Put> {
    let inner = &remote.inner;
    let url = super::file_url(&inner.base, path);
    let mut request = inner.client.put(&url);
    for (name, value) in headers {
        request = request.header(*name, value);
    }
    let used = remote.login();
    if let Some(login) = &used {
        request = request.header(
            http::header::AUTHORIZATION,
            login.authorization("PUT", super::uri_of(&url)),
        );
    }
    let response = request
        .body(body)
        .send()
        .await
        .map_err(|error| once_connected(transport_error(&inner.base, error)))?;
    match response.status().as_u16() {
        200..=299 => {
            if let Some(login) = &used {
                login.mark_verified();
            }
            Ok(Put::Done)
        }
        401 => Ok(Put::Refused {
            used,
            challenges: auth::challenges(response.headers()),
        }),
        412 => Err(Error::AlreadyExists { path: path.clone() }),
        409 => Err(Error::NotFound {
            path: path.parent().unwrap_or_else(RemotePath::root),
        }),
        _ => Err(status_error(&response, path)),
    }
}

/// The error for a server that answered success before it had the whole
/// file.
fn ended_early() -> Error {
    Error::protocol("uploading over WebDAV", "the server ended the upload early")
}

/// The error for a file that turned out longer or shorter than expected.
fn changed(path: &RemotePath, written: u64, size: u64) -> Error {
    Error::Remote {
        path: path.clone(),
        message: format!("changed while it was uploaded ({written} bytes instead of {size})"),
    }
}

impl Drop for DavWriter {
    fn drop(&mut self) {
        // An unfinished upload is called off; what the server kept of it is
        // the copy's to delete.
        if let Some(request) = self.request.take() {
            request.abort();
        }
    }
}

#[async_trait]
impl FileWriter for DavWriter {
    async fn write(&mut self, data: Bytes) -> Result<()> {
        let length = data.len() as u64;
        if let Some(size) = self.size
            && self.written + length > size
        {
            return Err(changed(&self.path, self.written + length, size));
        }
        if self.request.is_none() {
            self.start();
        }
        if let Some(replay) = &mut self.replay {
            self.replay_bytes += data.len();
            if self.replay_bytes > REPLAY_LIMIT {
                self.replay = None;
            } else {
                replay.push(data.clone());
            }
        }
        self.written += length;
        if !self.send(data).await {
            // The request ended early: its outcome says why.
            match self.outcome().await? {
                Put::Done => return Err(ended_early()),
                Put::Refused { used, challenges } => self.send_again(used, challenges).await?,
            }
        }
        Ok(())
    }

    fn confirmed(&self) -> u64 {
        // An upload that broke off starts again.
        0
    }

    fn keep_modified(&mut self, time: SystemTime) {
        self.modified = Some(time);
    }

    fn expect_size(&mut self, size: u64) {
        self.size = Some(size);
    }

    async fn finish(mut self: Box<Self>) -> Result<u64> {
        if let Some(size) = self.size
            && size != self.written
        {
            if let Some(request) = self.request.take() {
                request.abort();
            }
            return Err(changed(&self.path, self.written, size));
        }
        if self.request.is_none() {
            // Nothing written: an empty file.
            self.size = Some(0);
            self.start();
        }
        loop {
            match self.outcome().await? {
                Put::Done => return Ok(self.written),
                Put::Refused { used, challenges } => self.send_again(used, challenges).await?,
            }
        }
    }
}
