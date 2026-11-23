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
        let url = format!("{}{path_and_query}", self.base);
        let request = http::Request::builder()
            .method(method)
            .uri(&url)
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
        let body = response
            .bytes()
            .await
            .map_err(|error| transport_error(&self.base, error))?;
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
    } else {
        Error::protocol("talking to the S3 server", error.without_url())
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
