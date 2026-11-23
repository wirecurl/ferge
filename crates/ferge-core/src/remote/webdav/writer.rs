//! Uploads to WebDAV: one `PUT` whose body streams from the writes, with
//! the size where the copy knows it (some servers refuse chunked uploads).
//! Nothing counts as written before the server answered, as an upload that
//! broke off cannot be continued.

use std::time::{SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use bytes::Bytes;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use super::{WebDavRemote, once_connected, status_error, transport_error};
use crate::error::{Error, Result};
use crate::path::RemotePath;
use crate::remote::FileWriter;

/// Chunks on their way into the request body.
const QUEUED: usize = 4;

pub(super) struct DavWriter {
    remote: WebDavRemote,
    path: RemotePath,
    size: Option<u64>,
    modified: Option<SystemTime>,
    sender: Option<mpsc::Sender<std::io::Result<Bytes>>>,
    request: Option<JoinHandle<Result<()>>>,
    written: u64,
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
            written: 0,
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
        self.request = Some(tokio::spawn(async move {
            put(&remote, &path, &headers, body).await
        }));
        self.sender = Some(sender);
    }

    /// The outcome of the request, once it ended.
    async fn outcome(&mut self) -> Result<()> {
        match self.request.take() {
            Some(request) => request.await.unwrap_or(Err(Error::Disconnected)),
            None => Ok(()),
        }
    }
}

/// Sends the `PUT` of `path` with `body`.
async fn put(
    remote: &WebDavRemote,
    path: &RemotePath,
    headers: &[(&str, String)],
    body: reqwest::Body,
) -> Result<()> {
    let inner = &remote.inner;
    let url = super::file_url(&inner.base, path);
    let mut request = inner.client.put(&url);
    for (name, value) in headers {
        request = request.header(*name, value);
    }
    if let Some(login) = &inner.login {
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
        200..=299 => Ok(()),
        // The body is gone: it cannot be sent again with a new nonce. The
        // copy tries again, as after a lost connection.
        401 => {
            let challenges = super::auth::challenges(response.headers());
            match &inner.login {
                Some(login) if login.renew(&challenges) => Err(Error::Disconnected),
                _ => Err(remote.refused()),
            }
        }
        412 => Err(Error::AlreadyExists { path: path.clone() }),
        409 => Err(Error::NotFound {
            path: path.parent().unwrap_or_else(RemotePath::root),
        }),
        _ => Err(status_error(&response, path)),
    }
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
        if self.request.is_none() {
            self.start();
        }
        let length = data.len() as u64;
        if let Some(size) = self.size
            && self.written + length > size
        {
            return Err(changed(&self.path, self.written + length, size));
        }
        let sent = match &self.sender {
            Some(sender) => sender.send(Ok(data)).await.is_ok(),
            None => false,
        };
        if !sent {
            // The request ended early: its outcome says why.
            self.sender = None;
            self.outcome().await?;
            return Err(Error::Disconnected);
        }
        self.written += length;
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
        if self.request.is_none() {
            // Nothing written: an empty file.
            self.size = Some(0);
            self.start();
        }
        if let Some(size) = self.size
            && size != self.written
        {
            self.sender = None;
            if let Some(request) = self.request.take() {
                request.abort();
            }
            return Err(changed(&self.path, self.written, size));
        }
        // The end of the body.
        self.sender = None;
        self.outcome().await?;
        Ok(self.written)
    }
}
