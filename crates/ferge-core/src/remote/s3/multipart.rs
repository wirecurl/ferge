//! Multipart uploads and copies, made by ferge itself: OpenDAL neither
//! tells an upload's ID (to go on with it after a restart, or to abort
//! exactly it) nor gives a large copy the metadata of its source.

use std::fmt::Write as _;

use bytes::Bytes;
use quick_xml::events::Event;

use super::http::{self, Answer, Http};
use crate::error::{Error, Result};
use crate::path::RemotePath;

/// An object, as multipart requests address it.
#[derive(Clone, Debug)]
pub(super) struct Object {
    pub(super) http: Http,
    /// `https://host/bucket/key` or `https://bucket.host/key`, encoded.
    pub(super) url: String,
    pub(super) region: String,
    /// For errors.
    pub(super) path: RemotePath,
}

/// A part on the server.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Part {
    pub(super) number: u32,
    pub(super) size: u64,
    pub(super) etag: String,
}

/// How a completion ended.
#[derive(Debug)]
pub(super) enum Completion {
    Done,
    /// `If-None-Match: *` failed: something is at the key by now.
    Exists,
    /// The server does not know `If-None-Match` (it said so).
    ConditionUnknown,
}

impl Object {
    async fn send(
        &self,
        method: ::http::Method,
        query: &str,
        headers: &[(&str, String)],
        body: Bytes,
    ) -> Result<Answer> {
        self.http
            .send_with(
                method,
                &format!("{}?{query}", self.url),
                &self.region,
                headers,
                body,
            )
            .await
            .map_err(http::once_connected)
    }

    /// What a refusal means.
    fn refused(&self, answer: &Answer) -> Error {
        let path = self.path.clone();
        match (answer.status, answer.code().as_deref()) {
            (403, _) => Error::PermissionDenied { path },
            (404, Some("NoSuchBucket")) => Error::NotFound { path },
            (500..=599, Some("SlowDown" | "InternalError" | "ServiceUnavailable")) => {
                Error::Disconnected
            }
            _ => Error::Remote {
                path,
                message: answer.message(),
            },
        }
    }

    /// Starts an upload with `headers` (metadata) and returns its ID.
    pub(super) async fn create(&self, headers: &[(&str, String)]) -> Result<String> {
        let answer = self
            .send(::http::Method::POST, "uploads", headers, Bytes::new())
            .await?;
        if !answer.is_success() {
            return Err(self.refused(&answer));
        }
        http::xml_text(&answer.body, "UploadId")
            .filter(|id| !id.is_empty())
            .ok_or_else(|| Error::Remote {
                path: self.path.clone(),
                message: "the server started an upload without naming it".into(),
            })
    }

    /// Uploads part `number`; returns its ETag.
    pub(super) async fn upload_part(&self, id: &str, number: u32, data: Bytes) -> Result<String> {
        let query = format!("partNumber={number}&uploadId={}", encode(id));
        let answer = self.send(::http::Method::PUT, &query, &[], data).await?;
        if !answer.is_success() {
            return Err(self.refused(&answer));
        }
        answer
            .header("etag")
            .map(str::to_owned)
            .ok_or_else(|| Error::Remote {
                path: self.path.clone(),
                message: "the server took a part without confirming it".into(),
            })
    }

    /// Copies `range` (first and last byte) of `source` (`/bucket/key`,
    /// encoded) into part `number`, if the source is still the version
    /// with `etag`; returns the part's ETag.
    pub(super) async fn copy_part(
        &self,
        id: &str,
        number: u32,
        (source, etag): (&str, &str),
        range: (u64, u64),
    ) -> Result<String> {
        let query = format!("partNumber={number}&uploadId={}", encode(id));
        let headers = [
            ("x-amz-copy-source", source.to_owned()),
            ("x-amz-copy-source-if-match", etag.to_owned()),
            (
                "x-amz-copy-source-range",
                format!("bytes={}-{}", range.0, range.1),
            ),
        ];
        let answer = self
            .send(::http::Method::PUT, &query, &headers, Bytes::new())
            .await?;
        // A copy can fail after the 200 has been sent: the error is in
        // the body then.
        if !answer.is_success() || answer.code().is_some() {
            return Err(self.refused(&answer));
        }
        http::xml_text(&answer.body, "ETag").ok_or_else(|| Error::Remote {
            path: self.path.clone(),
            message: "the server copied a part without confirming it".into(),
        })
    }

    /// Copies `source` (`/bucket/key`, encoded) here whole, if it is still
    /// the version with `etag`, with its metadata; with `If-None-Match: *`
    /// if `new_only`. [`Completion::Exists`] stands for either condition
    /// failing: the caller tells which.
    pub(super) async fn copy_whole(
        &self,
        (source, etag): (&str, &str),
        new_only: bool,
    ) -> Result<Completion> {
        let mut headers = vec![
            ("x-amz-copy-source", source.to_owned()),
            ("x-amz-copy-source-if-match", etag.to_owned()),
        ];
        if new_only {
            headers.push(("if-none-match", "*".to_owned()));
        }
        let answer = self
            .http
            .send_with(
                ::http::Method::PUT,
                &self.url,
                &self.region,
                &headers,
                Bytes::new(),
            )
            .await
            .map_err(http::once_connected)?;
        match (answer.status, answer.code().as_deref()) {
            // A copy can fail after the 200 has been sent.
            (200..=299, None) => Ok(Completion::Done),
            (412, _) | (_, Some("PreconditionFailed")) => Ok(Completion::Exists),
            (501, _) | (_, Some("NotImplemented")) if new_only => Ok(Completion::ConditionUnknown),
            _ => Err(self.refused(&answer)),
        }
    }

    /// The parts of upload `id` on the server. `None` if the upload is
    /// gone.
    pub(super) async fn parts(&self, id: &str) -> Result<Option<Vec<Part>>> {
        let mut parts = Vec::new();
        let mut marker = 0_u32;
        loop {
            let mut query = format!("uploadId={}", encode(id));
            if marker > 0 {
                let _ = write!(query, "&part-number-marker={marker}");
            }
            let answer = self
                .send(::http::Method::GET, &query, &[], Bytes::new())
                .await?;
            if answer.status == 404 {
                return Ok(None);
            }
            if !answer.is_success() {
                return Err(self.refused(&answer));
            }
            let (page, next) = parse_parts(&answer.body)?;
            parts.extend(page);
            match next {
                Some(next) if next > marker => marker = next,
                Some(_) => {
                    return Err(Error::Remote {
                        path: self.path.clone(),
                        message: "the server lists the parts of an upload again and again".into(),
                    });
                }
                None => return Ok(Some(parts)),
            }
        }
    }

    /// Completes upload `id` from `parts` (numbers and ETags, in order);
    /// with `If-None-Match: *` if `new_only`.
    pub(super) async fn complete(
        &self,
        id: &str,
        parts: &[(u32, String)],
        new_only: bool,
    ) -> Result<Completion> {
        let mut body = String::from("<CompleteMultipartUpload>");
        for (number, etag) in parts {
            let _ = write!(
                body,
                "<Part><PartNumber>{number}</PartNumber><ETag>{}</ETag></Part>",
                quick_xml::escape::escape(etag.as_str())
            );
        }
        body.push_str("</CompleteMultipartUpload>");
        let mut headers = vec![("content-type", "application/xml".to_owned())];
        if new_only {
            headers.push(("if-none-match", "*".to_owned()));
        }
        let query = format!("uploadId={}", encode(id));
        let answer = self
            .send(::http::Method::POST, &query, &headers, Bytes::from(body))
            .await?;
        match (answer.status, answer.code().as_deref()) {
            // A completion can fail after the 200 has been sent.
            (200..=299, None) => Ok(Completion::Done),
            (412, _) | (_, Some("PreconditionFailed")) => Ok(Completion::Exists),
            (501, _) | (_, Some("NotImplemented")) if new_only => Ok(Completion::ConditionUnknown),
            _ => Err(self.refused(&answer)),
        }
    }

    /// Aborts upload `id`, so that its parts go. An upload that is gone
    /// already counts as aborted.
    pub(super) async fn abort(&self, id: &str) -> Result<()> {
        let query = format!("uploadId={}", encode(id));
        let answer = self
            .send(::http::Method::DELETE, &query, &[], Bytes::new())
            .await?;
        if answer.is_success() || answer.status == 404 {
            Ok(())
        } else {
            Err(self.refused(&answer))
        }
    }
}

/// Percent-encodes a query value or a path segment.
pub(super) fn encode(text: &str) -> String {
    super::encode_segment(text)
}

/// The parts of a `ListPartsResult`, and where the next page starts.
fn parse_parts(xml: &[u8]) -> Result<(Vec<Part>, Option<u32>)> {
    let mut reader = quick_xml::Reader::from_reader(xml);
    let mut path: Vec<String> = Vec::new();
    let mut parts = Vec::new();
    let mut current = (String::new(), String::new(), String::new());
    let mut truncated = false;
    let mut next = None;
    let mut text = String::new();
    let mut buffer = Vec::new();
    loop {
        let event = reader
            .read_event_into(&mut buffer)
            .map_err(|error| Error::protocol("reading the parts of an upload", error))?;
        match &event {
            Event::Start(start) => {
                let name = start.local_name().into_inner().to_owned();
                if name == "Part" {
                    current = Default::default();
                }
                path.push(name);
                text.clear();
            }
            Event::Text(_) | Event::GeneralRef(_) => {
                text.push_str(&http::text_of(&event).unwrap_or_default());
            }
            Event::End(_) => {
                let parent = path.len().checked_sub(2).and_then(|index| path.get(index));
                match (parent.map(String::as_str), path.last().map(String::as_str)) {
                    (Some("Part"), Some("PartNumber")) => current.0.clone_from(&text),
                    (Some("Part"), Some("Size")) => current.1.clone_from(&text),
                    (Some("Part"), Some("ETag")) => current.2.clone_from(&text),
                    (_, Some("Part")) => {
                        if let (Ok(number), Ok(size)) =
                            (current.0.trim().parse(), current.1.trim().parse())
                        {
                            parts.push(Part {
                                number,
                                size,
                                etag: current.2.trim().to_owned(),
                            });
                        }
                    }
                    (_, Some("IsTruncated")) => truncated = text.trim() == "true",
                    (_, Some("NextPartNumberMarker")) => next = text.trim().parse().ok(),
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
    Ok((parts, if truncated { next } else { None }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_parts_of_an_upload() {
        let xml = br#"<ListPartsResult><Bucket>b</Bucket><Key>k</Key><UploadId>u</UploadId>
  <PartNumberMarker>0</PartNumberMarker><NextPartNumberMarker>2</NextPartNumberMarker>
  <IsTruncated>true</IsTruncated>
  <Part><PartNumber>1</PartNumber><ETag>&quot;a1&quot;</ETag><Size>16777216</Size></Part>
  <Part><PartNumber>2</PartNumber><ETag>"b2"</ETag><Size>100</Size></Part>
</ListPartsResult>"#;
        let (parts, next) = parse_parts(xml).unwrap();
        assert_eq!(
            parts,
            [
                Part {
                    number: 1,
                    size: 16_777_216,
                    etag: "\"a1\"".into()
                },
                Part {
                    number: 2,
                    size: 100,
                    etag: "\"b2\"".into()
                },
            ]
        );
        assert_eq!(next, Some(2));
        let (_, last) = parse_parts(
            b"<ListPartsResult><IsTruncated>false</IsTruncated>\
            <NextPartNumberMarker>9</NextPartNumberMarker></ListPartsResult>",
        )
        .unwrap();
        assert_eq!(last, None);
    }
}
