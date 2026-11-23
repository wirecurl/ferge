//! The HTTP client the S3 backend and OpenDAL share, with ferge's TLS
//! settings, and the few requests ferge makes itself: the bucket list and
//! a bucket's region, which OpenDAL does not ask for. They are signed the
//! way OpenDAL signs its own.

use std::sync::Arc;
use std::time::{Duration, SystemTime};

use bytes::Bytes;
use quick_xml::events::Event;
use reqsign_aws_v4::{Credential, RequestSigner, StaticCredentialProvider};
use reqsign_core::{Context, Signer};
use secrecy::{ExposeSecret as _, SecretString};

use super::S3Options;
use crate::error::{Error, Result};
use crate::tls::TlsClient;

/// An access key and its secret.
#[derive(Clone)]
pub(super) struct Credentials {
    pub(super) access_key: String,
    pub(super) secret_key: SecretString,
}

impl std::fmt::Debug for Credentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Credentials")
            .field("access_key", &self.access_key)
            .finish_non_exhaustive()
    }
}

/// The HTTP client for one endpoint. With TLS, it trusts what
/// [`crate::tls::establish`] settled on for the server.
pub(super) fn client(tls: Option<&TlsClient>, options: &S3Options) -> Result<reqwest::Client> {
    let mut builder = reqwest::Client::builder()
        // Several connections carry large transfers better than one
        // multiplexed HTTP/2 connection.
        .http1_only()
        // Straight to the server, as SFTP and FTP go: a proxy from the
        // environment would see the requests, and its certificate would be
        // taken for the server's.
        .no_proxy()
        // A signed request must not wander off to another host; S3 says
        // where a bucket is instead (and ferge goes there itself).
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

/// The most an answer may hold that is read whole (not a download): a
/// bucket list of 10,000 buckets or a page of 1,000 objects is a few MB.
pub(super) const ANSWER_LIMIT: usize = 16 * 1024 * 1024;

/// An endpoint, reached with a client and signing with the credentials.
#[derive(Clone, Debug)]
pub(super) struct Http {
    pub(super) client: reqwest::Client,
    /// `https://host:port`.
    pub(super) base: String,
    pub(super) credentials: Option<Arc<Credentials>>,
}

/// What the server answered.
#[derive(Debug)]
pub(super) struct Answer {
    pub(super) status: u16,
    pub(super) headers: http::HeaderMap,
    pub(super) body: Bytes,
}

impl Answer {
    pub(super) fn is_success(&self) -> bool {
        (200..300).contains(&self.status)
    }

    /// The `Code` of an S3 error document, e.g. `AccessDenied`.
    pub(super) fn code(&self) -> Option<String> {
        xml_text(&self.body, "Code")
    }

    /// What went wrong, in the server's words.
    pub(super) fn message(&self) -> String {
        xml_text(&self.body, "Message")
            .or_else(|| self.code())
            .unwrap_or_else(|| format!("the server answered with HTTP status {}", self.status))
    }

    /// A header as text.
    pub(super) fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name)?.to_str().ok()
    }
}

impl Http {
    /// Sends a request without a body to `path_and_query` (already
    /// percent-encoded), signed for `region` unless anonymous.
    pub(super) async fn send(
        &self,
        method: http::Method,
        path_and_query: &str,
        region: &str,
    ) -> Result<Answer> {
        self.send_to(method, &format!("{}{path_and_query}", self.base), region)
            .await
    }

    /// Sends a request without a body to `url` (already percent-encoded),
    /// signed for `region` unless anonymous.
    pub(super) async fn send_to(
        &self,
        method: http::Method,
        url: &str,
        region: &str,
    ) -> Result<Answer> {
        let request = http::Request::builder()
            .method(method)
            .uri(url)
            .body(())
            .map_err(|error| Error::protocol("building an S3 request", error))?;
        let (mut parts, ()) = request.into_parts();
        if let Some(credentials) = &self.credentials {
            signer(credentials, region)
                .sign(&mut parts, None)
                .await
                .map_err(|error| Error::protocol("signing an S3 request", error))?;
        }
        let request = reqwest::Request::try_from(http::Request::from_parts(
            parts,
            reqwest::Body::from(Bytes::new()),
        ))
        .map_err(|error| Error::protocol("building an S3 request", error))?;
        let response = self
            .client
            .execute(request)
            .await
            .map_err(|error| transport_error(&self.base, error))?;
        let status = response.status().as_u16();
        let headers = response.headers().clone();
        // A server must not fill the memory with an answer.
        let mut response = response;
        let mut body = bytes::BytesMut::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|error| transport_error(&self.base, error))?
        {
            if body.len() + chunk.len() > ANSWER_LIMIT {
                return Err(Error::protocol(
                    "reading the S3 server's answer",
                    "the answer is larger than 16 MiB",
                ));
            }
            body.extend_from_slice(&chunk);
        }
        let body = body.freeze();
        Ok(Answer {
            status,
            headers,
            body,
        })
    }
}

/// A signer for requests to `region`, as OpenDAL makes it.
pub(super) fn signer(credentials: &Credentials, region: &str) -> Signer<Credential> {
    Signer::new(
        Context::new(),
        StaticCredentialProvider::new(
            &credentials.access_key,
            credentials.secret_key.expose_secret(),
        ),
        RequestSigner::new("s3", region),
    )
}

/// A failure to reach the server or to read its answer.
pub(super) fn transport_error(target: &str, error: reqwest::Error) -> Error {
    if error.is_connect() {
        Error::Connect {
            target: target.to_owned(),
            source: std::io::Error::other(error.without_url()),
        }
    } else if error.is_timeout() {
        Error::Timeout("S3 request")
    } else if error.is_request() || error.is_body() {
        // The connection broke while the request or the answer was on its
        // way.
        tracing::debug!(error = %error.without_url(), "S3 connection broke");
        Error::Disconnected
    } else {
        Error::protocol("talking to the S3 server", error.without_url())
    }
}

/// `error` of a request made once connected: the server not being there
/// any more is a lost connection, which transfers wait out.
pub(super) fn once_connected(error: Error) -> Error {
    match error {
        Error::Connect { target, source } => {
            tracing::debug!(%target, %source, "S3 server not reachable");
            Error::Disconnected
        }
        error => error,
    }
}

/// A bucket from `ListBuckets`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Bucket {
    pub(super) name: String,
    pub(super) created: Option<SystemTime>,
}

/// The buckets of a `ListAllMyBucketsResult`.
pub(super) fn parse_buckets(xml: &[u8]) -> Result<Vec<Bucket>> {
    let mut reader = quick_xml::Reader::from_reader(xml);
    let mut buckets = Vec::new();
    let mut path: Vec<String> = Vec::new();
    let mut current: Option<Bucket> = None;
    let mut created = String::new();
    let mut buffer = Vec::new();
    loop {
        let event = reader
            .read_event_into(&mut buffer)
            .map_err(|error| Error::protocol("reading the bucket list", error))?;
        match event {
            Event::Start(start) => {
                let name = start.local_name().into_inner().to_owned();
                if name == "Bucket" && path.last().is_some_and(|last| last == "Buckets") {
                    current = Some(Bucket {
                        name: String::new(),
                        created: None,
                    });
                    created.clear();
                }
                path.push(name);
            }
            Event::End(_) => {
                if path.pop().as_deref() == Some("Bucket")
                    && let Some(mut bucket) = current.take()
                    && !bucket.name.is_empty()
                {
                    bucket.created = parse_time(created.trim());
                    buckets.push(bucket);
                }
            }
            Event::Text(_) | Event::GeneralRef(_) => {
                if let (Some(bucket), Some(field), Some(text)) =
                    (current.as_mut(), path.last(), text_of(&event))
                {
                    match field.as_str() {
                        "Name" => bucket.name.push_str(&text),
                        "CreationDate" => created.push_str(&text),
                        _ => {}
                    }
                }
            }
            Event::Eof => break,
            _ => {}
        }
        buffer.clear();
    }
    Ok(buckets)
}

/// The text a text event or a reference (`&amp;`) stands for.
fn text_of(event: &Event<'_>) -> Option<String> {
    match event {
        Event::Text(text) => Some(text.xml10_content().into_owned()),
        Event::GeneralRef(reference) => {
            if let Ok(Some(character)) = reference.resolve_char_ref() {
                return Some(character.to_string());
            }
            quick_xml::escape::resolve_predefined_entity(reference).map(str::to_owned)
        }
        _ => None,
    }
}

/// One page of a `ListObjectsV2` listing, with the delimiter `/`.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Page {
    /// The keys of the folders (`prefix/name/`).
    pub(super) folders: Vec<String>,
    pub(super) files: Vec<Object>,
    /// Where the next page starts, if the server says.
    pub(super) next: Option<String>,
    /// Whether there is more than this page. A server that says so without
    /// saying where it goes on (`ListObjects` version 1) can answer
    /// whether something is there, but cannot be listed further.
    pub(super) truncated: bool,
}

/// An object of a listing.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Object {
    pub(super) key: String,
    pub(super) size: u64,
    pub(super) modified: Option<SystemTime>,
}

/// Reads a `ListBucketResult`. Keys come URL-encoded where the server says
/// so (`EncodingType`), and are taken exactly as they are: a key may end in
/// a space, and one that the text of an XML element cannot carry is no
/// reason to show another.
pub(super) fn parse_page(xml: &[u8]) -> Result<Page> {
    let mut reader = quick_xml::Reader::from_reader(xml);
    let mut path: Vec<String> = Vec::new();
    let mut page = Page::default();
    let mut encoded = false;
    let mut truncated = false;
    let mut text = String::new();
    let mut file: Option<(String, String, String)> = None;
    let mut buffer = Vec::new();
    loop {
        let event = reader
            .read_event_into(&mut buffer)
            .map_err(|error| Error::protocol("reading a listing", error))?;
        match &event {
            Event::Start(start) => {
                let name = start.local_name().into_inner().to_owned();
                if name == "Contents" && path.len() == 1 {
                    file = Some(Default::default());
                }
                path.push(name);
                text.clear();
            }
            Event::Empty(_) => text.clear(),
            Event::Text(_) | Event::GeneralRef(_) => {
                text.push_str(&text_of(&event).unwrap_or_default());
            }
            Event::End(_) => {
                let parent = path.len().checked_sub(2).and_then(|index| path.get(index));
                match (parent.map(String::as_str), path.last().map(String::as_str)) {
                    (Some("ListBucketResult"), Some("IsTruncated")) => {
                        truncated = text.trim() == "true";
                    }
                    (Some("ListBucketResult"), Some("NextContinuationToken")) => {
                        page.next = Some(text.clone());
                    }
                    (Some("ListBucketResult"), Some("EncodingType")) => {
                        encoded = text.trim() == "url";
                    }
                    (Some("CommonPrefixes"), Some("Prefix")) => page.folders.push(text.clone()),
                    (Some("Contents"), Some("Key")) => {
                        if let Some(file) = &mut file {
                            file.0.clone_from(&text);
                        }
                    }
                    (Some("Contents"), Some("Size")) => {
                        if let Some(file) = &mut file {
                            file.1.clone_from(&text);
                        }
                    }
                    (Some("Contents"), Some("LastModified")) => {
                        if let Some(file) = &mut file {
                            file.2.clone_from(&text);
                        }
                    }
                    (Some("ListBucketResult"), Some("Contents")) => {
                        if let Some((key, size, modified)) = file.take() {
                            page.files.push(Object {
                                key,
                                size: size.trim().parse().unwrap_or(0),
                                modified: parse_time(modified.trim()),
                            });
                        }
                    }
                    _ => {}
                }
                path.pop();
                text.clear();
            }
            Event::Eof => break,
            _ => {}
        }
        buffer.clear();
    }
    if encoded {
        for folder in &mut page.folders {
            *folder = form_decode(folder)?;
        }
        for file in &mut page.files {
            file.key = form_decode(&file.key)?;
        }
    }
    page.truncated = truncated;
    if !truncated || page.next.as_deref().is_some_and(str::is_empty) {
        page.next = None;
    }
    Ok(page)
}

/// Decodes what S3 sends with `encoding-type=url`: `%XX`, and `+` for a
/// space. The result must be UTF-8.
fn form_decode(text: &str) -> Result<String> {
    let invalid = || Error::protocol("reading a listing", format!("badly encoded key {text:?}"));
    let bytes = text.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'%' => {
                let hex = bytes.get(index + 1..index + 3).ok_or_else(invalid)?;
                let hex = std::str::from_utf8(hex).map_err(|_| invalid())?;
                decoded.push(u8::from_str_radix(hex, 16).map_err(|_| invalid())?);
                index += 3;
            }
            b'+' => {
                decoded.push(b' ');
                index += 1;
            }
            byte => {
                decoded.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8(decoded).map_err(|_| invalid())
}

/// A multipart upload in progress, from `ListMultipartUploads`.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Upload {
    pub(super) key: String,
    pub(super) id: String,
    pub(super) initiated: Option<SystemTime>,
}

/// The uploads of a `ListMultipartUploadsResult`.
pub(super) fn parse_uploads(xml: &[u8]) -> Result<Vec<Upload>> {
    let mut reader = quick_xml::Reader::from_reader(xml);
    let mut path: Vec<String> = Vec::new();
    let mut uploads = Vec::new();
    let mut current: Option<(String, String, String)> = None;
    let mut text = String::new();
    let mut buffer = Vec::new();
    loop {
        let event = reader
            .read_event_into(&mut buffer)
            .map_err(|error| Error::protocol("reading the uploads in progress", error))?;
        match &event {
            Event::Start(start) => {
                let name = start.local_name().into_inner().to_owned();
                if name == "Upload" {
                    current = Some(Default::default());
                }
                path.push(name);
                text.clear();
            }
            Event::Text(_) | Event::GeneralRef(_) => {
                text.push_str(&text_of(&event).unwrap_or_default());
            }
            Event::End(_) => {
                let parent = path.len().checked_sub(2).and_then(|index| path.get(index));
                match (parent.map(String::as_str), path.last().map(String::as_str)) {
                    (Some("Upload"), Some("Key")) => {
                        if let Some(upload) = &mut current {
                            upload.0.clone_from(&text);
                        }
                    }
                    (Some("Upload"), Some("UploadId")) => {
                        if let Some(upload) = &mut current {
                            upload.1.clone_from(&text);
                        }
                    }
                    (Some("Upload"), Some("Initiated")) => {
                        if let Some(upload) = &mut current {
                            upload.2.clone_from(&text);
                        }
                    }
                    (_, Some("Upload")) => {
                        if let Some((key, id, initiated)) = current.take() {
                            uploads.push(Upload {
                                key,
                                id,
                                initiated: parse_time(initiated.trim()),
                            });
                        }
                    }
                    _ => {}
                }
                path.pop();
                text.clear();
            }
            Event::Eof => break,
            _ => {}
        }
        buffer.clear();
    }
    Ok(uploads)
}

/// An ISO 8601 time as S3 writes it, `2024-05-01T10:00:00.000Z`.
pub(super) fn parse_time(text: &str) -> Option<SystemTime> {
    SystemTime::try_from(text.parse::<jiff::Timestamp>().ok()?).ok()
}

/// The text of the first `element` in an XML document.
fn xml_text(xml: &[u8], element: &str) -> Option<String> {
    let mut reader = quick_xml::Reader::from_reader(xml);
    let mut buffer = Vec::new();
    let mut inside = false;
    let mut text = String::new();
    loop {
        let event = reader.read_event_into(&mut buffer).ok()?;
        match &event {
            Event::Start(start) if start.local_name().into_inner() == element => inside = true,
            Event::Text(_) | Event::GeneralRef(_) if inside => text.push_str(&text_of(&event)?),
            Event::End(_) if inside => {
                let text = text.trim();
                return (!text.is_empty()).then(|| text.to_owned());
            }
            Event::Eof => return None,
            _ => {}
        }
        buffer.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_bucket_list() {
        let xml = br#"<?xml version="1.0" encoding="UTF-8"?>
<ListAllMyBucketsResult xmlns="http://s3.amazonaws.com/doc/2006-03-01/">
  <Owner><ID>abc</ID><DisplayName>me</DisplayName></Owner>
  <Buckets>
    <Bucket><Name>photos</Name><CreationDate>2024-05-01T10:00:00.000Z</CreationDate></Bucket>
    <Bucket><Name>a&amp;b</Name><CreationDate>not a date</CreationDate></Bucket>
  </Buckets>
</ListAllMyBucketsResult>"#;
        let buckets = parse_buckets(xml).unwrap();
        assert_eq!(buckets.len(), 2);
        assert_eq!(buckets[0].name, "photos");
        assert_eq!(
            buckets[0].created,
            SystemTime::try_from("2024-05-01T10:00:00Z".parse::<jiff::Timestamp>().unwrap()).ok()
        );
        assert_eq!(buckets[1].name, "a&b");
        assert_eq!(buckets[1].created, None);
        let none = parse_buckets(b"<ListAllMyBucketsResult><Buckets/></ListAllMyBucketsResult>");
        assert_eq!(none.unwrap(), []);
    }

    #[test]
    fn reads_listing_pages_exactly() {
        let xml = br#"<?xml version="1.0" encoding="UTF-8"?>
<ListBucketResult xmlns="http://s3.amazonaws.com/doc/2006-03-01/">
  <Name>b</Name><Prefix>p/</Prefix><KeyCount>3</KeyCount><MaxKeys>1000</MaxKeys>
  <Delimiter>%2F</Delimiter><IsTruncated>true</IsTruncated>
  <NextContinuationToken>tok+en/=</NextContinuationToken>
  <Contents><Key>p%2Fa%2Bb+c+</Key><LastModified>2024-05-01T10:00:00.000Z</LastModified>
    <ETag>&quot;x&quot;</ETag><Size>12</Size><StorageClass>STANDARD</StorageClass></Contents>
  <Contents><Key>p/ctl%01x</Key><Size>0</Size></Contents>
  <CommonPrefixes><Prefix>p/sub%20dir/</Prefix></CommonPrefixes>
  <EncodingType>url</EncodingType>
</ListBucketResult>"#;
        let page = parse_page(xml).unwrap();
        assert_eq!(page.folders, ["p/sub dir/"]);
        assert_eq!(page.files.len(), 2);
        assert_eq!(page.files[0].key, "p/a+b c ", "a trailing space stays");
        assert_eq!(page.files[0].size, 12);
        assert!(page.files[0].modified.is_some());
        assert_eq!(page.files[1].key, "p/ctl\u{1}x");
        assert_eq!(
            page.next.as_deref(),
            Some("tok+en/="),
            "tokens are not decoded"
        );

        // A server that ignores encoding-type: taken as written.
        let raw = parse_page(
            b"<ListBucketResult><IsTruncated>false</IsTruncated>\
              <Contents><Key>p/100% done </Key><Size>1</Size></Contents></ListBucketResult>",
        )
        .unwrap();
        assert_eq!(raw.files[0].key, "p/100% done ");
        assert_eq!(raw.next, None);

        // More, but no token: known as more, without a way on.
        let stuck =
            parse_page(b"<ListBucketResult><IsTruncated>true</IsTruncated></ListBucketResult>")
                .unwrap();
        assert!(stuck.truncated && stuck.next.is_none());
        assert!(form_decode("bad%zz").is_err());
        assert!(form_decode("%ff").is_err());
    }

    #[test]
    fn reads_uploads_in_progress() {
        let xml = br"<ListMultipartUploadsResult><Bucket>b</Bucket><KeyMarker></KeyMarker>
  <Upload><Key>a b</Key><UploadId>id-1</UploadId><Initiator><ID>x</ID></Initiator>
    <Initiated>2024-05-01T10:00:00.000Z</Initiated></Upload>
  <Upload><Key>c</Key><UploadId>id-2</UploadId></Upload>
</ListMultipartUploadsResult>";
        let uploads = parse_uploads(xml).unwrap();
        assert_eq!(uploads.len(), 2);
        assert_eq!(
            (uploads[0].key.as_str(), uploads[0].id.as_str()),
            ("a b", "id-1")
        );
        assert!(uploads[0].initiated.is_some());
        assert_eq!(uploads[1].initiated, None);
    }

    #[test]
    fn reads_error_documents() {
        let answer = Answer {
            status: 403,
            headers: http::HeaderMap::new(),
            body: Bytes::from_static(
                b"<Error><Code>AccessDenied</Code><Message>Access &amp; denied.</Message></Error>",
            ),
        };
        assert_eq!(answer.code().as_deref(), Some("AccessDenied"));
        assert_eq!(answer.message(), "Access & denied.");
        let empty = Answer {
            status: 404,
            headers: http::HeaderMap::new(),
            body: Bytes::new(),
        };
        assert_eq!(empty.code(), None);
        assert_eq!(empty.message(), "the server answered with HTTP status 404");
    }
}
