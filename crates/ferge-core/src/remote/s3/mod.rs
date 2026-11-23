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
mod multipart;
mod uploads;
mod writer;

pub use uploads::record_uploads_in;

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use bytes::{Bytes, BytesMut};
use futures::StreamExt as _;
use opendal::options::ReaderOptions;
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
    /// Objects larger than this are copied in parts (S3 copies at most
    /// 5 GiB at once).
    pub copy_limit: u64,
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
            copy_limit: 5 * 1024 * 1024 * 1024,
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
    /// The region of every bucket, if the address gives one: as given, or
    /// as the server corrected it.
    given_region: Option<String>,
    /// The buckets used so far, each with its own operator (OpenDAL
    /// works on one bucket at a time).
    buckets: tokio::sync::Mutex<HashMap<String, Bucket>>,
    /// Whether the server takes `If-None-Match: *`, which keeps an upload
    /// from replacing an object. Servers that do not know it ignore it, or
    /// refuse, after which ferge leaves it out and checks first itself.
    conditional_writes: AtomicBool,
    /// The same for copies on the server (renaming).
    conditional_copies: AtomicBool,
    /// What the last checks found at a key, so that a writer opened right
    /// after (a transfer stats its destination, then writes) need not ask
    /// again.
    checked: std::sync::Mutex<HashMap<(String, String), Checked>>,
}

/// What a check found at a key.
#[derive(Clone, Copy, Debug)]
struct Checked {
    at: std::time::Instant,
    file: bool,
    folder: bool,
}

/// How long a check counts as fresh.
const CHECK_FRESH: Duration = Duration::from_secs(10);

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
        let mut given_region = options.region.clone();
        if let Some(account) = options.account() {
            let (credentials, found) =
                log_in(&http, &options, &account, &region, interaction).await?;
            http.credentials = Some(Arc::new(credentials));
            if let Some(found) = found {
                if given_region.is_some() {
                    tracing::info!(given = ?given_region, %found, "the server is in another region");
                    given_region = Some(found.clone());
                }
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
        let remote = Self {
            inner: Arc::new(Inner {
                options,
                http,
                label,
                home,
                region,
                given_region,
                buckets: tokio::sync::Mutex::new(HashMap::new()),
                conditional_writes: AtomicBool::new(true),
                conditional_copies: AtomicBool::new(true),
                checked: std::sync::Mutex::new(HashMap::new()),
            }),
        };
        // Uploads given up while the server could not be reached.
        let given_up = uploads::given_up(&remote.server());
        if !given_up.is_empty() {
            let remote = remote.clone();
            tokio::spawn(async move {
                for upload in given_up {
                    remote.abort_given_up(&upload).await;
                }
            });
        }
        Ok(remote)
    }

    /// The account logged in; `None` for anonymous access.
    pub fn account(&self) -> Option<Account> {
        self.inner.options.account()
    }

    /// `bucket`, set up on first use: in the bucket's region, which the
    /// server tells unless the address does.
    async fn bucket(&self, bucket: &str) -> Result<Bucket> {
        let invalid = || Error::Remote {
            path: RemotePath::root(),
            message: format!("{bucket:?} is no bucket name ferge can use"),
        };
        if !S3Target::is_bucket_name(bucket) {
            return Err(invalid());
        }
        let mut buckets = self.inner.buckets.lock().await;
        if let Some(known) = buckets.get(bucket) {
            return Ok(known.clone());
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
        let opendal_host = endpoint::host_for_opendal(&host, bucket).ok_or_else(invalid)?;
        let mut builder = opendal::services::S3::default()
            .bucket(bucket)
            .root("/")
            .endpoint(&endpoint::base_url(
                options.https,
                &opendal_host,
                options.port(),
            ))
            .region(&region)
            // Nothing from the environment, ~/.aws or the instance metadata:
            // only what the address and the user said.
            .disable_config_load()
            .disable_ec2_metadata();
        let virtual_host = endpoint::virtual_host(&host, bucket);
        if virtual_host {
            builder = builder.enable_virtual_host_style();
        }
        let list_url = if virtual_host {
            let host = format!("{bucket}.{host}");
            format!(
                "{}/",
                endpoint::base_url(options.https, &host, options.port())
            )
        } else {
            format!(
                "{}/{}",
                endpoint::base_url(options.https, &host, options.port()),
                encode_segment(bucket)
            )
        };
        builder = match &self.inner.http.credentials {
            Some(credentials) => builder
                .access_key_id(&credentials.access_key)
                .secret_access_key(credentials.secret_key.expose_secret()),
            None => builder.skip_signature(),
        };
        let operator =
            Operator::new(builder).map_err(|error| Error::protocol("setting up S3", error))?;
        let transport = HttpTransporter::new(Bounded(ReqwestTransport::new(
            self.inner.http.client.clone(),
        )));
        let context = operator.base_context().with_http_transport(transport);
        let operator = operator.with_context(context);
        tracing::debug!(bucket, %region, %host, "S3 bucket");
        let known = Bucket {
            operator,
            list_url,
            region,
        };
        buckets.insert(bucket.to_owned(), known.clone());
        Ok(known)
    }

    /// A page of the folders and files below `prefix` in `bucket`. ferge
    /// lists itself rather than through OpenDAL, which trims the keys: a
    /// file `a ` would show as `a`, and opening it would open another.
    async fn list_page(
        &self,
        path: &RemotePath,
        bucket: &Bucket,
        prefix: &str,
        token: Option<&str>,
        max: usize,
    ) -> Result<http::Page> {
        let mut url = format!(
            "{}?list-type=2&delimiter=%2F&encoding-type=url&max-keys={max}&prefix={}",
            bucket.list_url,
            encode_segment(prefix)
        );
        if let Some(token) = token {
            url.push_str("&continuation-token=");
            url.push_str(&encode_segment(token));
        }
        let answer = self
            .inner
            .http
            .send_to(::http::Method::GET, &url, &bucket.region)
            .await
            .map_err(http::once_connected)?;
        if answer.is_success() {
            return http::parse_page(&answer.body);
        }
        Err(match answer.status {
            404 => Error::NotFound { path: path.clone() },
            401 | 403 => Error::PermissionDenied { path: path.clone() },
            _ => Error::Remote {
                path: path.clone(),
                message: answer.message(),
            },
        })
    }

    /// The region of `bucket`: as the server tells (also when the address
    /// names another, which would not work), else as given, else from the
    /// endpoint's name where it says it for every bucket (R2, B2).
    async fn bucket_region(&self, bucket: &str) -> Result<String> {
        let options = &self.inner.options;
        let given = self.inner.given_region.as_ref();
        if given.is_none()
            && !endpoint::is_aws(&options.host)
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
                given.unwrap_or(&self.inner.region),
            )
            .await
            .map_err(http::once_connected)?;
        if let Some(region) = answer
            .header("x-amz-bucket-region")
            .filter(|region| S3Target::is_region(region))
        {
            if given.is_some_and(|given| given != region) {
                tracing::info!(bucket, ?given, %region, "the bucket is in another region");
            }
            return Ok(region.to_owned());
        }
        match answer.status {
            404 => Err(Error::NotFound {
                path: RemotePath::root().join(&EntryName::new(bucket)?),
            }),
            _ => Ok(given.unwrap_or(&self.inner.region).clone()),
        }
    }

    /// Makes the bucket `name` (a folder at the top), in the region the
    /// address gives, or else the endpoint's.
    async fn create_bucket(&self, path: &RemotePath, name: &str) -> Result<()> {
        if !is_new_bucket_name(name) {
            return Err(Error::Remote {
                path: path.clone(),
                message: "a new bucket's name has 3 to 63 lower-case letters, digits, dots and \
                          dashes, and begins and ends with a letter or digit"
                    .into(),
            });
        }
        let mut region = self
            .inner
            .given_region
            .clone()
            .unwrap_or_else(|| self.inner.region.clone());
        let http = &self.inner.http;
        let mut corrected = false;
        let answer = loop {
            // us-east-1 is where a bucket goes when no region is named.
            let body = if region == "us-east-1" {
                bytes::Bytes::new()
            } else {
                bytes::Bytes::from(format!(
                    "<CreateBucketConfiguration xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\">\
                     <LocationConstraint>{region}</LocationConstraint></CreateBucketConfiguration>"
                ))
            };
            let answer = http
                .send_with(
                    ::http::Method::PUT,
                    &format!("{}/{}", http.base, encode_segment(name)),
                    &region,
                    &[],
                    body,
                )
                .await
                .map_err(http::once_connected)?;
            // A server of one region (MinIO) names it when asked for
            // another; the bucket list takes any, so it was not known yet.
            match verdict(&answer) {
                Verdict::OtherRegion(other) if !corrected => {
                    corrected = true;
                    region = other;
                }
                _ => break answer,
            }
        };
        if answer.is_success() {
            return Ok(());
        }
        Err(match (answer.status, answer.code().as_deref()) {
            (409, _) | (_, Some("BucketAlreadyOwnedByYou" | "BucketAlreadyExists")) => {
                Error::AlreadyExists { path: path.clone() }
            }
            (401 | 403, _) => Error::PermissionDenied { path: path.clone() },
            _ => Error::Remote {
                path: path.clone(),
                message: answer.message(),
            },
        })
    }

    /// Deletes the bucket `name`, which must be empty.
    async fn delete_bucket(&self, path: &RemotePath, name: &str) -> Result<()> {
        let region = self.bucket_region(name).await?;
        let http = &self.inner.http;
        let answer = http
            .send(
                ::http::Method::DELETE,
                &format!("/{}", encode_segment(name)),
                &region,
            )
            .await
            .map_err(http::once_connected)?;
        if answer.is_success() {
            self.inner.buckets.lock().await.remove(name);
            return Ok(());
        }
        Err(match (answer.status, answer.code().as_deref()) {
            (404, _) => Error::NotFound { path: path.clone() },
            (_, Some("BucketNotEmpty")) | (409, _) => Error::Remote {
                path: path.clone(),
                message: "the bucket is not empty".into(),
            },
            (401 | 403, _) => Error::PermissionDenied { path: path.clone() },
            _ => Error::Remote {
                path: path.clone(),
                message: answer.message(),
            },
        })
    }

    /// The buckets, as folders.
    async fn list_buckets(&self) -> Result<Vec<Entry>> {
        let answer = self
            .inner
            .http
            .send(::http::Method::GET, "/", &self.inner.region)
            .await
            .map_err(http::once_connected)?;
        if !answer.is_success() {
            let root = RemotePath::root();
            return Err(match answer.status {
                401 | 403 => Error::Remote {
                    path: root,
                    message: format!(
                        "the buckets cannot be listed {} ({}); put the bucket in the address",
                        if self.inner.http.credentials.is_some() {
                            "with this key"
                        } else {
                            "without a key"
                        },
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
            .filter(|bucket| S3Target::is_bucket_name(&bucket.name))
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
        let key = usable(path, key)?;
        let bucket_name = bucket;
        let bucket = self.bucket(bucket).await?;
        // Both at once: a folder `x/` wins over a file `x`, as in listings.
        let (file, folder) = futures::join!(
            bucket.operator.stat(key),
            self.folder_exists(path, &bucket, key)
        );
        let folder = folder?;
        let found = match &file {
            Ok(_) => Some(true),
            Err(error) if error.kind() == ErrorKind::NotFound => Some(false),
            Err(_) => None,
        };
        if let Some(file) = found {
            self.remember_check(bucket_name, key, file, folder);
        }
        if folder {
            return Ok(directory());
        }
        match file {
            Ok(metadata) => Ok(file_metadata(&metadata)),
            Err(error) if error.kind() == ErrorKind::NotFound => {
                Err(Error::NotFound { path: path.clone() })
            }
            Err(error) => Err(object_error(path, &error)),
        }
    }

    /// Whether anything is below `key/`, its marker included. A key that
    /// may not list is taken to have no folder there.
    async fn folder_exists(&self, path: &RemotePath, bucket: &Bucket, key: &str) -> Result<bool> {
        match self
            .list_page(path, bucket, &format!("{key}/"), None, 1)
            .await
        {
            Ok(page) => Ok(!page.folders.is_empty() || !page.files.is_empty()),
            Err(Error::PermissionDenied { .. }) => {
                tracing::debug!(%path, "may not list; assuming no folder there");
                Ok(false)
            }
            Err(error) => Err(error),
        }
    }

    /// Fails with [`Error::AlreadyExists`] if a file or folder is at `path`.
    async fn ensure_free(&self, path: &RemotePath, bucket: &str, key: &str) -> Result<()> {
        match self.object_metadata(path, bucket, key).await {
            Ok(_) => Err(Error::AlreadyExists { path: path.clone() }),
            Err(Error::NotFound { .. }) => Ok(()),
            Err(error) => Err(error),
        }
    }

    /// The bucket and key of `path`, which must be in a bucket.
    fn object_place(path: &RemotePath) -> Result<(&str, &str)> {
        let Place::Object { bucket, key } = place(path) else {
            return Err(Error::Remote {
                path: path.clone(),
                message: "files go into a bucket".into(),
            });
        };
        Ok((bucket, usable(path, key)?))
    }

    /// A writer for `path`, which must be in a bucket.
    async fn writer(&self, path: &RemotePath, replace: bool) -> Result<writer::S3Writer> {
        let (bucket_name, key) = Self::object_place(path)?;
        let bucket = self.bucket(bucket_name).await?;
        // What is there now, or was found there a moment ago (a transfer
        // checks first). A file `x` would hide a folder `x/` and everything
        // in it; a new file must not replace one, also where the server
        // ignores `If-None-Match`.
        let (file, folder) = match self.recent_check(bucket_name, key) {
            Some(checked) => (checked.file, checked.folder),
            None if replace => (false, self.folder_exists(path, &bucket, key).await?),
            None => {
                let (file, folder) = futures::join!(
                    self.ensure_absent(path, &bucket, key),
                    self.folder_exists(path, &bucket, key)
                );
                let file = match file {
                    Ok(()) => false,
                    Err(Error::AlreadyExists { .. }) => true,
                    Err(error) => return Err(error),
                };
                (file, folder?)
            }
        };
        if folder || (file && !replace) {
            return Err(Error::AlreadyExists { path: path.clone() });
        }
        Ok(writer::S3Writer::new(
            self.clone(),
            bucket,
            bucket_name.to_owned(),
            key.to_owned(),
            path.clone(),
            replace,
        ))
    }

    /// Notes what a check found at `key`.
    fn remember_check(&self, bucket: &str, key: &str, file: bool, folder: bool) {
        let mut checked = self
            .inner
            .checked
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if checked.len() > 10_000 {
            checked.retain(|_, check| check.at.elapsed() < CHECK_FRESH);
        }
        checked.insert(
            (bucket.to_owned(), key.to_owned()),
            Checked {
                at: std::time::Instant::now(),
                file,
                folder,
            },
        );
    }

    /// What a check found at `key` a moment ago, used up by asking.
    fn recent_check(&self, bucket: &str, key: &str) -> Option<Checked> {
        self.inner
            .checked
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&(bucket.to_owned(), key.to_owned()))
            .filter(|check| check.at.elapsed() < CHECK_FRESH)
    }

    /// Fails with [`Error::AlreadyExists`] if an object is at `key`.
    async fn ensure_absent(&self, path: &RemotePath, bucket: &Bucket, key: &str) -> Result<()> {
        match bucket.operator.stat(key).await {
            Ok(_) => Err(Error::AlreadyExists { path: path.clone() }),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
            Err(error) => Err(object_error(path, &error)),
        }
    }

    /// The object `key` in `bucket`, for multipart requests.
    fn object(&self, bucket: &Bucket, key: &str, path: &RemotePath) -> multipart::Object {
        let key = key
            .split('/')
            .map(encode_segment)
            .collect::<Vec<_>>()
            .join("/");
        multipart::Object {
            http: self.inner.http.clone(),
            url: format!("{}/{key}", bucket.list_url.trim_end_matches('/')),
            region: bucket.region.clone(),
            path: path.clone(),
        }
    }

    /// The server, as unfinished uploads are recorded for it.
    fn server(&self) -> String {
        let options = &self.inner.options;
        endpoint::base_url(options.https, &options.host, options.port())
    }

    /// Goes on with the unfinished upload of `path`, keeping its first
    /// `offset` bytes. [`Error::Unsupported`] if there is none to go on
    /// with, or it does not hold them (the copy then starts again).
    async fn resume(
        &self,
        path: &RemotePath,
        offset: u64,
        replace: bool,
    ) -> Result<writer::S3Writer> {
        let (bucket_name, key) = Self::object_place(path)?;
        let nothing = Err(Error::Unsupported("going on with this upload to S3"));
        let Some(upload) = uploads::unfinished(&self.server(), bucket_name, key) else {
            return nothing;
        };
        let writer = self.writer(path, replace).await?;
        let bucket = self.bucket(bucket_name).await?;
        let object = self.object(&bucket, key, path);
        let parts = match object.parts(&upload.id).await {
            Ok(parts) => parts,
            Err(error) if error.is_connection_lost() => return Err(error),
            // Not allowed to look (or otherwise refused): start again.
            Err(error) => {
                tracing::debug!(%path, %error, "cannot list the parts of the S3 upload");
                return nothing;
            }
        };
        let Some(mut parts) = parts else {
            // Gone from the server (aborted, or expired by a rule).
            uploads::ended(&upload.id);
            return nothing;
        };
        parts.sort_by_key(|part| part.number);
        let needed = offset / upload.part_size.max(1);
        let kept: Vec<_> = parts
            .into_iter()
            .take_while(|part| u64::from(part.number) <= needed)
            .collect();
        let whole = offset.is_multiple_of(upload.part_size)
            && kept.len() as u64 == needed
            && kept.iter().enumerate().all(|(index, part)| {
                u64::from(part.number) == index as u64 + 1 && part.size == upload.part_size
            });
        if !whole {
            // The copy starts again, which discards it.
            tracing::debug!(%path, offset, "the unfinished S3 upload does not hold what was sent");
            return nothing;
        }
        tracing::debug!(%path, offset, parts = kept.len(), "going on with an S3 upload");
        Ok(writer.resumed(&upload, &kept, offset))
    }

    /// Aborts the unfinished uploads of `key` in `bucket`, now or, if the
    /// server cannot be reached, the next time it can.
    async fn discard(&self, bucket_name: &str, key: &str) {
        for upload in uploads::give_up(&self.server(), bucket_name, key, None) {
            self.abort_given_up(&upload).await;
        }
    }

    /// Aborts an upload that was given up.
    async fn abort_given_up(&self, upload: &uploads::Upload) {
        let Ok(bucket) = self.bucket(&upload.bucket).await else {
            return;
        };
        let path = RemotePath::root();
        match abort_fully(&self.object(&bucket, &upload.key, &path), &upload.id).await {
            Ok(()) => uploads::ended(&upload.id),
            Err(error) => {
                tracing::debug!(key = %upload.key, %error, "could not abort an S3 upload yet");
            }
        }
    }

    /// Copies a large object in parts, which S3 asks for beyond 5 GiB. The
    /// copy is given the source's content type and metadata (its time
    /// among them), which a copy in parts does not take over by itself.
    async fn copy_in_parts(
        &self,
        (bucket_name, (from, source), (to, target)): (
            &str,
            (&RemotePath, &str),
            (&RemotePath, &str),
        ),
        replace: bool,
        original: &opendal::Metadata,
        etag: &str,
    ) -> Result<()> {
        let bucket = self.bucket(bucket_name).await?;
        let mut headers: Vec<(String, String)> = Vec::new();
        for (name, value) in [
            ("content-type", original.content_type()),
            ("content-encoding", original.content_encoding()),
            ("content-disposition", original.content_disposition()),
            ("cache-control", original.cache_control()),
        ] {
            if let Some(value) = value {
                headers.push((name.into(), value.to_owned()));
            }
        }
        for (name, value) in original.user_metadata().into_iter().flatten() {
            headers.push((format!("x-amz-meta-{name}"), value.to_owned()));
        }
        let headers: Vec<(&str, String)> = headers
            .iter()
            .map(|(name, value)| (name.as_str(), value.clone()))
            .collect();
        let object = self.object(&bucket, target, to);
        let id = object.create(&headers).await?;
        // A copy cannot go on later: if ferge stops, it is to be aborted,
        // but not from under this run (by another connection's clean-up).
        let _busy = uploads::Busy::new(&id);
        uploads::started(uploads::Upload {
            server: self.server(),
            bucket: bucket_name.to_owned(),
            key: target.to_owned(),
            id: id.clone(),
            part_size: 0,
            discard: true,
        });
        let source_version = copy_source(bucket_name, source);
        let mut result = self
            .copy_parts(
                &object,
                &id,
                (&source_version, etag),
                original.content_length(),
                replace,
            )
            .await;
        if result.is_err() && self.source_changed(&bucket, source, etag).await {
            // A part refused for its condition: the source changed.
            result = Err(replaced_while_copied(from));
        }
        if result.is_err()
            && let Err(error) = abort_fully(&object, &id).await
        {
            tracing::debug!(path = %to, %error, "could not abort the copy yet");
            return result;
        }
        uploads::ended(&id);
        result
    }

    /// Copies the `size` bytes of `source` into the parts of upload `id`
    /// of `object`, several at a time, and completes it.
    async fn copy_parts(
        &self,
        object: &multipart::Object,
        id: &str,
        (copy_source, etag): (&str, &str),
        size: u64,
        replace: bool,
    ) -> Result<()> {
        // At most 10,000 parts of at most 5 GiB.
        let part = size
            .div_ceil(9_000)
            .max(self.inner.options.copy_limit.min(512 * 1024 * 1024))
            .max(5 * 1024 * 1024);
        let ranges: Vec<(u32, (u64, u64))> = (0..size.div_ceil(part))
            .map(|index| {
                let start = index * part;
                let number = u32::try_from(index + 1).unwrap_or(u32::MAX);
                (number, (start, (start + part).min(size) - 1))
            })
            .collect();
        let mut parts = Vec::with_capacity(ranges.len());
        let mut copies = futures::stream::iter(ranges.into_iter().map(|(number, range)| {
            let (object, copy_source, id) = (object.clone(), copy_source.to_owned(), id.to_owned());
            let etag = etag.to_owned();
            async move {
                let part = object
                    .copy_part(&id, number, (&copy_source, &etag), range)
                    .await?;
                Ok::<_, Error>((number, part))
            }
        }))
        .buffer_unordered(self.inner.options.parallel_parts.max(1));
        while let Some(copied) = copies.next().await {
            parts.push(copied?);
        }
        parts.sort_by_key(|(number, _)| *number);
        let new_only = !replace && self.inner.conditional_copies.load(Ordering::Relaxed);
        match object.complete(id, &parts, new_only).await? {
            multipart::Completion::Done => Ok(()),
            multipart::Completion::Exists => Err(Error::AlreadyExists {
                path: object.path.clone(),
            }),
            multipart::Completion::ConditionUnknown => {
                self.inner
                    .conditional_copies
                    .store(false, Ordering::Relaxed);
                match object.complete(id, &parts, false).await? {
                    multipart::Completion::Done => Ok(()),
                    _ => Err(Error::Remote {
                        path: object.path.clone(),
                        message: "the server did not complete the copy".into(),
                    }),
                }
            }
        }
    }

    /// Copies the file `from` to `to` on the server; replaces `to` only if
    /// `replace`.
    async fn copy_object(
        &self,
        from: &RemotePath,
        to: &RemotePath,
        replace: bool,
    ) -> Result<String> {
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
        let (source, target) = (usable(from, source)?, usable(to, target)?);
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
        // The version copied: every request of the copy insists on it, and
        // the original is deleted only while it is still this one.
        let handle = self.bucket(bucket).await?;
        let original = handle
            .operator
            .stat(source)
            .await
            .map_err(|error| object_error(from, &error))?;
        let etag = original
            .etag()
            .map(str::to_owned)
            .ok_or_else(|| Error::Remote {
                path: from.clone(),
                message: "the server names no version (ETag) of it".into(),
            })?;
        if original.content_length() > self.inner.options.copy_limit {
            let parts = (bucket, (from, source), (to, target));
            self.copy_in_parts(parts, replace, &original, &etag).await?;
            return Ok(etag);
        }
        let object = self.object(&handle, target, to);
        let copy_source = copy_source(bucket, source);
        let new_only = !replace && self.inner.conditional_copies.load(Ordering::Relaxed);
        let mut outcome = object.copy_whole((&copy_source, &etag), new_only).await?;
        if matches!(outcome, multipart::Completion::ConditionUnknown) {
            self.inner
                .conditional_copies
                .store(false, Ordering::Relaxed);
            outcome = object.copy_whole((&copy_source, &etag), false).await?;
        }
        match outcome {
            multipart::Completion::Done => Ok(etag),
            _ if self.source_changed(&handle, source, &etag).await => {
                Err(replaced_while_copied(from))
            }
            _ => Err(Error::AlreadyExists { path: to.clone() }),
        }
    }

    /// Whether `source` is seen to be another version than `etag` now (not
    /// if it cannot be looked at: the copy's own error then says why).
    async fn source_changed(&self, bucket: &Bucket, source: &str, etag: &str) -> bool {
        match bucket.operator.stat(source).await {
            Ok(now) => now.etag() != Some(etag),
            Err(_) => false,
        }
    }

    /// Deletes `from` after it was copied, if it is still the version with
    /// `etag`: one that was replaced meanwhile stays (the server is told
    /// too, for those that check `If-Match` on deletes).
    async fn delete_copied(&self, from: &RemotePath, etag: &str) -> Result<()> {
        let (bucket, key) = Self::object_place(from)?;
        let operator = self.bucket(bucket).await?.operator;
        match operator.stat(key).await {
            Ok(now) if now.etag() == Some(etag) => {}
            Ok(_) => return Err(changed_meanwhile(from)),
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(object_error(from, &error)),
        }
        let options = opendal::options::DeleteOptions {
            if_match: Some(etag.to_owned()),
            ..opendal::options::DeleteOptions::default()
        };
        match operator.delete_options(key, options).await {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == ErrorKind::ConditionNotMatch => {
                Err(changed_meanwhile(from))
            }
            // A server that does not take the condition: it was checked
            // just before.
            Err(error) if is_not_implemented(&error) || is_bad_request(&error) => {
                tracing::debug!(path = %from, %error, "the server does not take If-Match on deletes");
                operator
                    .delete(key)
                    .await
                    .map_err(|error| object_error(from, &error))
            }
            Err(error) => Err(object_error(from, &error)),
        }
    }
}

/// `/bucket/key`, encoded, as `x-amz-copy-source` wants it.
fn copy_source(bucket: &str, key: &str) -> String {
    let key = key
        .split('/')
        .map(encode_segment)
        .collect::<Vec<_>>()
        .join("/");
    format!("/{}/{key}", encode_segment(bucket))
}

/// The error for a file that was replaced while it was copied to its new
/// name: the copy was given up.
fn replaced_while_copied(path: &RemotePath) -> Error {
    Error::Remote {
        path: path.clone(),
        message: "was replaced while it was renamed; it stays as it is".into(),
    }
}

/// The error for a file that was replaced after it was copied to its new
/// name, which has the earlier version.
fn changed_meanwhile(path: &RemotePath) -> Error {
    Error::Remote {
        path: path.clone(),
        message: "was replaced while it was renamed; it stays, and the new name has the \
                  earlier version"
            .into(),
    }
}

/// Aborts upload `id` of `object` until the server lists no parts of it
/// any more: parts that were still on their way when it was aborted may
/// arrive after, and AWS asks to abort again then.
async fn abort_fully(object: &multipart::Object, id: &str) -> Result<()> {
    for _ in 0..3 {
        object.abort(id).await?;
        match object.parts(id).await {
            Ok(Some(_)) => tokio::time::sleep(Duration::from_millis(500)).await,
            // Gone, or not to be looked at (a key may abort uploads without
            // being allowed to list their parts).
            Ok(None) | Err(_) => return Ok(()),
        }
    }
    object.abort(id).await
}

/// OpenDAL's HTTP transport, which bounds the answers OpenDAL reads whole
/// (listing pages, error documents) so that a server cannot fill the
/// memory with one. Downloads are streams and pass unbounded.
#[derive(Clone, Debug)]
struct Bounded(ReqwestTransport);

impl opendal::HttpTransport for Bounded {
    async fn fetch(
        &self,
        request: ::http::Request<opendal::Buffer>,
    ) -> opendal::Result<::http::Response<opendal::HttpBody>> {
        let read = request.extensions().get::<opendal::raw::Operation>()
            == Some(&opendal::raw::Operation::Read);
        let response = self.0.fetch(request).await?;
        // A download streams; its error document is read whole like the
        // rest.
        if read && response.status().is_success() {
            return Ok(response);
        }
        Ok(response.map(|body| {
            body.map_inner(|stream| {
                let mut total = 0_usize;
                Box::new(stream.map(move |chunk| {
                    let chunk = chunk?;
                    total = total.saturating_add(chunk.len());
                    if total > http::ANSWER_LIMIT {
                        return Err(opendal::Error::new(
                            ErrorKind::Unexpected,
                            "the server's answer is larger than 16 MiB",
                        ));
                    }
                    Ok(chunk)
                }))
            })
        }))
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
        let mut answer = answer;
        let verdict = match verdict(&answer) {
            Verdict::Uncertain => match &options.bucket {
                // A request for the bucket tells.
                Some(bucket) => {
                    let head = signed
                        .send(
                            ::http::Method::HEAD,
                            &format!("/{}", encode_segment(bucket)),
                            &region,
                        )
                        .await?;
                    let verdict = match head.status {
                        // Signed requests the server took (a missing
                        // bucket is a matter of its own).
                        200..=299 | 404 => Verdict::Accepted,
                        401 | 403 => Verdict::Rejected,
                        _ => Verdict::Failed,
                    };
                    // What went wrong is told by the last answer.
                    answer = head;
                    verdict
                }
                None => Verdict::Rejected,
            },
            verdict => verdict,
        };
        match verdict {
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
            Verdict::OtherRegion(_) | Verdict::Failed | Verdict::Uncertain => {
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
    /// Refused for a reason the server does not name clearly: the key may
    /// be wrong, or valid without the right to list buckets.
    Uncertain,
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
        // A wrong key must not count as working: it would be saved.
        _ if answer.status == 403 => Verdict::Uncertain,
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

/// Whether `name` may name a new bucket: AWS's rules, which the other
/// services follow (older buckets may have names outside them).
fn is_new_bucket_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    (3..=63).contains(&bytes.len())
        && bytes.iter().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'.' | b'-')
        })
        && bytes.first().is_some_and(u8::is_ascii_alphanumeric)
        && bytes.last().is_some_and(u8::is_ascii_alphanumeric)
        && !name.contains("..")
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

/// Whether the server found the request malformed (as some do with a
/// header they do not know).
fn is_bad_request(error: &opendal::Error) -> bool {
    matches!(
        s3_field(error, "code").as_deref(),
        Some("InvalidArgument" | "InvalidRequest")
    )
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

/// Empty pages in a row after which a listing is given up: S3 may send a
/// few (keys that were deleted meanwhile), but not without end.
const EMPTY_PAGES: usize = 100;

#[async_trait]
impl Remote for S3Remote {
    fn label(&self) -> &str {
        &self.inner.label
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            resume_writes: true,
            atomic_writes: true,
            set_modified: false,
            permissions: false,
            rename_folders: false,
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
                let bucket = self.bucket(bucket).await?;
                self.list_page(path, &bucket, "", None, 1).await?;
                Ok(directory())
            }
            Place::Object { bucket, key } => self.object_metadata(path, bucket, key).await,
        }
    }

    async fn lstat(&self, path: &RemotePath) -> Result<Metadata> {
        self.stat(path).await
    }

    /// The object alone, without asking for a folder of its name.
    async fn stat_file(&self, path: &RemotePath) -> Result<Metadata> {
        let (bucket, key) = Self::object_place(path)?;
        let bucket = self.bucket(bucket).await?;
        match bucket.operator.stat(key).await {
            Ok(metadata) => Ok(file_metadata(&metadata)),
            Err(error) => Err(object_error(path, &error)),
        }
    }

    async fn read_from(&self, path: &RemotePath, offset: u64) -> Result<ByteStream> {
        let Place::Object { bucket, key } = place(path) else {
            return Err(Error::Remote {
                path: path.clone(),
                message: "is a folder".into(),
            });
        };
        let key = usable(path, key)?;
        let operator = self.bucket(bucket).await?.operator;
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
            return self.resume_writer(path, offset, false).await;
        }
        Ok(Box::new(self.writer(path, false).await?))
    }

    async fn open_replacing_writer(&self, path: &RemotePath) -> Result<Box<dyn FileWriter>> {
        Ok(Box::new(self.writer(path, true).await?))
    }

    async fn resume_writer(
        &self,
        path: &RemotePath,
        offset: u64,
        replace: bool,
    ) -> Result<Box<dyn FileWriter>> {
        Ok(Box::new(self.resume(path, offset, replace).await?))
    }

    async fn discard_unfinished(&self, path: &RemotePath) -> Result<()> {
        let (bucket, key) = Self::object_place(path)?;
        self.discard(bucket, key).await;
        Ok(())
    }

    async fn rename(&self, from: &RemotePath, to: &RemotePath) -> Result<()> {
        if from == to {
            return self.stat(from).await.map(drop);
        }
        let etag = self.copy_object(from, to, false).await?;
        self.delete_copied(from, &etag).await
    }

    async fn rename_replace(&self, from: &RemotePath, to: &RemotePath) -> Result<()> {
        // Copying onto itself and deleting the original would lose it.
        if from == to {
            return self.stat(from).await.map(drop);
        }
        let etag = self.copy_object(from, to, true).await?;
        self.delete_copied(from, &etag).await
    }

    async fn set_modified(&self, _path: &RemotePath, _time: SystemTime) -> Result<()> {
        Err(Error::Unsupported("changing the time of an S3 object"))
    }

    /// Deleting what is not there succeeds, as S3 has it: asking first
    /// would cost every file of a deleted folder a request.
    async fn delete_file(&self, path: &RemotePath) -> Result<()> {
        let Place::Object { bucket, key } = place(path) else {
            return Err(Error::Unsupported("deleting buckets"));
        };
        let key = usable(path, key)?;
        let operator = self.bucket(bucket).await?.operator;
        operator
            .delete(key)
            .await
            .map_err(|error| object_error(path, &error))
    }

    async fn delete_dir(&self, path: &RemotePath) -> Result<()> {
        let (bucket, key) = match place(path) {
            Place::Object { bucket, key } => (bucket, key),
            Place::Bucket(bucket) => return self.delete_bucket(path, bucket).await,
            Place::Root => return Err(Error::Unsupported("deleting the bucket list")),
        };
        let key = usable(path, key)?;
        let bucket = self.bucket(bucket).await?;
        let marker = format!("{key}/");
        let page = self.list_page(path, &bucket, &marker, None, 2).await?;
        if page.folders.is_empty() && page.files.is_empty() {
            return Err(Error::NotFound { path: path.clone() });
        }
        if !page.folders.is_empty() || page.files.iter().any(|file| file.key != marker) {
            return Err(Error::Remote {
                path: path.clone(),
                message: "the folder is not empty".into(),
            });
        }
        bucket
            .operator
            .delete(&marker)
            .await
            .map_err(|error| object_error(path, &error))
    }

    async fn mkdir(&self, path: &RemotePath) -> Result<()> {
        let (bucket, key) = match place(path) {
            Place::Object { bucket, key } => (bucket, key),
            Place::Bucket(bucket) => return self.create_bucket(path, bucket).await,
            Place::Root => return Err(Error::AlreadyExists { path: path.clone() }),
        };
        self.ensure_free(path, bucket, key).await?;
        let operator = self.bucket(bucket).await?.operator;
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
    let bucket = remote.bucket(bucket).await?;
    let mut token: Option<String> = None;
    let mut total = 0_usize;
    let mut seen_any = false;
    let mut empty_pages = 0_usize;
    let mut names = OneEntryPerName::default();
    loop {
        if sender.is_closed() {
            // Nobody listens any more.
            return Ok(());
        }
        let page = remote
            .list_page(path, &bucket, &prefix, token.as_deref(), PAGE)
            .await?;
        let received = page.folders.len() + page.files.len();
        seen_any |= received > 0;
        // Every key counts, also those without a usable name, and a server
        // that sends empty pages without end is stopped too.
        total += received;
        empty_pages = if received == 0 { empty_pages + 1 } else { 0 };
        if total > LISTING_LIMIT {
            return Err(too_many_entries(path));
        }
        if empty_pages > EMPTY_PAGES {
            return Err(Error::Remote {
                path: path.clone(),
                message: "the server keeps sending empty parts of the listing".into(),
            });
        }
        let mut entries = Vec::with_capacity(page.folders.len() + page.files.len());
        // A page's folders before its files, as `OneEntryPerName` wants.
        for key in &page.folders {
            if let Some(name) = entry_name(key, &prefix, true) {
                let entry = Entry {
                    name,
                    metadata: directory(),
                };
                names.push(key, entry, &mut entries);
            }
        }
        for file in page.files {
            // The folder's own marker has no name of its own.
            if let Some(name) = entry_name(&file.key, &prefix, false) {
                let entry = Entry {
                    name,
                    metadata: Metadata {
                        kind: EntryKind::File,
                        size: file.size,
                        modified: file.modified,
                        permissions: None,
                    },
                };
                names.push(&file.key, entry, &mut entries);
            }
        }
        if page.next.is_none() && !page.truncated {
            names.finish(&mut entries);
        }
        if !entries.is_empty() && sender.send(Ok(entries)).await.is_err() {
            return Ok(());
        }
        match page.next {
            None if page.truncated => {
                return Err(Error::Remote {
                    path: path.clone(),
                    message: "the server says the listing goes on, but not where".into(),
                });
            }
            None => break,
            Some(next) if token.as_deref() == Some(next.as_str()) => {
                return Err(Error::Remote {
                    path: path.clone(),
                    message: "the server sends the same part of the listing again".into(),
                });
            }
            next => token = next,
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

/// `key` if OpenDAL sends it as it is. OpenDAL trims spaces at the ends of
/// a path and drops empty parts (`a//b`): an object `a ` would be taken for
/// `a`, read in its place or written over it. ferge refuses such keys.
fn usable<'a>(path: &RemotePath, key: &'a str) -> Result<&'a str> {
    if opendal::raw::normalize_path(key) == key {
        Ok(key)
    } else {
        Err(Error::Remote {
            path: path.clone(),
            message: "ferge cannot yet work with S3 objects whose names begin or end with \
                      spaces"
                .into(),
        })
    }
}

/// The name of the entry with key `key` below `prefix`; `None` for keys
/// whose names ferge cannot use (empty, `.`, `..`, as in `a//b`).
fn entry_name(key: &str, prefix: &str, folder: bool) -> Option<EntryName> {
    let rest = key.strip_prefix(prefix)?;
    let rest = if folder {
        rest.strip_suffix('/')?
    } else {
        rest
    };
    EntryName::new(rest).ok()
}

/// A bucket in use.
#[derive(Clone, Debug)]
struct Bucket {
    /// OpenDAL's operator for it.
    operator: Operator,
    /// Where its listings are asked for: `https://host/bucket` or
    /// `https://bucket.host/`.
    list_url: String,
    region: String,
}

/// Keeps a listing to one entry per name. S3 can hold a file `x` and a
/// folder `x/` side by side (some tools mark folders with an `x` object);
/// ferge addresses entries by name, so the folder is shown and the file
/// left out. Pages come in key order with a page's folders before its
/// files, so a file is held back only until a later key shows that no
/// folder of its name follows.
#[derive(Debug, Default)]
struct OneEntryPerName {
    /// The names of the folders passed on.
    folders: std::collections::HashSet<EntryName>,
    /// Files held back, by the key a folder of their name would have.
    held: std::collections::BTreeMap<String, Entry>,
}

impl OneEntryPerName {
    /// Takes the entry for the object key `key`, and adds what can be
    /// passed on to `out`.
    fn push(&mut self, key: &str, entry: Entry, out: &mut Vec<Entry>) {
        if entry.metadata.is_dir() {
            if let Some(file) = self.held.remove(key) {
                tracing::debug!(name = %file.name, "a file and a folder share a name; showing the folder");
            }
            self.folders.insert(entry.name.clone());
            self.release_before(key, out);
            out.push(entry);
        } else if self.folders.contains(&entry.name) {
            tracing::debug!(name = %entry.name, "a file and a folder share a name; showing the folder");
        } else {
            self.release_before(key, out);
            self.held.insert(format!("{key}/"), entry);
        }
    }

    /// Passes on the files no folder can shadow any more: those whose
    /// folder would come before `key`.
    fn release_before(&mut self, key: &str, out: &mut Vec<Entry>) {
        let later = self.held.split_off(key);
        out.extend(std::mem::replace(&mut self.held, later).into_values());
    }

    /// Passes on what is left at the end of the listing.
    fn finish(&mut self, out: &mut Vec<Entry>) {
        out.extend(std::mem::take(&mut self.held).into_values());
    }
}

#[cfg(test)]
mod tests {
    use futures::TryStreamExt as _;

    use super::*;

    /// A server that answers every request with an endless body, and the
    /// address it listens on.
    async fn endless_server() -> String {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut request = [0; 4096];
                    let read = socket.read(&mut request).await.unwrap_or(0);
                    // `/error…` answers with a server error, the rest with
                    // success; both without end.
                    let status = if request[..read].windows(6).any(|part| part == b"/error") {
                        "500 Internal Server Error"
                    } else {
                        "200 OK"
                    };
                    let head = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: application/xml\r\n\
                         Transfer-Encoding: chunked\r\n\r\n"
                    );
                    if socket.write_all(head.as_bytes()).await.is_err() {
                        return;
                    }
                    let chunk = format!("100000\r\n{}\r\n", "x".repeat(0x10_0000));
                    // At most 64 MiB, so a test that fails ends.
                    for _ in 0..64 {
                        if socket.write_all(chunk.as_bytes()).await.is_err() {
                            return;
                        }
                    }
                    let _ = socket.write_all(b"0\r\n\r\n").await;
                });
            }
        });
        format!("http://{address}")
    }

    #[tokio::test]
    async fn answers_cannot_fill_the_memory() {
        let base = endless_server().await;
        let options = S3Options::new(&S3Target::new("127.0.0.1").unwrap());
        let client = http::client(None, &options).unwrap();
        let ours = Http {
            client: client.clone(),
            base: base.clone(),
            credentials: None,
        };
        let error = ours
            .send(::http::Method::GET, "/", "us-east-1")
            .await
            .unwrap_err();
        assert!(error.to_string().contains("S3"), "{error}");

        // What OpenDAL reads whole is bounded too; downloads are not.
        let transport = Bounded(ReqwestTransport::new(client));
        let request_to = |read: bool, target: &str| {
            let mut request = ::http::Request::get(format!("{base}{target}"))
                .body(opendal::Buffer::new())
                .unwrap();
            if read {
                request
                    .extensions_mut()
                    .insert(opendal::raw::Operation::Read);
            }
            request
        };
        let request = |read: bool| request_to(read, "/b/k");
        let mut listing = opendal::HttpTransport::fetch(&transport, request(false))
            .await
            .unwrap()
            .into_body();
        assert!(listing.to_buffer().await.is_err());
        let mut download = opendal::HttpTransport::fetch(&transport, request(true))
            .await
            .unwrap()
            .into_body();
        assert_eq!(download.to_buffer().await.unwrap().len(), 64 * 0x10_0000);
        // The error document of a download is read whole, so bounded.
        let mut failed = opendal::HttpTransport::fetch(&transport, request_to(true, "/error"))
            .await
            .unwrap()
            .into_body();
        assert!(failed.to_buffer().await.is_err());
    }

    /// A plain HTTP server that answers each request with what `answer`
    /// makes of its method, target and number (from 0), then closes the
    /// connection. Returns its port, how many requests came, and the task.
    async fn fake_server<F>(
        answer: F,
    ) -> (
        u16,
        Arc<std::sync::atomic::AtomicUsize>,
        tokio::task::JoinHandle<()>,
    )
    where
        F: Fn(&str, &str, usize) -> Vec<u8> + Send + Sync + 'static,
    {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let answer = Arc::new(answer);
        let counter = Arc::clone(&count);
        let task = tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let (answer, counter) = (Arc::clone(&answer), Arc::clone(&counter));
                tokio::spawn(async move {
                    let mut request = Vec::new();
                    let mut buffer = [0; 4096];
                    while !request.windows(4).any(|end| end == b"\r\n\r\n") {
                        match socket.read(&mut buffer).await {
                            Ok(0) | Err(_) => return,
                            Ok(read) => request.extend_from_slice(&buffer[..read]),
                        }
                    }
                    let line = String::from_utf8_lossy(&request).into_owned();
                    let mut words = line.split_whitespace();
                    let (method, target) = (words.next().unwrap_or(""), words.next().unwrap_or(""));
                    let number = counter.fetch_add(1, Ordering::SeqCst);
                    let _ = socket.write_all(&answer(method, target, number)).await;
                });
            }
        });
        (port, count, task)
    }

    /// An answer with `body`.
    fn ok(body: &str) -> Vec<u8> {
        format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .into_bytes()
    }

    /// Connects anonymously over plain HTTP (allowed before) to `port`.
    async fn fake_remote(port: u16, known: &std::path::Path) -> S3Remote {
        fake_remote_with(port, known, |_| {}).await
    }

    /// [`fake_remote`] with options changed by `change`.
    async fn fake_remote_with(
        port: u16,
        known: &std::path::Path,
        change: impl FnOnce(&mut S3Options),
    ) -> S3Remote {
        std::fs::write(known, format!("127.0.0.1:{port} plaintext\n")).unwrap();
        let mut target = S3Target::new("127.0.0.1").unwrap();
        target.port = Some(port);
        target.https = false;
        let mut options = S3Options::new(&target);
        options.tls_options = TlsOptions {
            system: crate::tls::SystemTrust::Platform,
            known: Some(crate::tls::KnownCertificates::at(known)),
        };
        change(&mut options);
        S3Remote::connect(options, Arc::new(crate::interaction::NonInteractive))
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn listings_that_never_end_are_stopped() {
        // Empty pages, each with a new token.
        let (port, _, _server) = fake_server(|method, _, number| {
            if method == "HEAD" {
                return ok("");
            }
            ok(&format!(
                "<ListBucketResult><IsTruncated>true</IsTruncated>\
                 <NextContinuationToken>t{number}</NextContinuationToken></ListBucketResult>"
            ))
        })
        .await;
        let dir = tempfile::tempdir().unwrap();
        let remote = fake_remote(port, &dir.path().join("known")).await;
        let folder = RemotePath::parse("/b/folder").unwrap();
        let error = remote
            .list(&folder)
            .try_collect::<Vec<_>>()
            .await
            .unwrap_err();
        assert!(error.to_string().contains("empty parts"), "{error}");

        // Full pages without end: the listing stops when nobody reads it.
        let (port, count, _server) = fake_server(|method, _, number| {
            if method == "HEAD" {
                return ok("");
            }
            ok(&format!(
                "<ListBucketResult><IsTruncated>true</IsTruncated>\
                 <NextContinuationToken>t{number}</NextContinuationToken>\
                 <Contents><Key>folder/f{number}</Key><Size>1</Size></Contents></ListBucketResult>"
            ))
        })
        .await;
        let remote = fake_remote(port, &dir.path().join("known2")).await;
        let mut listing = remote.list(&folder);
        assert!(listing.next().await.unwrap().is_ok());
        drop(listing);
        tokio::time::sleep(Duration::from_millis(100)).await;
        let after_drop = count.load(Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(
            count.load(Ordering::SeqCst) <= after_drop + 1,
            "the listing went on after it was dropped"
        );
    }

    #[tokio::test]
    async fn uploads_given_up_offline_are_aborted_once_the_server_is_back() {
        let requests = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let seen = Arc::clone(&requests);
        let (port, _, _server) = fake_server(move |method, target, _| {
            let mut seen = seen.lock().unwrap();
            seen.push(format!("{method} {target}"));
            let deletes = seen
                .iter()
                .filter(|seen| seen.starts_with("DELETE"))
                .count();
            if method == "DELETE" && deletes == 1 {
                // The first abort finds no server.
                Vec::new()
            } else if method == "GET" && target.contains("uploadId=") {
                // Aborted: the upload is gone.
                b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec()
            } else if method == "DELETE" {
                b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n".to_vec()
            } else {
                ok("")
            }
        })
        .await;
        let dir = tempfile::tempdir().unwrap();
        let remote = fake_remote(port, &dir.path().join("known")).await;
        let server = remote.server();
        uploads::started(uploads::Upload {
            discard: false,
            ..uploads::tests::upload(&server, "dir/k", "offline-1")
        });
        remote
            .discard_unfinished(&RemotePath::parse("/b/dir/k").unwrap())
            .await
            .unwrap();
        let waiting = uploads::given_up(&server);
        assert_eq!(waiting.len(), 1, "kept until it can be aborted");
        assert_eq!(uploads::unfinished(&server, "b", "dir/k"), None);

        // The next connection to the server aborts it.
        let _again = fake_remote(port, &dir.path().join("known")).await;
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !uploads::given_up(&server).is_empty() {
            assert!(std::time::Instant::now() < deadline, "not aborted");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let deletes: Vec<_> = requests
            .lock()
            .unwrap()
            .iter()
            .filter(|request| request.starts_with("DELETE"))
            .cloned()
            .collect();
        assert_eq!(deletes, ["DELETE /b/dir/k?uploadId=offline-1"; 2]);
    }

    #[tokio::test]
    async fn a_new_file_is_refused_where_the_server_ignores_the_condition() {
        // `x` is there; the server would take any upload.
        let (port, _, _server) = fake_server(|method, target, _| {
            if method == "HEAD" && target == "/b/x" {
                b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\nConnection: close\r\n\r\n".to_vec()
            } else if method == "HEAD" && target.starts_with("/b/") {
                b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec()
            } else if method == "GET" {
                ok("<ListBucketResult><IsTruncated>false</IsTruncated></ListBucketResult>")
            } else {
                ok("")
            }
        })
        .await;
        let dir = tempfile::tempdir().unwrap();
        let remote = fake_remote(port, &dir.path().join("known")).await;
        let x = RemotePath::parse("/b/x").unwrap();
        assert!(matches!(
            remote.open_writer(&x, 0).await.err(),
            Some(Error::AlreadyExists { .. })
        ));
        assert!(remote.open_replacing_writer(&x).await.is_ok());
        let y = RemotePath::parse("/b/y").unwrap();
        assert!(remote.open_writer(&y, 0).await.is_ok());
    }

    #[tokio::test]
    async fn a_file_that_appears_during_a_large_upload_is_not_replaced() {
        // `late` appears once the first part arrived; the server would
        // complete the upload regardless.
        let appeared = Arc::new(AtomicBool::new(false));
        let requests = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let (flag, seen) = (Arc::clone(&appeared), Arc::clone(&requests));
        let (port, _, _server) = fake_server(move |method, target, _| {
            seen.lock().unwrap().push(format!("{method} {target}"));
            let missing =
                b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
            if method == "POST" && target.contains("uploads") && !target.contains("uploadId") {
                ok("<InitiateMultipartUploadResult><UploadId>u1</UploadId>\
                    </InitiateMultipartUploadResult>")
            } else if method == "PUT" && target.contains("partNumber=") {
                flag.store(true, Ordering::SeqCst);
                b"HTTP/1.1 200 OK\r\nETag: \"p\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    .to_vec()
            } else if method == "HEAD" && target == "/b/late" && flag.load(Ordering::SeqCst) {
                b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\nConnection: close\r\n\r\n".to_vec()
            } else if (method == "HEAD" && target.starts_with("/b/"))
                || (method == "GET" && target.contains("uploadId="))
            {
                missing.to_vec()
            } else if method == "GET" {
                ok("<ListBucketResult><IsTruncated>false</IsTruncated></ListBucketResult>")
            } else if method == "DELETE" {
                b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n".to_vec()
            } else {
                ok("")
            }
        })
        .await;
        let dir = tempfile::tempdir().unwrap();
        let remote = fake_remote_with(port, &dir.path().join("known"), |options| {
            options.part_size = 4;
        })
        .await;
        let late = RemotePath::parse("/b/late").unwrap();
        let mut writer = remote.open_writer(&late, 0).await.unwrap();
        writer
            .write(Bytes::from_static(b"0123456789"))
            .await
            .unwrap();
        assert!(matches!(
            writer.finish().await,
            Err(Error::AlreadyExists { .. })
        ));
        let requests = requests.lock().unwrap();
        assert!(
            !requests
                .iter()
                .any(|request| request.starts_with("POST /b/late?uploadId=")),
            "not completed: {requests:?}"
        );
    }

    #[tokio::test]
    async fn an_upload_whose_parts_may_not_be_listed_starts_again() {
        let (port, _, _server) = fake_server(|method, target, _| {
            if method == "GET" && target.contains("uploadId=") {
                b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec()
            } else if method == "HEAD" && target.starts_with("/b/") {
                b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec()
            } else if method == "GET" {
                ok("<ListBucketResult><IsTruncated>false</IsTruncated></ListBucketResult>")
            } else {
                ok("")
            }
        })
        .await;
        let dir = tempfile::tempdir().unwrap();
        let remote = fake_remote(port, &dir.path().join("known")).await;
        uploads::started(uploads::tests::upload(&remote.server(), "big", "refused-1"));
        let big = RemotePath::parse("/b/big").unwrap();
        assert!(matches!(
            remote.resume_writer(&big, 16 << 20, false).await.err(),
            Some(Error::Unsupported(_))
        ));
        uploads::ended("refused-1");
    }

    /// A server that answers like S3 for the object `/b/k`, but breaks off
    /// its download after 1,000 of 10,000,000 bytes, and any listing at
    /// once.
    async fn breaking_server() -> (u16, tokio::task::JoinHandle<()>) {
        let (port, _, task) = fake_server(|method, target, _| {
            if method == "HEAD" {
                ok("")
            } else if target.starts_with("/b/k") {
                let mut answer = b"HTTP/1.1 200 OK\r\nContent-Length: 10000000\r\n\
                                   Connection: close\r\n\r\n"
                    .to_vec();
                answer.extend_from_slice(&[7; 1000]);
                answer
            } else {
                Vec::new()
            }
        })
        .await;
        (port, task)
    }

    #[tokio::test]
    async fn a_broken_connection_is_lost_not_failed() {
        let (port, server) = breaking_server().await;
        let dir = tempfile::tempdir().unwrap();
        let remote = fake_remote(port, &dir.path().join("known")).await;
        let object = RemotePath::parse("/b/k").unwrap();
        let mut stream = remote.read_from(&object, 0).await.unwrap();
        let mut received = 0;
        let error = loop {
            match stream.next().await {
                Some(Ok(chunk)) => received += chunk.len(),
                Some(Err(error)) => break error,
                None => panic!("the download cannot be complete"),
            }
        };
        assert!(received < 10_000_000);
        assert!(error.is_connection_lost(), "{error:?}");

        let folder = RemotePath::parse("/b/folder").unwrap();
        let error = remote
            .list(&folder)
            .try_collect::<Vec<_>>()
            .await
            .unwrap_err();
        assert!(error.is_connection_lost(), "{error:?}");

        // The server is gone altogether.
        server.abort();
        let _ = server.await;
        let error = remote
            .list(&folder)
            .try_collect::<Vec<_>>()
            .await
            .unwrap_err();
        assert!(error.is_connection_lost(), "{error:?}");
    }

    /// Keeps the URLs OpenDAL asks for and answers nothing.
    #[derive(Clone, Debug, Default)]
    struct Recording(Arc<std::sync::Mutex<Vec<String>>>);

    impl opendal::HttpTransport for Recording {
        fn fetch(
            &self,
            request: ::http::Request<opendal::Buffer>,
        ) -> impl Future<Output = opendal::Result<::http::Response<opendal::HttpBody>>> + Send
        {
            self.0.lock().unwrap().push(request.uri().to_string());
            std::future::ready(Err(opendal::Error::new(ErrorKind::Unexpected, "recorded")))
        }
    }

    #[tokio::test]
    async fn requests_go_to_the_endpoint_even_if_it_starts_with_the_bucket() {
        for (host, bucket, expected) in [
            (
                "files.example.org",
                "files",
                "https://files.example.org/files/k",
            ),
            ("s3.example.org", "files", "https://s3.example.org/files/k"),
            (
                "s3.eu-west-1.amazonaws.com",
                "photos",
                "https://photos.s3.eu-west-1.amazonaws.com/k",
            ),
        ] {
            let opendal_host = endpoint::host_for_opendal(host, bucket).unwrap();
            let mut builder = opendal::services::S3::default()
                .bucket(bucket)
                .root("/")
                .endpoint(&endpoint::base_url(true, &opendal_host, 443))
                .region("eu-west-1")
                .disable_config_load()
                .disable_ec2_metadata()
                .skip_signature();
            if endpoint::virtual_host(host, bucket) {
                builder = builder.enable_virtual_host_style();
            }
            let operator = Operator::new(builder).unwrap();
            let recording = Recording::default();
            let context = operator
                .base_context()
                .with_http_transport(HttpTransporter::new(recording.clone()));
            let operator = operator.with_context(context);
            let _ = operator.stat("k").await;
            let urls = recording.0.lock().unwrap().clone();
            assert_eq!(urls, [expected], "{host} {bucket}");
        }
    }

    #[test]
    fn keys_opendal_would_change_are_refused() {
        let path = RemotePath::parse("/b/x").unwrap();
        for good in ["a", "a b", "dir/ leading", "dir/name.txt", "ü €"] {
            assert_eq!(usable(&path, good).unwrap(), good);
        }
        for bad in ["trailing ", "tab\t", " leading", " leading/x", "a\n"] {
            assert!(usable(&path, bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn paths_point_at_buckets_and_objects() {
        let path = |text: &str| RemotePath::parse(text).unwrap();
        assert!(matches!(place(&path("/")), Place::Root));
        assert!(matches!(place(&path("/photos")), Place::Bucket("photos")));
        assert!(is_new_bucket_name("my-photos.2024"));
        for name in ["ab", "Photos", "a_b", "-ab", "ab-", "a..b", &"a".repeat(64)] {
            assert!(!is_new_bucket_name(name), "{name}");
        }
        assert!(matches!(
            place(&path("/photos/2024/a.jpg")),
            Place::Object {
                bucket: "photos",
                key: "2024/a.jpg"
            }
        ));
    }

    #[test]
    fn a_folder_hides_a_file_of_the_same_name() {
        let entry = |name: &str, kind| Entry {
            name: EntryName::new(name).unwrap(),
            metadata: Metadata {
                kind,
                size: 0,
                modified: None,
                permissions: None,
            },
        };
        let mut names = OneEntryPerName::default();
        let mut out = Vec::new();
        // A page: folders first, then files, each in key order.
        names.push("p/x/", entry("x", EntryKind::Directory), &mut out);
        names.push("p/a", entry("a", EntryKind::File), &mut out);
        names.push("p/x", entry("x", EntryKind::File), &mut out);
        names.push("p/x!", entry("x!", EntryKind::File), &mut out);
        // The next page: `y/` comes after the file `y` of the page before.
        names.push("p/y", entry("y", EntryKind::File), &mut out);
        names.push("p/y/", entry("y", EntryKind::Directory), &mut out);
        names.push("p/z", entry("z", EntryKind::File), &mut out);
        names.finish(&mut out);
        let mut shown: Vec<_> = out
            .iter()
            .map(|entry| (entry.name.as_str(), entry.kind()))
            .collect();
        shown.sort_unstable();
        assert_eq!(
            shown,
            [
                ("a", EntryKind::File),
                ("x", EntryKind::Directory),
                ("x!", EntryKind::File),
                ("y", EntryKind::Directory),
                ("z", EntryKind::File),
            ]
        );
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
        assert!(matches!(verdict(&answer(403, "")), Verdict::Uncertain));
        assert!(matches!(verdict(&answer(401, "")), Verdict::Rejected));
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
