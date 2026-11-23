//! S3 and compatible object stores (AWS, Cloudflare R2, Backblaze B2,
//! MinIO), through OpenDAL.
//!
//! Paths are `/bucket/key`: `/` lists the buckets, and below a bucket the
//! prefixes up to the next `/` are folders. A folder exists while
//! something is in it, or as an empty `prefix/` object, which is what
//! making one creates. Objects are written whole and appear only once
//! complete, so a transfer writes straight to the destination; large ones
//! go up in parts, several at a time, and a writer that is dropped before
//! it finishes aborts its upload, so no unseen parts are left to pay for.
//! Renaming a file copies it on the server and deletes the original.
//!
//! OpenDAL makes the requests for objects, over the same HTTP client as
//! ferge's own requests (the bucket list, a bucket's region), which trusts
//! what [`crate::tls`] settled on for the server.

mod endpoint;
mod http;

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use bytes::{Bytes, BytesMut};
use futures::StreamExt as _;
use opendal::options::{CopyOptions, ListOptions, ReaderOptions, WriteOptions};
use opendal::{ErrorKind, HttpTransporter, Operator};
use opendal_http_transport_reqwest::ReqwestTransport;
use secrecy::{ExposeSecret as _, SecretString};
use tokio::sync::mpsc;

use self::http::{Answer, Credentials, Http};
use super::{
    ByteStream, Capabilities, FileWriter, LISTING_LIMIT, ListStream, READ_CHUNK, Remote,
    too_many_entries,
};
use crate::destination::{Destination, Protocol, S3Target};
use crate::entry::{Entry, EntryKind, Metadata};
use crate::error::{Error, Result};
use crate::interaction::{Account, Interaction};
use crate::path::{EntryName, RemotePath};
use crate::tls::{self, ServerId, TlsOptions};

/// How to connect to an S3 endpoint.
#[derive(Clone, Debug)]
pub struct S3Options {
    /// Host name or address of the endpoint.
    pub host: String,
    pub port: Option<u16>,
    /// HTTPS, or plain HTTP after the user agreed.
    pub https: bool,
    /// The access key ID; anonymous if unset.
    pub access_key: Option<String>,
    /// The secret key to try before asking.
    pub secret_key: Option<SecretString>,
    /// The region to sign for; from the endpoint's name or the server if
    /// unset.
    pub region: Option<String>,
    /// The bucket the session starts in, if any.
    pub bucket: Option<String>,
    pub tls_options: TlsOptions,
    /// Upper bound for establishing a connection.
    pub connect_timeout: Duration,
    /// Upper bound for silence while waiting for an answer or data.
    pub read_timeout: Duration,
    /// Size of the parts of a multipart upload. Files up to this size go
    /// up in one request.
    pub part_size: usize,
    /// Parts of one file uploaded at the same time.
    pub parallel_parts: usize,
}

impl S3Options {
    /// Options for `target` with all defaults.
    pub fn new(target: &S3Target) -> Self {
        Self {
            host: target.host.clone(),
            port: target.port,
            https: target.https,
            access_key: target.access_key.clone(),
            secret_key: None,
            region: target.region.clone(),
            bucket: target.bucket().map(str::to_owned),
            tls_options: TlsOptions::default(),
            connect_timeout: Duration::from_secs(15),
            read_timeout: Duration::from_secs(60),
            part_size: 16 * 1024 * 1024,
            parallel_parts: 4,
        }
    }

    fn port(&self) -> u16 {
        self.port.unwrap_or(if self.https { 443 } else { 80 })
    }

    /// The account: the access key at the endpoint. `None` when anonymous.
    fn account(&self) -> Option<Account> {
        Some(Account {
            protocol: Protocol::S3,
            user: self.access_key.clone()?,
            host: self.host.clone(),
            port: self.port(),
        })
    }
}

/// A connection to an S3 endpoint.
#[derive(Clone, Debug)]
pub struct S3Remote {
    inner: Arc<Inner>,
}

#[derive(Debug)]
struct Inner {
    options: S3Options,
    http: Http,
    label: String,
    home: RemotePath,
    /// The region of the endpoint itself, for the bucket list.
    region: String,
    /// The buckets used so far, each with its own operator (OpenDAL
    /// works on one bucket at a time).
    buckets: tokio::sync::Mutex<HashMap<String, Operator>>,
    /// Whether the server takes `If-None-Match: *`, which keeps an upload
    /// from replacing an object. Servers that do not know it ignore it, or
    /// refuse, after which ferge leaves it out.
    conditional_writes: AtomicBool,
}

impl S3Remote {
    /// Connects: settles TLS (asking about an untrusted certificate, or
    /// about plain HTTP), and checks the secret key (asking for it).
    pub async fn connect(options: S3Options, interaction: Arc<dyn Interaction>) -> Result<Self> {
        let interaction = interaction.as_ref();
        let server = ServerId::new(&options.host, options.port());
        let base = endpoint::base_url(options.https, &options.host, options.port());
        let client = if options.https {
            let (client, _) = tls::establish(&server, &options.tls_options, interaction, |tls| {
                let (options, base) = (&options, &base);
                async move {
                    let client = http::client(Some(&tls), options)?;
                    // Any answer settles TLS; the credentials come next.
                    let probe = Http {
                        client: client.clone(),
                        base: base.clone(),
                        credentials: None,
                    };
                    probe.send(::http::Method::HEAD, "/", "us-east-1").await?;
                    Ok(client)
                }
            })
            .await?;
            client
        } else {
            tls::allow_plaintext(
                &server,
                "S3",
                "the address asks for plain HTTP (s3+http://)",
                &options.tls_options,
                interaction,
            )
            .await?;
            http::client(None, &options)?
        };
        let mut region = options
            .region
            .clone()
            .or_else(|| endpoint::region_of_host(&options.host))
            .unwrap_or_else(|| "us-east-1".to_owned());
        let mut http = Http {
            client,
            base,
            credentials: None,
        };
        if let Some(account) = options.account() {
            let (credentials, found) =
                log_in(&http, &options, &account, &region, interaction).await?;
            http.credentials = Some(Arc::new(credentials));
            if let Some(found) = found {
                region = found;
            }
        }
        let home = match &options.bucket {
            Some(bucket) => RemotePath::root().join(&EntryName::new(bucket)?),
            None => RemotePath::root(),
        };
        let label = match options.account() {
            Some(account) => account.to_string(),
            None => options.host.clone(),
        };
        tracing::info!(remote = %label, %region, "S3 connection ready");
        Ok(Self {
            inner: Arc::new(Inner {
                options,
                http,
                label,
                home,
                region,
                buckets: tokio::sync::Mutex::new(HashMap::new()),
                conditional_writes: AtomicBool::new(true),
            }),
        })
    }

    /// The account logged in; `None` for anonymous access.
    pub fn account(&self) -> Option<Account> {
        self.inner.options.account()
    }

    /// The operator for `bucket`, made on first use: in the bucket's
    /// region, which the server tells unless the address does.
    async fn bucket(&self, bucket: &str) -> Result<Operator> {
        let mut buckets = self.inner.buckets.lock().await;
        if let Some(operator) = buckets.get(bucket) {
            return Ok(operator.clone());
        }
        let region = self.bucket_region(bucket).await?;
        let options = &self.inner.options;
        let host = if endpoint::is_aws(&options.host)
            && endpoint::region_of_host(&options.host).as_deref() != Some(region.as_str())
        {
            endpoint::aws_endpoint(&region)
        } else {
            options.host.clone()
        };
        let mut builder = opendal::services::S3::default()
            .bucket(bucket)
            .root("/")
            .endpoint(&endpoint::base_url(options.https, &host, options.port()))
            .region(&region)
            // Nothing from the environment, ~/.aws or the instance metadata:
            // only what the address and the user said.
            .disable_config_load()
            .disable_ec2_metadata();
        if endpoint::virtual_host(&host, bucket) {
            builder = builder.enable_virtual_host_style();
        }
        builder = match &self.inner.http.credentials {
            Some(credentials) => builder
                .access_key_id(&credentials.access_key)
                .secret_access_key(credentials.secret_key.expose_secret()),
            None => builder.skip_signature(),
        };
        let operator =
            Operator::new(builder).map_err(|error| Error::protocol("setting up S3", error))?;
        let transport = HttpTransporter::new(ReqwestTransport::new(self.inner.http.client.clone()));
        let context = operator.base_context().with_http_transport(transport);
        let operator = operator.with_context(context);
        tracing::debug!(bucket, %region, %host, "S3 bucket");
        buckets.insert(bucket.to_owned(), operator.clone());
        Ok(operator)
    }

    /// The region of `bucket`: as given, from the endpoint's name where it
    /// says it for every bucket (R2, B2), or as the server tells.
    async fn bucket_region(&self, bucket: &str) -> Result<String> {
        let options = &self.inner.options;
        if let Some(region) = &options.region {
            return Ok(region.clone());
        }
        if !endpoint::is_aws(&options.host)
            && let Some(region) = endpoint::region_of_host(&options.host)
        {
            return Ok(region);
        }
        let answer = self
            .inner
            .http
            .send(
                ::http::Method::HEAD,
                &format!("/{}", encode_segment(bucket)),
                &self.inner.region,
            )
            .await?;
        if let Some(region) = answer.header("x-amz-bucket-region") {
            return Ok(region.to_owned());
        }
        match answer.status {
            404 => Err(Error::NotFound {
                path: RemotePath::root().join(&EntryName::new(bucket)?),
            }),
            _ => Ok(self.inner.region.clone()),
        }
    }

    /// The buckets, as folders.
    async fn list_buckets(&self) -> Result<Vec<Entry>> {
        let answer = self
            .inner
            .http
            .send(::http::Method::GET, "/", &self.inner.region)
            .await?;
        if !answer.is_success() {
            let root = RemotePath::root();
            return Err(match answer.status {
                403 => Error::Remote {
                    path: root,
                    message: format!(
                        "the buckets cannot be listed with this key ({}); put the bucket \
                         in the address",
                        answer.message()
                    ),
                },
                _ => Error::Remote {
                    path: root,
                    message: answer.message(),
                },
            });
        }
        Ok(http::parse_buckets(&answer.body)?
            .into_iter()
            .filter_map(|bucket| {
                Some(Entry {
                    name: EntryName::new(&bucket.name).ok()?,
                    metadata: Metadata {
                        kind: EntryKind::Directory,
                        size: 0,
                        modified: bucket.created,
                        permissions: None,
                    },
                })
            })
            .collect())
    }

    /// Metadata of the object or folder `key` in `bucket`.
    async fn object_metadata(
        &self,
        path: &RemotePath,
        bucket: &str,
        key: &str,
    ) -> Result<Metadata> {
        let operator = self.bucket(bucket).await?;
        match operator.stat(key).await {
            Ok(metadata) => Ok(file_metadata(&metadata)),
            Err(error) if error.kind() == ErrorKind::NotFound => {
                if self
                    .folder_exists(&operator, key)
                    .await
                    .map_err(|error| object_error(path, &error))?
                {
                    Ok(directory())
                } else {
                    Err(Error::NotFound { path: path.clone() })
                }
            }
            Err(error) => Err(object_error(path, &error)),
        }
    }

    /// Whether anything is below `key/`, its marker included.
    async fn folder_exists(&self, operator: &Operator, key: &str) -> opendal::Result<bool> {
        let entries = operator
            .list_options(
                &format!("{key}/"),
                ListOptions {
                    limit: Some(1),
                    ..ListOptions::default()
                },
            )
            .await?;
        Ok(!entries.is_empty())
    }

    /// Fails with [`Error::AlreadyExists`] if a file or folder is at `path`.
    async fn ensure_free(&self, path: &RemotePath, bucket: &str, key: &str) -> Result<()> {
        match self.object_metadata(path, bucket, key).await {
            Ok(_) => Err(Error::AlreadyExists { path: path.clone() }),
            Err(Error::NotFound { .. }) => Ok(()),
            Err(error) => Err(error),
        }
    }

    /// A writer for `path`, which must be in a bucket.
    async fn writer(&self, path: &RemotePath, replace: bool) -> Result<Box<dyn FileWriter>> {
        let Place::Object { bucket, key } = place(path) else {
            return Err(Error::Remote {
                path: path.clone(),
                message: "files go into a bucket".into(),
            });
        };
        let operator = self.bucket(bucket).await?;
        Ok(Box::new(S3Writer {
            remote: self.clone(),
            operator,
            key: key.to_owned(),
            path: path.clone(),
            replace,
            modified: None,
            writer: None,
            conditional: false,
            written: 0,
        }))
    }

    /// Copies the file `from` to `to` on the server; replaces `to` only if
    /// `replace`.
    async fn copy_object(&self, from: &RemotePath, to: &RemotePath, replace: bool) -> Result<()> {
        let (
            Place::Object {
                bucket,
                key: source,
            },
            Place::Object {
                bucket: into,
                key: target,
            },
        ) = (place(from), place(to))
        else {
            return Err(Error::Unsupported("renaming buckets"));
        };
        if bucket != into {
            return Err(Error::Unsupported(
                "moving files between buckets by renaming",
            ));
        }
        let metadata = self.object_metadata(from, bucket, source).await?;
        if metadata.is_dir() {
            return Err(Error::Unsupported(
                "renaming folders on S3 (copy the folder, then delete it)",
            ));
        }
        if !replace {
            // Servers that ignore the condition would replace it.
            self.ensure_free(to, bucket, target).await?;
        }
        let operator = self.bucket(bucket).await?;
        let conditional = !replace && self.inner.conditional_writes.load(Ordering::Relaxed);
        let options = CopyOptions {
            if_not_exists: conditional,
            ..CopyOptions::default()
        };
        match operator.copy_options(source, target, options).await {
            Ok(_) => Ok(()),
            Err(error) if conditional && is_not_implemented(&error) => {
                self.inner
                    .conditional_writes
                    .store(false, Ordering::Relaxed);
                operator
                    .copy(source, target)
                    .await
                    .map(drop)
                    .map_err(|error| object_error(to, &error))
            }
            Err(error) => Err(object_error(to, &error)),
        }
    }
}

/// Checks the secret key for `account` with a signed request for the
/// bucket list, asking the user for it (again) while the server rejects
/// it. Returns the credentials, and the region the server says it signs
/// for, if it told.
async fn log_in(
    http: &Http,
    options: &S3Options,
    account: &Account,
    region: &str,
    interaction: &dyn Interaction,
) -> Result<(Credentials, Option<String>)> {
    let failed = || Error::AuthenticationFailed {
        user: account.user.clone(),
        host: options.host.clone(),
    };
    let mut region = region.to_owned();
    let mut found = None;
    let mut attempt = 0;
    let mut secret = options.secret_key.clone();
    loop {
        let secret_key = match secret.take() {
            Some(secret) => secret,
            None => interaction
                .password(account, attempt > 0)
                .await
                .ok_or_else(failed)?,
        };
        let credentials = Credentials {
            access_key: account.user.clone(),
            secret_key,
        };
        let signed = Http {
            credentials: Some(Arc::new(credentials.clone())),
            ..http.clone()
        };
        let answer = signed.send(::http::Method::GET, "/", &region).await?;
        match verdict(&answer) {
            Verdict::Accepted => return Ok((credentials, found)),
            Verdict::Rejected => {
                attempt += 1;
                if attempt >= 3 {
                    return Err(failed());
                }
            }
            Verdict::OtherRegion(other) if found.is_none() => {
                // Signed for the wrong region: once more for the right one,
                // with the same key.
                tracing::debug!(%other, "the S3 endpoint signs for another region");
                region.clone_from(&other);
                found = Some(other);
                secret = Some(credentials.secret_key);
            }
            Verdict::OtherRegion(_) | Verdict::Failed => {
                return Err(Error::Remote {
                    path: RemotePath::root(),
                    message: answer.message(),
                });
            }
        }
    }
}

/// What the answer to the signed bucket list says about the key.
enum Verdict {
    /// The key is valid (even if it may not list the buckets).
    Accepted,
    /// The key or the secret is wrong.
    Rejected,
    /// The request must be signed for this region.
    OtherRegion(String),
    /// Something else went wrong.
    Failed,
}

fn verdict(answer: &Answer) -> Verdict {
    if answer.is_success() {
        return Verdict::Accepted;
    }
    let code = answer.code().unwrap_or_default();
    match code.as_str() {
        "InvalidAccessKeyId"
        | "SignatureDoesNotMatch"
        | "InvalidToken"
        | "InvalidSecurity"
        | "AuthFailure"
        | "Unauthorized" => Verdict::Rejected,
        "AuthorizationHeaderMalformed" | "AuthorizationQueryParametersError" => {
            match answer
                .header("x-amz-bucket-region")
                .map(str::to_owned)
                .or_else(|| http_region(answer))
            {
                Some(region) => Verdict::OtherRegion(region),
                None => Verdict::Failed,
            }
        }
        // The key is fine but may not list buckets.
        "AccessDenied" | "AllAccessDisabled" => Verdict::Accepted,
        _ if answer.status == 401 => Verdict::Rejected,
        _ if answer.status == 403 => Verdict::Accepted,
        _ => Verdict::Failed,
    }
}

/// The region an `AuthorizationHeaderMalformed` error names.
fn http_region(answer: &Answer) -> Option<String> {
    let text = String::from_utf8_lossy(&answer.body);
    let start = text.find("<Region>")? + "<Region>".len();
    let end = text[start..].find("</Region>")? + start;
    let region = text[start..end].trim();
    (!region.is_empty()).then(|| region.to_owned())
}

/// Where a path points.
enum Place<'a> {
    /// The bucket list.
    Root,
    Bucket(&'a str),
    /// An object or a folder (a prefix) in a bucket.
    Object {
        bucket: &'a str,
        key: &'a str,
    },
}

fn place(path: &RemotePath) -> Place<'_> {
    let rest = path.as_str().trim_start_matches('/');
    if rest.is_empty() {
        return Place::Root;
    }
    match rest.split_once('/') {
        None => Place::Bucket(rest),
        Some((bucket, key)) => Place::Object { bucket, key },
    }
}

/// Percent-encodes a path segment for a URL.
fn encode_segment(segment: &str) -> String {
    use std::fmt::Write as _;
    let mut encoded = String::with_capacity(segment.len());
    for byte in segment.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            encoded.push(char::from(byte));
        } else {
            let _ = write!(encoded, "%{byte:02X}");
        }
    }
    encoded
}

fn directory() -> Metadata {
    Metadata {
        kind: EntryKind::Directory,
        size: 0,
        modified: None,
        permissions: None,
    }
}

/// The metadata key ferge (and rclone) keep the source's modification
/// time under: `x-amz-meta-mtime`, seconds since 1970 with a fraction.
const MTIME: &str = "mtime";

/// A file's metadata: its modification time as recorded when it was
/// uploaded, or else when it was uploaded.
fn file_metadata(metadata: &opendal::Metadata) -> Metadata {
    let recorded = metadata
        .user_metadata()
        .and_then(|user| user.get(MTIME))
        .and_then(parse_mtime);
    Metadata {
        kind: EntryKind::File,
        size: metadata.content_length(),
        modified: recorded.or_else(|| metadata.last_modified().map(SystemTime::from)),
        permissions: None,
    }
}

/// `1700000000.5` (rclone writes up to nine decimals).
fn parse_mtime(text: &str) -> Option<SystemTime> {
    let text = text.trim();
    let (seconds, fraction) = text.split_once('.').unwrap_or((text, ""));
    let seconds: u64 = seconds.parse().ok()?;
    let digits: String = fraction.chars().take(9).collect();
    if !digits.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let nanos = if digits.is_empty() {
        0
    } else {
        let scale = 10_u32.pow(9 - u32::try_from(digits.len()).ok()?);
        digits.parse::<u32>().ok()? * scale
    };
    UNIX_EPOCH.checked_add(Duration::new(seconds, nanos))
}

fn format_mtime(time: SystemTime) -> Option<String> {
    let since = time.duration_since(UNIX_EPOCH).ok()?;
    Some(format!("{}.{:09}", since.as_secs(), since.subsec_nanos()))
}

/// Whether the server does not know a request (a condition it was
/// given): `NotImplemented`, with HTTP status 501.
fn is_not_implemented(error: &opendal::Error) -> bool {
    error.kind() == ErrorKind::Unsupported
        || s3_field(error, "code").as_deref() == Some("NotImplemented")
}

/// An OpenDAL error of an operation on `path`.
fn object_error(path: &RemotePath, error: &opendal::Error) -> Error {
    let path = path.clone();
    match error.kind() {
        ErrorKind::NotFound => Error::NotFound { path },
        ErrorKind::ConfigInvalid if error.to_string().contains("NoSuchBucket") => {
            Error::NotFound { path }
        }
        ErrorKind::PermissionDenied => Error::PermissionDenied { path },
        ErrorKind::AlreadyExists | ErrorKind::ConditionNotMatch => Error::AlreadyExists { path },
        ErrorKind::IsADirectory => Error::Remote {
            path,
            message: "is a folder".into(),
        },
        _ if error.is_temporary() => {
            tracing::debug!(%path, %error, "S3 request failed for now");
            Error::Disconnected
        }
        _ => Error::Remote {
            path,
            message: describe(error),
        },
    }
}

/// The server's words in an OpenDAL error (which carries the S3 error
/// document as `S3Error { code: …, message: … }`), else its message.
fn describe(error: &opendal::Error) -> String {
    s3_field(error, "message")
        .or_else(|| s3_field(error, "code"))
        .unwrap_or_else(|| error.message().to_owned())
}

/// A field of the S3 error document in an OpenDAL error.
fn s3_field(error: &opendal::Error, name: &str) -> Option<String> {
    let text = error.message().strip_prefix("S3Error {")?;
    let start = text.find(&format!(" {name}: \""))? + name.len() + 4;
    let end = text[start..].find('"')? + start;
    let value = &text[start..end];
    (!value.is_empty()).then(|| value.to_owned())
}

/// Entries a listing asks for per request, the most S3 sends; each page
/// goes to the UI as soon as it arrives.
const PAGE: usize = 1000;

#[async_trait]
impl Remote for S3Remote {
    fn label(&self) -> &str {
        &self.inner.label
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            resume_writes: false,
            atomic_writes: true,
            set_modified: false,
            permissions: false,
        }
    }

    fn destination(&self) -> Option<Destination> {
        let options = &self.inner.options;
        let mut target = S3Target::new(&options.host).ok()?;
        target.port = Some(options.port());
        target.https = options.https;
        target.access_key.clone_from(&options.access_key);
        target.region.clone_from(&options.region);
        Some(Destination::S3(target))
    }

    async fn home_dir(&self) -> Result<RemotePath> {
        Ok(self.inner.home.clone())
    }

    async fn canonicalize(&self, path: &RemotePath) -> Result<RemotePath> {
        // No links on S3.
        Ok(path.clone())
    }

    fn list(&self, path: &RemotePath) -> ListStream {
        let (sender, receiver) = mpsc::channel(4);
        let remote = self.clone();
        let path = path.clone();
        tokio::spawn(async move {
            if let Err(error) = list_into(&remote, &path, &sender).await {
                let _ = sender.send(Err(error)).await;
            }
        });
        receiver_stream(receiver)
    }

    async fn stat(&self, path: &RemotePath) -> Result<Metadata> {
        match place(path) {
            Place::Root => Ok(directory()),
            Place::Bucket(bucket) => {
                let operator = self.bucket(bucket).await?;
                operator
                    .list_options(
                        "",
                        ListOptions {
                            limit: Some(1),
                            ..ListOptions::default()
                        },
                    )
                    .await
                    .map_err(|error| object_error(path, &error))?;
                Ok(directory())
            }
            Place::Object { bucket, key } => self.object_metadata(path, bucket, key).await,
        }
    }

    async fn lstat(&self, path: &RemotePath) -> Result<Metadata> {
        self.stat(path).await
    }

    async fn read_from(&self, path: &RemotePath, offset: u64) -> Result<ByteStream> {
        let Place::Object { bucket, key } = place(path) else {
            return Err(Error::Remote {
                path: path.clone(),
                message: "is a folder".into(),
            });
        };
        let operator = self.bucket(bucket).await?;
        let reader = operator
            .reader_options(key, ReaderOptions::default())
            .await
            .map_err(|error| object_error(path, &error))?;
        let mut stream = reader
            .into_bytes_stream(offset..)
            .await
            .map_err(|error| object_error(path, &error))?;
        // The first answer tells whether the object is there at all.
        let first = match stream.next().await {
            None => return Ok(futures::stream::empty().boxed()),
            Some(Ok(first)) => first,
            Some(Err(error)) => {
                return match read_error(path, error) {
                    // Asked to go on at the very end.
                    Error::Remote { .. }
                        if offset > 0 && at_end(&self.stat(path).await, offset) =>
                    {
                        Ok(futures::stream::empty().boxed())
                    }
                    error => Err(error),
                };
            }
        };
        let (sender, receiver) = mpsc::channel::<Result<Bytes>>(4);
        let path = path.clone();
        tokio::spawn(async move {
            let mut buffer = BytesMut::with_capacity(READ_CHUNK);
            buffer.extend_from_slice(&first);
            loop {
                if buffer.len() >= READ_CHUNK {
                    let chunk = buffer.split_to(READ_CHUNK).freeze();
                    if sender.send(Ok(chunk)).await.is_err() {
                        return;
                    }
                    continue;
                }
                match stream.next().await {
                    Some(Ok(bytes)) => buffer.extend_from_slice(&bytes),
                    Some(Err(error)) => {
                        let _ = sender.send(Err(read_error(&path, error))).await;
                        return;
                    }
                    None => break,
                }
            }
            if !buffer.is_empty() {
                let _ = sender.send(Ok(buffer.freeze())).await;
            }
        });
        Ok(receiver_stream(receiver))
    }

    async fn open_writer(&self, path: &RemotePath, offset: u64) -> Result<Box<dyn FileWriter>> {
        if offset > 0 {
            return Err(Error::Unsupported("going on with an upload to S3"));
        }
        self.writer(path, false).await
    }

    async fn open_replacing_writer(&self, path: &RemotePath) -> Result<Box<dyn FileWriter>> {
        self.writer(path, true).await
    }

    async fn rename(&self, from: &RemotePath, to: &RemotePath) -> Result<()> {
        self.copy_object(from, to, false).await?;
        self.delete_file(from).await
    }

    async fn rename_replace(&self, from: &RemotePath, to: &RemotePath) -> Result<()> {
        self.copy_object(from, to, true).await?;
        self.delete_file(from).await
    }

    async fn set_modified(&self, _path: &RemotePath, _time: SystemTime) -> Result<()> {
        Err(Error::Unsupported("changing the time of an S3 object"))
    }

    async fn delete_file(&self, path: &RemotePath) -> Result<()> {
        let Place::Object { bucket, key } = place(path) else {
            return Err(Error::Unsupported("deleting buckets"));
        };
        let operator = self.bucket(bucket).await?;
        operator
            .delete(key)
            .await
            .map_err(|error| object_error(path, &error))
    }

    async fn delete_dir(&self, path: &RemotePath) -> Result<()> {
        let Place::Object { bucket, key } = place(path) else {
            return Err(Error::Unsupported("deleting buckets"));
        };
        let operator = self.bucket(bucket).await?;
        let marker = format!("{key}/");
        let entries = operator
            .list_options(
                &marker,
                ListOptions {
                    limit: Some(2),
                    ..ListOptions::default()
                },
            )
            .await
            .map_err(|error| object_error(path, &error))?;
        if entries.is_empty() {
            return Err(Error::NotFound { path: path.clone() });
        }
        if entries.iter().any(|entry| entry.path() != marker) {
            return Err(Error::Remote {
                path: path.clone(),
                message: "the folder is not empty".into(),
            });
        }
        operator
            .delete(&marker)
            .await
            .map_err(|error| object_error(path, &error))
    }

    async fn mkdir(&self, path: &RemotePath) -> Result<()> {
        let Place::Object { bucket, key } = place(path) else {
            return Err(Error::Unsupported("making buckets"));
        };
        self.ensure_free(path, bucket, key).await?;
        let operator = self.bucket(bucket).await?;
        // OpenDAL writes the empty `key/` object.
        operator
            .create_dir(&format!("{key}/"))
            .await
            .map_err(|error| object_error(path, &error))
    }

    async fn chmod(&self, _path: &RemotePath, _mode: u32) -> Result<()> {
        Err(Error::Unsupported("permissions on S3"))
    }
}

/// Whether a file of `metadata` ends at `offset`.
fn at_end(metadata: &Result<Metadata>, offset: u64) -> bool {
    matches!(metadata, Ok(metadata) if metadata.kind == EntryKind::File && metadata.size == offset)
}

/// An error while reading `path`, which OpenDAL hands over as an I/O
/// error.
fn read_error(path: &RemotePath, error: std::io::Error) -> Error {
    let kind = error.kind();
    match error.into_inner() {
        Some(inner) => match inner.downcast::<opendal::Error>() {
            Ok(error) => object_error(path, &error),
            Err(inner) => {
                tracing::debug!(%path, error = %inner, "S3 download broke off");
                Error::Disconnected
            }
        },
        None if kind == std::io::ErrorKind::NotFound => Error::NotFound { path: path.clone() },
        None => Error::Disconnected,
    }
}

fn receiver_stream<T: Send + 'static>(
    mut receiver: mpsc::Receiver<T>,
) -> futures::stream::BoxStream<'static, T> {
    futures::stream::poll_fn(move |cx| receiver.poll_recv(cx)).boxed()
}

/// Lists `path` into `sender`: the buckets at `/`, else the folders and
/// files of a prefix, a page at a time.
async fn list_into(
    remote: &S3Remote,
    path: &RemotePath,
    sender: &mpsc::Sender<Result<Vec<Entry>>>,
) -> Result<()> {
    let (bucket, prefix) = match place(path) {
        Place::Root => {
            let buckets = remote.list_buckets().await?;
            let _ = sender.send(Ok(buckets)).await;
            return Ok(());
        }
        Place::Bucket(bucket) => (bucket, String::new()),
        Place::Object { bucket, key } => (bucket, format!("{key}/")),
    };
    let operator = remote.bucket(bucket).await?;
    let lister = operator
        .lister_options(
            &prefix,
            ListOptions {
                limit: Some(PAGE),
                ..ListOptions::default()
            },
        )
        .await
        .map_err(|error| object_error(path, &error))?;
    let mut pages = lister.ready_chunks(PAGE);
    let mut total = 0_usize;
    let mut seen_any = false;
    while let Some(page) = pages.next().await {
        let mut entries = Vec::with_capacity(page.len());
        let mut failure = None;
        for entry in page {
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => {
                    failure = Some(object_error(path, &error));
                    break;
                }
            };
            seen_any = true;
            let Some(rest) = entry.path().strip_prefix(&prefix) else {
                continue;
            };
            let (name, kind) = match rest.strip_suffix('/') {
                Some(name) => (name, EntryKind::Directory),
                None => (rest, EntryKind::File),
            };
            // The folder's own marker, and keys with empty or unusable
            // names (`a//b`, `.`).
            let Ok(name) = EntryName::new(name) else {
                continue;
            };
            let metadata = match kind {
                EntryKind::Directory => directory(),
                _ => file_metadata(entry.metadata()),
            };
            entries.push(Entry { name, metadata });
        }
        total += entries.len();
        if total > LISTING_LIMIT {
            return Err(too_many_entries(path));
        }
        if !entries.is_empty() && sender.send(Ok(entries)).await.is_err() {
            return Ok(());
        }
        if let Some(error) = failure {
            return Err(error);
        }
    }
    if !seen_any && !prefix.is_empty() {
        // Nothing has this prefix: no such folder, unless it is a file.
        return Err(match remote.stat(path).await {
            Ok(metadata) if !metadata.is_dir() => Error::Remote {
                path: path.clone(),
                message: "is not a folder".into(),
            },
            Ok(_) => return Ok(()),
            Err(error) => error,
        });
    }
    Ok(())
}

/// An upload. The object is made on the first write (or at the end, if
/// nothing is written), with the modification time handed over before;
/// files larger than a part go up in parts, several at a time.
struct S3Writer {
    remote: S3Remote,
    operator: Operator,
    key: String,
    path: RemotePath,
    replace: bool,
    modified: Option<SystemTime>,
    writer: Option<opendal::Writer>,
    /// Whether the upload asked for `If-None-Match: *`.
    conditional: bool,
    written: u64,
}

impl S3Writer {
    async fn writer(&mut self) -> Result<&mut opendal::Writer> {
        if self.writer.is_none() {
            let inner = &self.remote.inner;
            self.conditional = !self.replace && inner.conditional_writes.load(Ordering::Relaxed);
            let mut options = WriteOptions {
                if_not_exists: self.conditional,
                concurrent: inner.options.parallel_parts.max(1),
                chunk: Some(inner.options.part_size),
                ..WriteOptions::default()
            };
            if let Some(mtime) = self.modified.and_then(format_mtime) {
                options.user_metadata = Some(HashMap::from([(MTIME.to_owned(), mtime)]));
            }
            let writer = self
                .operator
                .writer_options(&self.key, options)
                .await
                .map_err(|error| object_error(&self.path, &error))?;
            self.writer = Some(writer);
        }
        self.writer.as_mut().ok_or(Error::Disconnected)
    }
}

impl std::fmt::Debug for S3Writer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("S3Writer")
            .field("path", &self.path)
            .field("written", &self.written)
            .finish_non_exhaustive()
    }
}

impl Drop for S3Writer {
    fn drop(&mut self) {
        // Abandoned before it finished: abort the upload, so that no parts
        // are left behind (unseen, but stored and paid for).
        if let Some(mut writer) = self.writer.take()
            && let Ok(runtime) = tokio::runtime::Handle::try_current()
        {
            let path = self.path.clone();
            runtime.spawn(async move {
                if let Err(error) = writer.abort().await {
                    tracing::debug!(%path, %error, "could not abort the S3 upload");
                }
            });
        }
    }
}

#[async_trait]
impl FileWriter for S3Writer {
    async fn write(&mut self, data: Bytes) -> Result<()> {
        let length = data.len() as u64;
        let path = self.path.clone();
        self.writer()
            .await?
            .write(data)
            .await
            .map_err(|error| object_error(&path, &error))?;
        self.written += length;
        Ok(())
    }

    /// Nothing: an object that was not finished is not there at all.
    fn confirmed(&self) -> u64 {
        0
    }

    fn keep_modified(&mut self, time: SystemTime) {
        self.modified = Some(time);
    }

    async fn finish(mut self: Box<Self>) -> Result<u64> {
        let path = self.path.clone();
        let writer = self.writer().await?;
        let result = writer.close().await;
        self.writer = None;
        match result {
            Ok(_) => Ok(self.written),
            Err(error) if self.conditional && is_not_implemented(&error) => {
                // Nothing was written; the next attempt goes without the
                // condition.
                tracing::debug!(%path, %error, "the server does not take If-None-Match");
                self.remote
                    .inner
                    .conditional_writes
                    .store(false, Ordering::Relaxed);
                Err(Error::Remote {
                    path,
                    message: "the server refused to write only if the file is new; trying \
                              again writes without that condition"
                        .into(),
                })
            }
            Err(error) => Err(object_error(&path, &error)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_point_at_buckets_and_objects() {
        let path = |text: &str| RemotePath::parse(text).unwrap();
        assert!(matches!(place(&path("/")), Place::Root));
        assert!(matches!(place(&path("/photos")), Place::Bucket("photos")));
        assert!(matches!(
            place(&path("/photos/2024/a.jpg")),
            Place::Object {
                bucket: "photos",
                key: "2024/a.jpg"
            }
        ));
    }

    #[test]
    fn modification_times_as_rclone_writes_them() {
        let time = UNIX_EPOCH + Duration::new(1_700_000_000, 500_000_000);
        assert_eq!(format_mtime(time).as_deref(), Some("1700000000.500000000"));
        assert_eq!(parse_mtime("1700000000.5"), Some(time));
        assert_eq!(parse_mtime("1700000000.500000000"), Some(time));
        assert_eq!(
            parse_mtime("1700000000"),
            Some(UNIX_EPOCH + Duration::from_secs(1_700_000_000))
        );
        assert_eq!(parse_mtime("soon"), None);
        assert_eq!(parse_mtime("1.x"), None);
    }

    #[test]
    fn segments_are_encoded() {
        assert_eq!(encode_segment("my-bucket.v2"), "my-bucket.v2");
        assert_eq!(encode_segment("a b/ü"), "a%20b%2F%C3%BC");
    }

    #[test]
    fn answers_say_whether_the_key_works() {
        let answer = |status, body: &'static str| Answer {
            status,
            headers: ::http::HeaderMap::new(),
            body: Bytes::from_static(body.as_bytes()),
        };
        assert!(matches!(verdict(&answer(200, "")), Verdict::Accepted));
        assert!(matches!(
            verdict(&answer(
                403,
                "<Error><Code>SignatureDoesNotMatch</Code></Error>"
            )),
            Verdict::Rejected
        ));
        assert!(matches!(
            verdict(&answer(403, "<Error><Code>AccessDenied</Code></Error>")),
            Verdict::Accepted
        ));
        match verdict(&answer(
            400,
            "<Error><Code>AuthorizationHeaderMalformed</Code><Region>eu-west-1</Region></Error>",
        )) {
            Verdict::OtherRegion(region) => assert_eq!(region, "eu-west-1"),
            _ => panic!("the region is named"),
        }
        assert!(matches!(verdict(&answer(500, "")), Verdict::Failed));
    }

    #[test]
    fn server_words_from_opendal_errors() {
        let error = opendal::Error::new(
            ErrorKind::Unexpected,
            r#"S3Error { code: "SlowDown", message: "Please reduce your request rate.", resource: "", request_id: "" }"#,
        );
        assert_eq!(describe(&error), "Please reduce your request rate.");
        assert_eq!(s3_field(&error, "code").as_deref(), Some("SlowDown"));
        assert!(!is_not_implemented(&error));
        let unknown = opendal::Error::new(
            ErrorKind::Unexpected,
            r#"S3Error { code: "NotImplemented", message: "A header you provided implies functionality that is not implemented", resource: "", request_id: "501" }"#,
        );
        assert!(is_not_implemented(&unknown));
        let plain = opendal::Error::new(ErrorKind::Unexpected, "something odd");
        assert_eq!(describe(&plain), "something odd");
    }
}
