//! Where to connect to: the local file system or a server (SFTP, FTP, S3,
//! WebDAV),
//! optionally at a given directory.
//!
//! A [`Destination`] has a canonical textual form, its *address*, that is
//! accepted by [`Destination::parse`] again. Addresses are what the address
//! field shows and what the connection history records.

use std::fmt::{self, Write as _};

use crate::error::{Error, Result};
use crate::path::RemotePath;
use crate::remote::Remote;
use crate::remote::sftp::SftpOptions;

/// The protocol a server is reached through.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Protocol {
    Sftp,
    Ftp,
    S3,
    WebDav,
}

impl Protocol {
    /// The name shown to people.
    pub fn name(self) -> &'static str {
        match self {
            Self::Sftp => "SFTP",
            Self::Ftp => "FTP",
            Self::S3 => "S3",
            Self::WebDav => "WebDAV",
        }
    }

    /// The port a server listens on unless told otherwise (for FTP with
    /// implicit TLS 990 instead, for S3 and WebDAV over plain HTTP 80).
    pub fn default_port(self) -> u16 {
        match self {
            Self::Sftp => crate::remote::sftp::DEFAULT_PORT,
            Self::Ftp => 21,
            Self::S3 | Self::WebDav => 443,
        }
    }
}

/// The local file system or a server.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Destination {
    /// The local file system, at `path` or the home directory.
    Local { path: Option<RemotePath> },
    /// An SFTP server.
    Sftp(SftpTarget),
    /// An FTP server, with TLS.
    Ftp(FtpTarget),
    /// An S3 endpoint (AWS or a compatible service).
    S3(S3Target),
    /// A WebDAV server.
    WebDav(WebDavTarget),
}

/// How an FTP connection is encrypted.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FtpTls {
    /// `AUTH TLS` on the plain port (21), as most servers do it; `ftp://`.
    /// A server without TLS is used only if the user agrees.
    Explicit,
    /// TLS from the first byte, usually on port 990; `ftps://`.
    Implicit,
}

impl FtpTls {
    fn scheme(self) -> &'static str {
        match self {
            Self::Explicit => "ftp",
            Self::Implicit => "ftps",
        }
    }

    pub fn default_port(self) -> u16 {
        match self {
            Self::Explicit => 21,
            Self::Implicit => 990,
        }
    }
}

/// An FTP server and an optional start directory.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct FtpTarget {
    /// Host name or address.
    pub host: String,
    pub port: Option<u16>,
    /// `anonymous` if unset.
    pub user: Option<String>,
    /// Start directory; the login directory if unset.
    pub path: Option<RemotePath>,
    pub tls: FtpTls,
}

impl FtpTarget {
    /// A target for `host`, which must be a host name or address like for
    /// [`SftpTarget::new`].
    pub fn new(host: &str, tls: FtpTls) -> Result<Self> {
        let host = checked_host(host, false)?;
        Ok(Self {
            host,
            port: None,
            user: None,
            path: None,
            tls,
        })
    }

    /// The port to connect to.
    pub fn port(&self) -> u16 {
        self.port.unwrap_or_else(|| self.tls.default_port())
    }

    /// `user@host:port` with the parts that are set, for labels.
    pub fn authority(&self) -> String {
        authority(self.user.as_deref(), &self.host, self.port)
    }
}

/// An S3 endpoint and an optional start folder: `/` lists the buckets,
/// `/bucket/prefix` is a folder in a bucket.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct S3Target {
    /// Host name or address of the endpoint, e.g. `s3.eu-central-1.amazonaws.com`.
    pub host: String,
    pub port: Option<u16>,
    /// The access key ID; anonymous access (public buckets) if unset.
    pub access_key: Option<String>,
    /// Start folder, `/bucket[/prefix]`; the bucket list if unset.
    pub path: Option<RemotePath>,
    /// The region requests are signed for; found out if unset.
    pub region: Option<String>,
    /// HTTPS, or plain HTTP (`s3+http://`), which only goes after the user
    /// agreed.
    pub https: bool,
}

impl S3Target {
    /// A target for the endpoint `host`, a host name or address like for
    /// [`SftpTarget::new`], over HTTPS.
    pub fn new(host: &str) -> Result<Self> {
        let host = checked_host(host, false)?;
        Ok(Self {
            host,
            port: None,
            access_key: None,
            path: None,
            region: None,
            https: true,
        })
    }

    fn scheme(&self) -> &'static str {
        if self.https { "s3" } else { "s3+http" }
    }

    /// The port to connect to.
    pub fn port(&self) -> u16 {
        self.port.unwrap_or(if self.https { 443 } else { 80 })
    }

    /// `access-key@host:port` with the parts that are set, for labels.
    pub fn authority(&self) -> String {
        authority(self.access_key.as_deref(), &self.host, self.port)
    }

    /// The bucket of the start folder, if one is set.
    pub fn bucket(&self) -> Option<&str> {
        self.path
            .as_ref()
            .and_then(|path| path.as_str().split('/').find(|part| !part.is_empty()))
    }

    /// Whether `name` can be a bucket name: letters, digits, `.`, `-` and
    /// `_`, at most 255 (AWS's rules today are stricter, but older buckets
    /// and other services allow these). Nothing else may get into a URL.
    pub fn is_bucket_name(name: &str) -> bool {
        !name.is_empty()
            && name.len() <= 255
            && name != "."
            && name != ".."
            && name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_'))
    }

    /// Whether `region` can be a region name (`eu-central-1`, `auto`).
    pub fn is_region(region: &str) -> bool {
        !region.is_empty()
            && region.len() <= 64
            && region
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    }
}

/// A WebDAV server and an optional start folder. Paths are the paths of
/// the server's URLs: a service that keeps your files below a path of its
/// own (Nextcloud's `/remote.php/dav/files/you`) is reached with that path
/// as the start folder.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct WebDavTarget {
    /// Host name or address.
    pub host: String,
    pub port: Option<u16>,
    /// The user to log in as, if the server asks for one.
    pub user: Option<String>,
    /// Start folder; `/` if unset.
    pub path: Option<RemotePath>,
    /// HTTPS (`davs://`), or plain HTTP (`dav://`), which only goes after
    /// the user agreed.
    pub https: bool,
}

impl WebDavTarget {
    /// A target for `host`, a host name or address like for
    /// [`SftpTarget::new`], over HTTPS.
    pub fn new(host: &str) -> Result<Self> {
        let host = checked_host(host, false)?;
        Ok(Self {
            host,
            port: None,
            user: None,
            path: None,
            https: true,
        })
    }

    fn scheme(&self) -> &'static str {
        if self.https { "davs" } else { "dav" }
    }

    /// The port to connect to.
    pub fn port(&self) -> u16 {
        self.port.unwrap_or(if self.https { 443 } else { 80 })
    }

    /// `user@host:port` with the parts that are set, for labels.
    pub fn authority(&self) -> String {
        authority(self.user.as_deref(), &self.host, self.port)
    }
}

/// An SFTP server and an optional start directory. Unset values come from
/// `ssh_config` or the defaults.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct SftpTarget {
    /// Host name, address or `ssh_config` alias.
    pub host: String,
    pub port: Option<u16>,
    pub user: Option<String>,
    /// Start directory; the login directory if unset.
    pub path: Option<RemotePath>,
}

impl SftpTarget {
    /// A target for `host` with everything else left to the configuration.
    ///
    /// The host must be a non-empty host name or alias: letters, digits,
    /// `.`, `-`, `_`, `+`, `~`, and `:` and `%` for IPv6 addresses, which may
    /// be in brackets. Aliases may also contain `/`, as some tools write them
    /// to group servers (`team/web`). It must not start with `-` or `/`.
    pub fn new(host: &str) -> Result<Self> {
        Ok(Self {
            host: checked_host(host, true)?,
            port: None,
            user: None,
            path: None,
        })
    }

    /// Connection options for this target with all other settings at their
    /// defaults.
    pub fn options(&self) -> SftpOptions {
        let mut options = SftpOptions::new(self.host.clone());
        options.port = self.port;
        options.user.clone_from(&self.user);
        options
    }

    /// `user@host:port` with the parts that are set, for labels.
    pub fn authority(&self) -> String {
        authority(self.user.as_deref(), &self.host, self.port)
    }
}

/// `user@host:port` with the parts that are set; IPv6 addresses in
/// brackets.
/// `host` without surrounding brackets, if it is a host name or address
/// (see [`SftpTarget::new`]); with `alias`, `/` is allowed too.
fn checked_host(host: &str, alias: bool) -> Result<String> {
    let host = host.trim();
    let bare = host
        .strip_prefix('[')
        .and_then(|inner| inner.strip_suffix(']'))
        .unwrap_or(host);
    let valid = !bare.is_empty()
        && !bare.starts_with(['-', '/'])
        && bare
            .chars()
            .all(|c| (alias || c != '/') && crate::remote::sftp::config::is_alias_char(c));
    if !valid {
        return Err(Error::Config(format!("invalid host {host:?}")));
    }
    Ok(bare.to_owned())
}

fn authority(user: Option<&str>, host: &str, port: Option<u16>) -> String {
    let mut authority = String::new();
    if let Some(user) = user {
        authority.push_str(user);
        authority.push('@');
    }
    if host.contains(':') {
        authority.push('[');
        authority.push_str(host);
        authority.push(']');
    } else {
        authority.push_str(host);
    }
    if let Some(port) = port {
        authority.push(':');
        authority.push_str(&port.to_string());
    }
    authority
}

impl Destination {
    /// Whether `remote` is connected to this file system or server as given
    /// here (host as asked for, and user and port where set); the start
    /// directory is not compared.
    pub fn is_served_by(&self, remote: &dyn Remote) -> bool {
        match (self, remote.destination()) {
            (Self::Local { .. }, _) => remote.is_local(),
            (Self::Sftp(target), Some(Self::Sftp(served))) => {
                target.host.eq_ignore_ascii_case(&served.host)
                    && target
                        .user
                        .as_ref()
                        .is_none_or(|user| served.user.as_ref() == Some(user))
                    && target.port.is_none_or(|port| served.port == Some(port))
            }
            (Self::Ftp(target), Some(Self::Ftp(served))) => {
                target.host.eq_ignore_ascii_case(&served.host)
                    && target.tls == served.tls
                    && target.user == served.user
                    && target.port() == served.port()
            }
            (Self::S3(target), Some(Self::S3(served))) => {
                target.host.eq_ignore_ascii_case(&served.host)
                    && target.https == served.https
                    && target.access_key == served.access_key
                    && target.port() == served.port()
                    && target
                        .region
                        .as_ref()
                        .is_none_or(|region| served.region.as_ref() == Some(region))
            }
            (Self::WebDav(target), Some(Self::WebDav(served))) => {
                target.host.eq_ignore_ascii_case(&served.host)
                    && target.https == served.https
                    && target.user == served.user
                    && target.port() == served.port()
            }
            _ => false,
        }
    }

    /// Parses what a user typed. Accepted forms:
    /// - `local`, or an absolute local path such as `/tmp`
    /// - `sftp://[user@]host[:port][/path]`, the path may be percent-encoded
    /// - `ftp://…` (explicit TLS) and `ftps://…` (implicit TLS), the same way
    /// - `s3://[access-key@]endpoint[:port][/bucket[/path]][?region=…]`, and
    ///   `s3+http://…` for plain HTTP
    /// - `davs://[user@]host[:port][/path]` (HTTPS) and `dav://…` (plain
    ///   HTTP), the path percent-encoded like the others
    /// - `[user@]host[:port]`, which includes plain `ssh_config` aliases
    pub fn parse(input: &str) -> Result<Self> {
        let input = input.trim();
        if input.is_empty() {
            return Err(Error::Config(
                "enter a host, an sftp:// address or a local path".into(),
            ));
        }
        for tls in [FtpTls::Explicit, FtpTls::Implicit] {
            if let Some(rest) = strip_scheme(input, tls.scheme()) {
                let (authority, path) = split_address(rest)?;
                let options = SftpOptions::parse_destination(authority)?;
                let mut target = FtpTarget::new(&options.host, tls)?;
                target.port = options.port;
                target.user = options.user;
                target.path = path;
                return Ok(Self::Ftp(target));
            }
        }
        for https in [true, false] {
            let scheme = if https { "s3" } else { "s3+http" };
            if let Some(rest) = strip_scheme(input, scheme) {
                return parse_s3(rest, https).map(Self::S3);
            }
            let scheme = if https { "davs" } else { "dav" };
            if let Some(rest) = strip_scheme(input, scheme) {
                let (authority, path) = split_address(rest)?;
                let options = SftpOptions::parse_destination(authority)?;
                let mut target = WebDavTarget::new(&options.host)?;
                target.port = options.port;
                target.user = options.user;
                target.path = path.filter(|path| !path.is_root());
                target.https = https;
                return Ok(Self::WebDav(target));
            }
        }
        if input.eq_ignore_ascii_case("local") {
            return Ok(Self::Local { path: None });
        }
        if input.starts_with('/') {
            return Ok(Self::Local {
                path: Some(RemotePath::parse(input)?),
            });
        }
        let (authority, path) = match strip_scheme(input, "sftp") {
            Some(rest) => split_address(rest)?,
            None => (input, None),
        };
        let options = SftpOptions::parse_destination(authority)?;
        // An alias with `/` is written `%2F` in an address (see `Display`);
        // IPv6 addresses keep `%` for their zone.
        let host = if options.host.contains(':') {
            options.host
        } else {
            options.host.replace("%2F", "/").replace("%2f", "/")
        };
        let mut target = SftpTarget::new(&host)?;
        target.port = options.port;
        target.user = options.user;
        target.path = path;
        Ok(Self::Sftp(target))
    }

    /// The canonical address, accepted by [`Destination::parse`].
    pub fn address(&self) -> String {
        self.to_string()
    }

    /// The start directory, if one is set.
    pub fn path(&self) -> Option<&RemotePath> {
        match self {
            Self::Local { path } => path.as_ref(),
            Self::Sftp(target) => target.path.as_ref(),
            Self::Ftp(target) => target.path.as_ref(),
            Self::S3(target) => target.path.as_ref(),
            Self::WebDav(target) => target.path.as_ref(),
        }
    }

    /// The same server or file system at `path`.
    #[must_use]
    pub fn with_path(&self, path: Option<RemotePath>) -> Self {
        match self {
            Self::Local { .. } => Self::Local { path },
            Self::Sftp(target) => Self::Sftp(SftpTarget {
                path,
                ..target.clone()
            }),
            Self::Ftp(target) => Self::Ftp(FtpTarget {
                path,
                ..target.clone()
            }),
            Self::S3(target) => Self::S3(S3Target {
                path,
                ..target.clone()
            }),
            Self::WebDav(target) => Self::WebDav(WebDavTarget {
                path,
                ..target.clone()
            }),
        }
    }

    /// A short name for lists and tab titles: the host or "Local files".
    pub fn title(&self) -> String {
        match self {
            Self::Local { .. } => "Local files".to_owned(),
            Self::Sftp(target) => target.host.clone(),
            Self::Ftp(target) => target.host.clone(),
            Self::S3(target) => target.host.clone(),
            Self::WebDav(target) => target.host.clone(),
        }
    }

    /// The protocol of a server; `None` for this computer.
    pub fn protocol(&self) -> Option<Protocol> {
        match self {
            Self::Local { .. } => None,
            Self::Sftp(_) => Some(Protocol::Sftp),
            Self::Ftp(_) => Some(Protocol::Ftp),
            Self::S3(_) => Some(Protocol::S3),
            Self::WebDav(_) => Some(Protocol::WebDav),
        }
    }
}

impl fmt::Display for Destination {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Local { path: None } => f.write_str("local"),
            Self::Local { path: Some(path) } => f.write_str(path.as_str()),
            Self::Sftp(target) => {
                // A `/` in an alias would start the path.
                let host = target.host.replace('/', "%2F");
                write!(
                    f,
                    "sftp://{}",
                    authority(target.user.as_deref(), &host, target.port)
                )?;
                if let Some(path) = &target.path {
                    f.write_str(&percent_encode_path(path.as_str()))?;
                }
                Ok(())
            }
            Self::Ftp(target) => {
                write!(f, "{}://{}", target.tls.scheme(), target.authority())?;
                if let Some(path) = &target.path {
                    f.write_str(&percent_encode_path(path.as_str()))?;
                }
                Ok(())
            }
            Self::S3(target) => {
                write!(f, "{}://{}", target.scheme(), target.authority())?;
                if let Some(path) = &target.path {
                    f.write_str(&percent_encode_path(path.as_str()))?;
                }
                if let Some(region) = &target.region {
                    write!(f, "?region={region}")?;
                }
                Ok(())
            }
            Self::WebDav(target) => {
                write!(f, "{}://{}", target.scheme(), target.authority())?;
                if let Some(path) = &target.path {
                    f.write_str(&percent_encode_path(path.as_str()))?;
                }
                Ok(())
            }
        }
    }
}

/// Parses what follows `s3://` or `s3+http://`.
fn parse_s3(rest: &str, https: bool) -> Result<S3Target> {
    let (rest, query) = match rest.split_once('?') {
        Some((rest, query)) => (rest, Some(query)),
        None => (rest, None),
    };
    let (authority, path) = split_address(rest)?;
    let options = SftpOptions::parse_destination(authority)?;
    let mut target = S3Target::new(&options.host)?;
    target.port = options.port;
    target.access_key = options.user;
    target.path = path.filter(|path| !path.is_root());
    target.https = https;
    if let Some(bucket) = target.bucket()
        && !S3Target::is_bucket_name(bucket)
    {
        return Err(Error::Config(format!("invalid bucket name {bucket:?}")));
    }
    for pair in query.into_iter().flat_map(|query| query.split('&')) {
        match pair.split_once('=') {
            Some(("region", region)) if S3Target::is_region(region) => {
                target.region = Some(region.to_owned());
            }
            _ => return Err(Error::Config(format!("unknown S3 address option {pair:?}"))),
        }
    }
    Ok(target)
}

/// What follows `scheme://` in `input`, the scheme in any case.
fn strip_scheme<'a>(input: &'a str, scheme: &str) -> Option<&'a str> {
    let (given, rest) = input.split_once("://")?;
    given.eq_ignore_ascii_case(scheme).then_some(rest)
}

/// Splits what follows `scheme://` into the authority and the path.
fn split_address(rest: &str) -> Result<(&str, Option<RemotePath>)> {
    Ok(match rest.find('/') {
        Some(slash) => {
            let path = RemotePath::parse(&percent_decode(&rest[slash..])?)?;
            (&rest[..slash], Some(path))
        }
        None => (rest, None),
    })
}

/// Encodes the characters that would change the meaning of an address:
/// `%`, whitespace, control characters, `?` and `#`.
fn percent_encode_path(path: &str) -> String {
    let mut encoded = String::with_capacity(path.len());
    for c in path.chars() {
        if c == '%' || c == '?' || c == '#' || c.is_whitespace() || c.is_control() {
            let mut buffer = [0; 4];
            for byte in c.encode_utf8(&mut buffer).bytes() {
                let _ = write!(encoded, "%{byte:02X}");
            }
        } else {
            encoded.push(c);
        }
    }
    encoded
}

/// Decodes `%XX` escapes; the result must be valid UTF-8.
fn percent_decode(text: &str) -> Result<String> {
    let invalid = || Error::Config(format!("invalid percent-encoding in {text:?}"));
    let bytes = text.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = bytes.get(i + 1..i + 3).ok_or_else(invalid)?;
            let hex = std::str::from_utf8(hex).map_err(|_| invalid())?;
            decoded.push(u8::from_str_radix(hex, 16).map_err(|_| invalid())?);
            i += 3;
        } else {
            decoded.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(decoded).map_err(|_| invalid())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn this_computer_serves_local_places_only() {
        let local = crate::remote::local::LocalRemote::new();
        assert!(Destination::Local { path: None }.is_served_by(&local));
        assert!(
            !Destination::parse("sftp://user@host")
                .unwrap()
                .is_served_by(&local)
        );
    }

    fn sftp(input: &str) -> SftpTarget {
        match Destination::parse(input) {
            Ok(Destination::Sftp(target)) => target,
            other => panic!("{input:?} parsed as {other:?}"),
        }
    }

    #[test]
    fn local_destinations() {
        assert_eq!(
            Destination::parse("local").unwrap(),
            Destination::Local { path: None }
        );
        assert_eq!(
            Destination::parse(" /tmp/../var ").unwrap().address(),
            "/var"
        );
    }

    #[test]
    fn sftp_destinations() {
        let target = sftp("sftp://ferge@127.0.0.1:2222/home/ferge/with%20space");
        assert_eq!(target.user.as_deref(), Some("ferge"));
        assert_eq!(target.host, "127.0.0.1");
        assert_eq!(target.port, Some(2222));
        assert_eq!(
            target.path.as_ref().map(RemotePath::as_str),
            Some("/home/ferge/with space")
        );
        let alias = sftp("myalias");
        assert_eq!(alias.host, "myalias");
        assert!(alias.path.is_none() && alias.user.is_none() && alias.port.is_none());
        assert_eq!(sftp("[::1]:22").host, "::1");
    }

    #[test]
    fn aliases_with_a_slash() {
        // Written by tools that group servers, e.g. `Host team/web`.
        let Destination::Sftp(alias) = Destination::parse("team/web").unwrap() else {
            panic!("not SFTP");
        };
        assert_eq!(alias.host, "team/web");
        assert!(alias.path.is_none());
        let address = Destination::Sftp(alias.clone()).address();
        assert_eq!(address, "sftp://team%2Fweb");
        assert_eq!(
            Destination::parse(&address).unwrap(),
            Destination::Sftp(alias)
        );
        assert_eq!(
            Destination::Sftp(SftpTarget::new("team/web").unwrap()).title(),
            "team/web"
        );
        let Destination::Sftp(target) = Destination::parse("sftp://u@team%2fweb/srv").unwrap()
        else {
            panic!("not SFTP");
        };
        assert_eq!(target.host, "team/web");
        assert_eq!(target.path.unwrap().as_str(), "/srv");
        // Other protocols name real hosts, where `/` starts the path.
        assert!(FtpTarget::new("team/web", FtpTls::Explicit).is_err());
        assert!(S3Target::new("team/web").is_err());
        assert!(WebDavTarget::new("team/web").is_err());
    }

    #[test]
    fn addresses_round_trip() {
        for address in [
            "local",
            "/srv/data",
            "myalias",
            "sftp://host",
            "sftp://me@host:2222/a b/100%25/x?y#z",
            "sftp://[::1]:2200/",
            "sftp://ünï@hôst/ü",
            "ftp://host",
            "ftp://me@host:2121/a b",
            "ftps://[::1]/",
            "s3://AKIDEXAMPLE@s3.eu-central-1.amazonaws.com/bucket/a b",
            "s3://host:9000/b?region=eu-west-1",
            "s3+http://key@127.0.0.1:9000",
            "team/web",
            "sftp://me@team%2Fweb:2222/srv",
        ] {
            let parsed = Destination::parse(address).unwrap();
            let canonical = parsed.address();
            assert_eq!(
                Destination::parse(&canonical).unwrap(),
                parsed,
                "{address:?} → {canonical:?}"
            );
        }
        assert_eq!(
            Destination::parse("me@host:2222").unwrap().address(),
            "sftp://me@host:2222"
        );
        assert_eq!(
            Destination::parse("sftp://h/a b/100%25").unwrap().address(),
            "sftp://h/a%20b/100%25"
        );
    }

    #[test]
    fn ftp_destinations() {
        let Ok(Destination::Ftp(target)) =
            Destination::parse("FTP://ferge@127.0.0.1:2121/home/ferge/with%20space")
        else {
            panic!("not FTP");
        };
        assert_eq!(target.tls, FtpTls::Explicit);
        assert_eq!(target.user.as_deref(), Some("ferge"));
        assert_eq!(target.port(), 2121);
        assert_eq!(
            target.path.as_ref().map(RemotePath::as_str),
            Some("/home/ferge/with space")
        );
        let Ok(Destination::Ftp(implicit)) = Destination::parse("ftps://example.org") else {
            panic!("not FTP");
        };
        assert_eq!(implicit.tls, FtpTls::Implicit);
        assert_eq!(implicit.port(), 990);
        assert_eq!(implicit.user, None);
        assert_eq!(
            Destination::Ftp(implicit).address(),
            "ftps://example.org",
            "the scheme says which TLS"
        );
    }

    #[test]
    fn webdav_destinations() {
        let Ok(Destination::WebDav(target)) =
            Destination::parse("DAVS://me@cloud.example.org/remote.php/dav/files/me%20too")
        else {
            panic!("not WebDAV");
        };
        assert_eq!(target.host, "cloud.example.org");
        assert_eq!(target.user.as_deref(), Some("me"));
        assert_eq!(target.port(), 443);
        assert!(target.https);
        assert_eq!(
            target.path.as_ref().map(RemotePath::as_str),
            Some("/remote.php/dav/files/me too")
        );
        let address = Destination::WebDav(target.clone()).address();
        assert_eq!(
            address,
            "davs://me@cloud.example.org/remote.php/dav/files/me%20too"
        );
        assert_eq!(
            Destination::parse(&address).unwrap(),
            Destination::WebDav(target)
        );
        let Ok(Destination::WebDav(plain)) = Destination::parse("dav://127.0.0.1:8080/") else {
            panic!("not WebDAV");
        };
        assert!(!plain.https);
        assert_eq!(plain.port(), 8080);
        assert_eq!(plain.path, None, "the root is no start folder");
        assert_eq!(Destination::WebDav(plain).address(), "dav://127.0.0.1:8080");
        assert!(Destination::parse("davs://").is_err());
    }

    #[test]
    fn s3_destinations() {
        let Ok(Destination::S3(target)) =
            Destination::parse("S3://AKID@s3.amazonaws.com/photos/2024%20trip?region=us-west-2")
        else {
            panic!("not S3");
        };
        assert!(target.https);
        assert_eq!(target.access_key.as_deref(), Some("AKID"));
        assert_eq!(target.host, "s3.amazonaws.com");
        assert_eq!(target.port(), 443);
        assert_eq!(target.bucket(), Some("photos"));
        assert_eq!(
            target.path.as_ref().map(RemotePath::as_str),
            Some("/photos/2024 trip")
        );
        assert_eq!(target.region.as_deref(), Some("us-west-2"));
        let Ok(Destination::S3(plain)) = Destination::parse("s3+http://127.0.0.1:9000/") else {
            panic!("not S3");
        };
        assert!(!plain.https);
        assert_eq!(plain.port(), 9000);
        assert_eq!(plain.access_key, None);
        assert_eq!(plain.bucket(), None);
        assert_eq!(plain.path, None, "the bucket list is the default");
        assert_eq!(Destination::S3(plain).address(), "s3+http://127.0.0.1:9000");
    }

    #[test]
    fn host_names_and_addresses_pass() {
        for good in [
            "example.org",
            "box+1",
            "team~a",
            "10.0.0.1",
            "[fe80::1%eth0]",
            "bücher.example",
            "team/web",
        ] {
            assert!(SftpTarget::new(good).is_ok(), "{good:?}");
        }
    }

    #[test]
    fn invalid_destinations() {
        for bad in [
            "",
            "  ",
            "sftp://",
            "sftp://host/%zz",
            "sftp://host/%ff",
            "user@",
            "-oProxyCommand=x",
            "host name",
            "sftp://*,x.evil.example/",
            "sftp://[*,x.evil.example]:2222/",
            "sftp://a,b/",
            "ftp://",
            "ftp://-x/",
            "ftps://a,b/",
            "s3://",
            "s3://host/b?region=",
            "s3://host/b?region=a/b",
            "s3://host/b?acl=public",
            "s3://host/a%3Fb/x",
            "s3://host/a%23b",
            "s3://host/b%20c",
        ] {
            assert!(Destination::parse(bad).is_err(), "{bad:?}");
        }
        for bad in [
            "",
            "a b",
            "u@h",
            "-x",
            "[]",
            "*",
            "a,b",
            "/a",
            "a?",
            "!a",
            "a|b",
            "a\u{202E}b",
        ] {
            assert!(SftpTarget::new(bad).is_err(), "{bad:?}");
        }
    }
}
