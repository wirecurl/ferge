//! Reading `PROPFIND` answers (`207 Multi-Status`) as they arrive: every
//! `<response>` becomes a [`Found`] as soon as its end tag is read, so a
//! listing of 100,000 entries shows its first rows long before the answer
//! is complete.

use std::time::SystemTime;

use quick_xml::events::Event;
use quick_xml::name::{Namespace, ResolveResult};

use crate::entry::{EntryKind, Metadata};
use crate::error::{Error, Result};

/// What `PROPFIND` asks for: no more than a listing shows.
pub(super) const REQUEST: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<D:propfind xmlns:D="DAV:"><D:prop><D:resourcetype/><D:getcontentlength/><D:getlastmodified/></D:prop></D:propfind>"#;

/// The most one element of the answer may hold (a name, a date); a server
/// must not fill the memory with one.
pub(super) const ELEMENT_LIMIT: usize = 64 * 1024;

const DAV: Namespace<'static> = Namespace("DAV:");

/// One `<response>`: a file or folder, with its `href` as the server sent
/// it (percent-encoded, a path or a whole URL).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Found {
    pub(super) href: String,
    pub(super) metadata: Metadata,
}

/// Turns the events of a multistatus document into [`Found`]s.
#[derive(Debug, Default)]
pub(super) struct Multistatus {
    /// The DAV elements around the current event, outermost first; other
    /// elements as `None`.
    path: Vec<Option<Element>>,
    text: String,
    /// The current text went past [`ELEMENT_LIMIT`].
    overlong: bool,
    response: Response,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Element {
    Multistatus,
    Response,
    Href,
    Status,
    Propstat,
    Prop,
    ResourceType,
    Collection,
    ContentLength,
    LastModified,
}

impl Element {
    fn of(local: &str) -> Option<Self> {
        Some(match local {
            "multistatus" => Self::Multistatus,
            "response" => Self::Response,
            "href" => Self::Href,
            "status" => Self::Status,
            "propstat" => Self::Propstat,
            "prop" => Self::Prop,
            "resourcetype" => Self::ResourceType,
            "collection" => Self::Collection,
            "getcontentlength" => Self::ContentLength,
            "getlastmodified" => Self::LastModified,
            _ => return None,
        })
    }
}

/// What has been read of the current `<response>`.
#[derive(Debug, Default)]
struct Response {
    href: Option<String>,
    /// The status of the response as a whole, which only some send.
    failed: bool,
    collection: bool,
    size: Option<u64>,
    modified: Option<SystemTime>,
}

impl Multistatus {
    /// Takes the next event, resolved against its namespace; returns a
    /// response that just ended.
    pub(super) fn event(
        &mut self,
        namespace: &ResolveResult<'_>,
        event: &Event<'_>,
    ) -> Option<Found> {
        let dav = matches!(namespace, ResolveResult::Bound(bound) if *bound == DAV);
        match event {
            Event::Start(start) => {
                let element = dav
                    .then(|| Element::of(start.local_name().into_inner()))
                    .flatten();
                self.open(element);
                None
            }
            Event::Empty(empty) => {
                let element = dav
                    .then(|| Element::of(empty.local_name().into_inner()))
                    .flatten();
                self.open(element);
                self.close()
            }
            Event::Text(_) | Event::GeneralRef(_) | Event::CData(_) => {
                // An overlong text is dropped whole: an `href` cut short
                // would name something else.
                if let Some(text) = text_of(event) {
                    if self.text.len() + text.len() <= ELEMENT_LIMIT {
                        self.text.push_str(&text);
                    } else {
                        self.overlong = true;
                    }
                }
                None
            }
            Event::End(_) => self.close(),
            _ => None,
        }
    }

    /// How many elements are open.
    pub(super) fn depth(&self) -> usize {
        self.path.len()
    }

    fn open(&mut self, element: Option<Element>) {
        if element == Some(Element::Response) && self.parent(0) == Some(Element::Multistatus) {
            self.response = Response::default();
        }
        if element == Some(Element::Collection) && self.parent(0) == Some(Element::ResourceType) {
            self.response.collection = true;
        }
        self.path.push(element);
        self.text.clear();
        self.overlong = false;
    }

    /// The element `up` levels above the innermost one open (0: the
    /// innermost).
    fn parent(&self, up: usize) -> Option<Element> {
        let index = self.path.len().checked_sub(up + 1)?;
        self.path.get(index).copied().flatten()
    }

    fn close(&mut self) -> Option<Found> {
        let text = std::mem::take(&mut self.text);
        let text = if std::mem::take(&mut self.overlong) {
            ""
        } else {
            text.trim()
        };
        let found = match (self.parent(1), self.parent(0)) {
            (Some(Element::Response), Some(Element::Href)) => {
                self.response.href = Some(text.to_owned());
                None
            }
            (Some(Element::Response), Some(Element::Status)) => {
                self.response.failed = !is_success(text);
                None
            }
            (Some(Element::Prop), Some(Element::ContentLength)) => {
                self.response.size = text.parse().ok();
                None
            }
            (Some(Element::Prop), Some(Element::LastModified)) => {
                self.response.modified = parse_http_date(text);
                None
            }
            (Some(Element::Multistatus), Some(Element::Response)) => {
                let response = std::mem::take(&mut self.response);
                match response.href {
                    Some(href) if !response.failed && !href.is_empty() => Some(Found {
                        href,
                        metadata: Metadata {
                            kind: if response.collection {
                                EntryKind::Directory
                            } else {
                                EntryKind::File
                            },
                            size: if response.collection {
                                0
                            } else {
                                response.size.unwrap_or(0)
                            },
                            modified: response.modified,
                            permissions: None,
                        },
                    }),
                    _ => None,
                }
            }
            _ => None,
        };
        self.path.pop();
        found
    }
}

/// Whether an HTTP status line (`HTTP/1.1 200 OK`) says success.
fn is_success(status: &str) -> bool {
    status
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse::<u16>().ok())
        .is_some_and(|code| (200..300).contains(&code))
}

/// The text a text event, a CDATA section or a reference (`&amp;`)
/// stands for.
fn text_of(event: &Event<'_>) -> Option<String> {
    match event {
        Event::Text(text) => Some(text.xml10_content().into_owned()),
        Event::CData(data) => Some(data.xml10_content().into_owned()),
        Event::GeneralRef(reference) => {
            if let Ok(Some(character)) = reference.resolve_char_ref() {
                return Some(character.to_string());
            }
            quick_xml::escape::resolve_predefined_entity(reference).map(str::to_owned)
        }
        _ => None,
    }
}

/// An HTTP date (`Tue, 15 Nov 1994 08:12:31 GMT`), as `getlastmodified`
/// has it.
pub(super) fn parse_http_date(text: &str) -> Option<SystemTime> {
    let zoned = jiff::fmt::rfc2822::parse(text).ok()?;
    SystemTime::try_from(zoned.timestamp()).ok()
}

/// Reads a whole multistatus document (for tests and short answers).
pub(super) fn parse_all(xml: &[u8]) -> Result<Vec<Found>> {
    let mut reader = quick_xml::reader::NsReader::from_reader(xml);
    let mut multistatus = Multistatus::default();
    let mut found = Vec::new();
    let mut buffer = Vec::new();
    loop {
        let (namespace, event) = reader
            .read_resolved_event_into(&mut buffer)
            .map_err(|error| Error::protocol("reading a WebDAV listing", error))?;
        if matches!(event, Event::Eof) {
            break;
        }
        found.extend(multistatus.event(&namespace, &event));
        if multistatus.depth() > super::DEPTH_LIMIT {
            return Err(Error::protocol(
                "reading a WebDAV answer",
                "it nests deeper than WebDAV does",
            ));
        }
        buffer.clear();
    }
    Ok(found)
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, UNIX_EPOCH};

    use super::*;

    #[test]
    fn reads_files_and_folders_whatever_the_prefix() {
        let xml = br#"<?xml version="1.0" encoding="utf-8"?>
<multistatus xmlns="DAV:" xmlns:x="urn:other">
  <response>
    <href>/dav/many/</href>
    <propstat><prop><resourcetype><collection/></resourcetype>
      <getlastmodified>Mon, 23 Nov 2026 21:40:57 GMT</getlastmodified></prop>
      <status>HTTP/1.1 200 OK</status></propstat>
  </response>
  <response>
    <href>/dav/many/a%20b&amp;c.txt</href>
    <propstat><prop><resourcetype/><getcontentlength>1234</getcontentlength>
      <x:href>/not/this</x:href></prop>
      <status>HTTP/1.1 200 OK</status></propstat>
    <propstat><prop><getlastmodified/></prop><status>HTTP/1.1 404 Not Found</status></propstat>
  </response>
</multistatus>"#;
        let found = parse_all(xml).unwrap();
        assert_eq!(found.len(), 2);
        assert_eq!(found[0].href, "/dav/many/");
        assert_eq!(found[0].metadata.kind, EntryKind::Directory);
        assert_eq!(
            found[0].metadata.modified,
            Some(UNIX_EPOCH + Duration::from_secs(1_795_470_057))
        );
        assert_eq!(found[1].href, "/dav/many/a%20b&c.txt");
        assert_eq!(found[1].metadata.kind, EntryKind::File);
        assert_eq!(found[1].metadata.size, 1234);
        assert_eq!(found[1].metadata.modified, None);

        let prefixed = br#"<D:multistatus xmlns:D="DAV:"><D:response>
            <D:href>http://example.org/x/</D:href><D:status>HTTP/1.1 404 Not Found</D:status>
            </D:response><D:response><D:href><![CDATA[/x/y]]></D:href>
            <D:propstat><D:prop><D:resourcetype><D:collection/></D:resourcetype></D:prop>
            </D:propstat></D:response></D:multistatus>"#;
        let found = parse_all(prefixed).unwrap();
        assert_eq!(found.len(), 1, "a failed response is left out");
        assert_eq!(found[0].href, "/x/y");
        assert_eq!(found[0].metadata.kind, EntryKind::Directory);
    }

    #[test]
    fn elements_in_other_namespaces_or_places_count_for_nothing() {
        let xml = br#"<multistatus xmlns="DAV:" xmlns:o="urn:o"><response>
            <href>/a</href><propstat><prop><o:resourcetype><collection/></o:resourcetype>
            <o:getcontentlength>5</o:getcontentlength></prop></propstat></response>
            <o:response><href>/b</href></o:response></multistatus>"#;
        let found = parse_all(xml).unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].metadata.kind, EntryKind::File);
        assert_eq!(found[0].metadata.size, 0);
    }

    #[test]
    fn overlong_texts_are_left_out() {
        let long = "a".repeat(ELEMENT_LIMIT * 2);
        let xml = format!(
            r#"<multistatus xmlns="DAV:"><response><href>{long}</href></response></multistatus>"#
        );
        assert_eq!(parse_all(xml.as_bytes()).unwrap(), []);
    }

    #[test]
    fn deep_nesting_is_refused() {
        let deep = format!(
            r#"<multistatus xmlns="DAV:">{}"#,
            "<a>".repeat(super::super::DEPTH_LIMIT + 1)
        );
        assert!(parse_all(deep.as_bytes()).is_err());
    }

    #[test]
    fn http_dates() {
        assert_eq!(
            parse_http_date("Thu, 01 Jan 1970 00:00:10 GMT"),
            Some(UNIX_EPOCH + Duration::from_secs(10))
        );
        assert_eq!(parse_http_date("yesterday"), None);
    }
}
