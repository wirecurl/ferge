//! The fields that describe a server, as Quick Connect and the favorite
//! editor have them: a protocol, the server, port, user and folder, and for
//! S3 the region. The server field also takes whole addresses
//! (`user@host:port`, `sftp://…`, `ftp://…`, `s3://…`, `davs://…`); an
//! address with a scheme picks the protocol itself. For S3 and WebDAV it
//! takes a URL too (`https://…`, `http://…` for plain HTTP).

use ferge_core::{Destination, FtpTarget, FtpTls, RemotePath, S3Target, SftpTarget, WebDavTarget};

/// The protocols to choose from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Protocol {
    Sftp,
    /// FTP with explicit TLS (or none, if the user agrees).
    Ftp,
    /// FTP with implicit TLS.
    Ftps,
    /// S3 and compatible object stores.
    S3,
    /// WebDAV over HTTPS (or plain HTTP, if the user agrees).
    WebDav,
}

impl Protocol {
    pub(crate) const CHOICES: [(Self, &'static str); 5] = [
        (Self::Sftp, "SFTP"),
        (Self::Ftp, "FTP"),
        (Self::Ftps, "FTPS"),
        (Self::S3, "S3"),
        (Self::WebDav, "WebDAV"),
    ];

    /// The protocol of `destination`; `None` for this computer.
    pub(crate) fn of(destination: &Destination) -> Option<Self> {
        match destination {
            Destination::Local { .. } => None,
            Destination::Sftp(_) => Some(Self::Sftp),
            Destination::Ftp(target) => Some(match target.tls {
                FtpTls::Explicit => Self::Ftp,
                FtpTls::Implicit => Self::Ftps,
            }),
            Destination::S3(_) => Some(Self::S3),
            Destination::WebDav(_) => Some(Self::WebDav),
        }
    }

    pub(crate) fn host_label(self) -> &'static str {
        match self {
            Self::S3 => "Endpoint",
            _ => "Server",
        }
    }

    pub(crate) fn host_hint(self) -> &'static str {
        match self {
            Self::Sftp => "example.org, an address or an ssh_config alias",
            Self::Ftp | Self::Ftps => "example.org or an address",
            Self::S3 => "s3.eu-central-1.amazonaws.com or a URL",
            Self::WebDav => "cloud.example.org or a URL",
        }
    }

    pub(crate) fn port_hint(self) -> &'static str {
        match self {
            Self::Sftp => "22",
            Self::Ftp => "21",
            Self::Ftps => "990",
            Self::S3 | Self::WebDav => "443",
        }
    }

    pub(crate) fn user_label(self) -> &'static str {
        match self {
            Self::S3 => "Access key",
            _ => "User",
        }
    }

    pub(crate) fn user_hint(self) -> &'static str {
        match self {
            Self::Sftp => "From ssh_config, or your login name",
            Self::Ftp | Self::Ftps | Self::S3 => "anonymous if empty",
            Self::WebDav => "if the server asks for one",
        }
    }

    /// The secret that goes with the user: a password, a secret key.
    pub(crate) fn secret_label(self) -> &'static str {
        match self {
            Self::S3 => "Secret key",
            _ => "Password",
        }
    }

    pub(crate) fn path_label(self) -> &'static str {
        match self {
            Self::S3 => "Bucket and folder",
            _ => "Initial folder",
        }
    }

    pub(crate) fn path_hint(self) -> &'static str {
        match self {
            Self::S3 => "photos/2024, or empty for all buckets",
            Self::WebDav => "/remote.php/dav/files/you, or /",
            _ => "The login folder",
        }
    }

    /// What the choice means, shown below it.
    pub(crate) fn note(self) -> &'static str {
        match self {
            Self::Sftp => "Files over SSH, with your keys and ssh_config.",
            Self::Ftp => "Encrypted with TLS; ferge asks before going without.",
            Self::Ftps => "FTP over TLS from the start, usually on port 990.",
            Self::S3 => "Amazon S3 and compatible stores: R2, B2, MinIO.",
            Self::WebDav => "Nextcloud, ownCloud and other WebDAV servers.",
        }
    }
}

/// The icon of a server by its protocol, or of this computer; a globe
/// where it is not known.
pub(crate) fn icon(destination: Option<&Destination>) -> gpui_component_assets::IconName {
    use gpui_component_assets::IconName;
    match destination {
        None => IconName::Globe,
        Some(Destination::Local { .. }) => IconName::HardDrive,
        Some(Destination::Sftp(_)) => IconName::SquareTerminal,
        Some(Destination::Ftp(_)) => IconName::Server,
        Some(Destination::S3(_)) => IconName::Database,
        Some(Destination::WebDav(_)) => IconName::Cloud,
    }
}

/// The parts of a server address, whatever the protocol.
struct Parts {
    host: String,
    port: Option<u16>,
    user: Option<String>,
    path: Option<RemotePath>,
    /// S3 only.
    region: Option<String>,
    https: bool,
}

/// What the fields of a server form hold, trimmed.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Fields<'a> {
    pub(crate) server: &'a str,
    pub(crate) port: &'a str,
    pub(crate) user: &'a str,
    pub(crate) path: &'a str,
    /// S3 only.
    pub(crate) region: &'a str,
}

/// The fields that show `destination`: `(server, port, user, path,
/// region)`. Plain HTTP for S3 and WebDAV shows as an `http://` URL.
pub(crate) fn fields(destination: &Destination) -> [String; 5] {
    let port = |port: Option<u16>| port.map(|port| port.to_string()).unwrap_or_default();
    let path =
        |path: &Option<RemotePath>| path.as_ref().map(ToString::to_string).unwrap_or_default();
    match destination {
        Destination::Sftp(target) => [
            target.host.clone(),
            port(target.port),
            target.user.clone().unwrap_or_default(),
            path(&target.path),
            String::new(),
        ],
        Destination::Ftp(target) => [
            target.host.clone(),
            port(target.port),
            target.user.clone().unwrap_or_default(),
            path(&target.path),
            String::new(),
        ],
        Destination::S3(target) => [
            if target.https {
                target.host.clone()
            } else {
                format!("http://{}", target.host)
            },
            port(target.port),
            target.access_key.clone().unwrap_or_default(),
            path(&target.path),
            target.region.clone().unwrap_or_default(),
        ],
        Destination::WebDav(target) => [
            if target.https {
                target.host.clone()
            } else {
                format!("http://{}", target.host)
            },
            port(target.port),
            target.user.clone().unwrap_or_default(),
            path(&target.path),
            String::new(),
        ],
        Destination::Local { path: local } => [
            String::new(),
            String::new(),
            String::new(),
            path(local),
            String::new(),
        ],
    }
}

/// The server the fields describe. The other fields fill in what `server`
/// leaves out and must agree with what it says.
pub(crate) fn destination(protocol: Protocol, fields: Fields<'_>) -> Result<Destination, String> {
    let Fields {
        server,
        port,
        user,
        path,
        region,
    } = fields;
    if server.is_empty() {
        return Err("Enter a server to connect to.".into());
    }
    let invalid = || format!("“{server}” is not a valid server name.");
    let (protocol, mut parts) = parse_server(protocol, server).ok_or_else(invalid)?;
    // A bucket needs no leading slash.
    let path = match protocol {
        Protocol::S3 if !path.is_empty() && !path.starts_with('/') => format!("/{path}"),
        _ => path.to_owned(),
    };
    fill_in(&mut parts, port, user, &path)?;
    if protocol == Protocol::S3 {
        fill_in_region(&mut parts, region)?;
    }
    Ok(match protocol {
        Protocol::Sftp => {
            let mut target = SftpTarget::new(&parts.host).map_err(|_| invalid())?;
            target.port = parts.port;
            target.user = parts.user;
            target.path = parts.path;
            Destination::Sftp(target)
        }
        Protocol::Ftp | Protocol::Ftps => {
            let tls = if protocol == Protocol::Ftp {
                FtpTls::Explicit
            } else {
                FtpTls::Implicit
            };
            let mut target = FtpTarget::new(&parts.host, tls).map_err(|_| invalid())?;
            target.port = parts.port;
            target.user = parts.user;
            target.path = parts.path;
            Destination::Ftp(target)
        }
        Protocol::S3 => {
            let mut target = S3Target::new(&parts.host).map_err(|_| invalid())?;
            target.port = parts.port;
            target.access_key = parts.user;
            target.path = parts.path.filter(|path| !path.is_root());
            target.region = parts.region;
            target.https = parts.https;
            Destination::S3(target)
        }
        Protocol::WebDav => {
            let mut target = WebDavTarget::new(&parts.host).map_err(|_| invalid())?;
            target.port = parts.port;
            target.user = parts.user;
            target.path = parts.path.filter(|path| !path.is_root());
            target.https = parts.https;
            Destination::WebDav(target)
        }
    })
}

impl Parts {
    fn new(
        host: String,
        port: Option<u16>,
        user: Option<String>,
        path: Option<RemotePath>,
    ) -> Self {
        Self {
            host,
            port,
            user,
            path,
            region: None,
            https: true,
        }
    }
}

/// What the server field says, and the protocol: the chosen one, unless
/// an address with a scheme names another. `None` if it is no server.
fn parse_server(protocol: Protocol, server: &str) -> Option<(Protocol, Parts)> {
    // A URL, as S3 services and WebDAV servers give them, or a server
    // without a scheme (`s3.amazonaws.com/bucket`, `cloud.example.org/dav`).
    let schemes = match protocol {
        Protocol::S3 => Some(("s3", "s3+http")),
        Protocol::WebDav => Some(("davs", "dav")),
        _ => None,
    };
    let endpoint = schemes.and_then(|(secure, plain)| {
        strip_scheme(server, "https")
            .map(|rest| format!("{secure}://{rest}"))
            .or_else(|| strip_scheme(server, "http").map(|rest| format!("{plain}://{rest}")))
            .or_else(|| (!server.contains("://")).then(|| format!("{secure}://{server}")))
    });
    Some(
        match Destination::parse(endpoint.as_deref().unwrap_or(server)).ok()? {
            Destination::S3(target) => (
                Protocol::S3,
                Parts {
                    region: target.region,
                    https: target.https,
                    ..Parts::new(target.host, target.port, target.access_key, target.path)
                },
            ),
            Destination::WebDav(target) => (
                Protocol::WebDav,
                Parts {
                    https: target.https,
                    ..Parts::new(target.host, target.port, target.user, target.path)
                },
            ),
            Destination::Ftp(target) => (
                Protocol::of(&Destination::Ftp(target.clone())).unwrap_or(protocol),
                Parts::new(target.host, target.port, target.user, target.path),
            ),
            Destination::Sftp(target) => (
                if server.contains("://") {
                    Protocol::Sftp
                } else {
                    protocol
                },
                Parts::new(target.host, target.port, target.user, target.path),
            ),
            // `Destination::parse` reads `local` and absolute paths as this
            // computer; here they can only be meant as a host name.
            Destination::Local { .. } => (
                protocol,
                Parts::new(SftpTarget::new(server).ok()?.host, None, None, None),
            ),
        },
    )
}

/// Fills in the region field, which must agree with the address.
fn fill_in_region(parts: &mut Parts, region: &str) -> Result<(), String> {
    if region.is_empty() {
        return Ok(());
    }
    if !S3Target::is_region(region) {
        return Err(format!("“{region}” is not a valid region."));
    }
    match &parts.region {
        Some(given) if given != region => Err(format!(
            "The address says region “{given}”, the region field “{region}”."
        )),
        _ => {
            parts.region = Some(region.to_owned());
            Ok(())
        }
    }
}

/// The protocol the scheme of an address in the server field names, if
/// it names one: the form follows it while it is typed, so that its fields
/// and hints fit. URLs (`https://…`) name none; they are S3 or WebDAV only
/// when that is chosen.
pub(crate) fn named_protocol(server: &str) -> Option<Protocol> {
    let (scheme, _) = server.trim().split_once("://")?;
    [
        ("sftp", Protocol::Sftp),
        ("ftp", Protocol::Ftp),
        ("ftps", Protocol::Ftps),
        ("s3", Protocol::S3),
        ("s3+http", Protocol::S3),
        ("davs", Protocol::WebDav),
        ("dav", Protocol::WebDav),
    ]
    .into_iter()
    .find_map(|(name, protocol)| scheme.eq_ignore_ascii_case(name).then_some(protocol))
}

/// What follows `scheme://` in `text`, the scheme in any case.
fn strip_scheme<'a>(text: &'a str, scheme: &str) -> Option<&'a str> {
    let (given, rest) = text.split_once("://")?;
    given.eq_ignore_ascii_case(scheme).then_some(rest)
}

/// Fills in what the server field left out from the other fields, which
/// must agree with what it says.
fn fill_in(parts: &mut Parts, port: &str, user: &str, path: &str) -> Result<(), String> {
    if !port.is_empty() {
        let port = port
            .parse::<u16>()
            .ok()
            .filter(|port| *port != 0)
            .ok_or_else(|| format!("“{port}” is not a valid port."))?;
        match parts.port {
            Some(given) if given != port => {
                return Err(format!(
                    "The server says port {given}, the port field {port}."
                ));
            }
            _ => parts.port = Some(port),
        }
    }
    if !user.is_empty() {
        if user
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || c == '@')
        {
            return Err(format!("“{user}” is not a valid user name."));
        }
        match &parts.user {
            Some(given) if given != user => {
                return Err(format!(
                    "The server says user “{given}”, the user field “{user}”."
                ));
            }
            _ => parts.user = Some(user.to_owned()),
        }
    }
    if !path.is_empty() {
        let path = RemotePath::parse(path)
            .map_err(|_| "The folder must be an absolute path like /srv/www.")?;
        match &parts.path {
            Some(given) if *given != path => {
                return Err(format!(
                    "The address says folder {given}, the folder field {path}."
                ));
            }
            _ => parts.path = Some(path),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    type Shown = (
        Protocol,
        String,
        Option<u16>,
        Option<String>,
        Option<String>,
    );

    fn parts(destination: &Destination) -> Shown {
        let protocol = Protocol::of(destination).unwrap();
        match destination {
            Destination::Sftp(target) => (
                protocol,
                target.host.clone(),
                target.port,
                target.user.clone(),
                target.path.as_ref().map(ToString::to_string),
            ),
            Destination::Ftp(target) => (
                protocol,
                target.host.clone(),
                target.port,
                target.user.clone(),
                target.path.as_ref().map(ToString::to_string),
            ),
            Destination::S3(target) => (
                protocol,
                target.host.clone(),
                target.port,
                target.access_key.clone(),
                target.path.as_ref().map(ToString::to_string),
            ),
            Destination::WebDav(target) => (
                protocol,
                target.host.clone(),
                target.port,
                target.user.clone(),
                target.path.as_ref().map(ToString::to_string),
            ),
            Destination::Local { .. } => unreachable!(),
        }
    }

    fn fields<'a>(server: &'a str, port: &'a str, user: &'a str, path: &'a str) -> Fields<'a> {
        Fields {
            server,
            port,
            user,
            path,
            region: "",
        }
    }

    fn sftp(server: &str, port: &str, user: &str, path: &str) -> Result<Shown, String> {
        destination(Protocol::Sftp, fields(server, port, user, path)).map(|d| parts(&d))
    }

    fn shown(
        protocol: Protocol,
        host: &str,
        port: Option<u16>,
        user: Option<&str>,
        path: Option<&str>,
    ) -> Shown {
        (
            protocol,
            host.to_owned(),
            port,
            user.map(str::to_owned),
            path.map(str::to_owned),
        )
    }

    #[test]
    fn reads_addresses_in_the_server_field() {
        assert_eq!(
            sftp("root@prod.example.org", "", "", ""),
            Ok(shown(
                Protocol::Sftp,
                "prod.example.org",
                None,
                Some("root"),
                None
            ))
        );
        assert_eq!(
            sftp("root@prod.example.org:2222", "", "", ""),
            Ok(shown(
                Protocol::Sftp,
                "prod.example.org",
                Some(2222),
                Some("root"),
                None
            ))
        );
        assert_eq!(
            sftp("sftp://me@[::1]:2200/srv/www", "", "", ""),
            Ok(shown(
                Protocol::Sftp,
                "::1",
                Some(2200),
                Some("me"),
                Some("/srv/www")
            ))
        );
        assert_eq!(
            sftp("::1", "", "", ""),
            Ok(shown(Protocol::Sftp, "::1", None, None, None))
        );
        // A host that happens to be called `local`.
        assert_eq!(
            sftp("local", "22", "", ""),
            Ok(shown(Protocol::Sftp, "local", Some(22), None, None))
        );
    }

    #[test]
    fn the_scheme_of_a_typed_address_names_the_protocol() {
        assert_eq!(
            named_protocol("s3://key@127.0.0.1:2900/b"),
            Some(Protocol::S3)
        );
        assert_eq!(named_protocol("S3+HTTP://minio"), Some(Protocol::S3));
        assert_eq!(named_protocol(" ftps://host"), Some(Protocol::Ftps));
        assert_eq!(named_protocol("ftp://host"), Some(Protocol::Ftp));
        assert_eq!(named_protocol("sftp://host"), Some(Protocol::Sftp));
        assert_eq!(named_protocol("davs://host"), Some(Protocol::WebDav));
        assert_eq!(named_protocol("DAV://host"), Some(Protocol::WebDav));
        assert_eq!(named_protocol("https://s3.example.org"), None);
        assert_eq!(named_protocol("s3"), None, "not yet an address");
        assert_eq!(named_protocol("me@host"), None);
    }

    #[test]
    fn an_address_with_a_scheme_picks_the_protocol() {
        assert_eq!(
            sftp("ftps://me@files.example.org", "", "", ""),
            Ok(shown(
                Protocol::Ftps,
                "files.example.org",
                None,
                Some("me"),
                None
            ))
        );
        assert_eq!(
            destination(Protocol::Ftp, fields("sftp://host", "", "", "")).map(|d| parts(&d)),
            Ok(shown(Protocol::Sftp, "host", None, None, None))
        );
        // Without a scheme, the choice counts.
        assert_eq!(
            destination(Protocol::Ftp, fields("me@host:2121", "", "", "/pub")).map(|d| parts(&d)),
            Ok(shown(
                Protocol::Ftp,
                "host",
                Some(2121),
                Some("me"),
                Some("/pub")
            ))
        );
    }

    #[test]
    fn s3_takes_endpoint_urls_buckets_and_regions() {
        let s3 = |fields: Fields<'_>| match destination(Protocol::S3, fields) {
            Ok(Destination::S3(target)) => Ok(target),
            Ok(other) => panic!("{other:?}"),
            Err(error) => Err(error),
        };
        let target = s3(Fields {
            region: "eu-central-1",
            ..fields(
                "https://s3.eu-central-1.amazonaws.com",
                "",
                "AKID",
                "photos/2024",
            )
        })
        .unwrap();
        assert!(target.https);
        assert_eq!(target.host, "s3.eu-central-1.amazonaws.com");
        assert_eq!(target.access_key.as_deref(), Some("AKID"));
        assert_eq!(target.bucket(), Some("photos"));
        assert_eq!(target.region.as_deref(), Some("eu-central-1"));
        let plain = s3(fields("http://127.0.0.1:9000", "", "", "/")).unwrap();
        assert!(!plain.https);
        assert_eq!((plain.port, plain.path.clone()), (Some(9000), None));
        assert_eq!(
            fields_of(&Destination::S3(plain)),
            ["http://127.0.0.1", "9000", "", "", ""]
        );
        let bare = s3(fields("AKID@s3.amazonaws.com/photos", "", "", "")).unwrap();
        assert_eq!(bare.access_key.as_deref(), Some("AKID"));
        assert_eq!(
            (bare.host.as_str(), bare.bucket()),
            ("s3.amazonaws.com", Some("photos"))
        );
        assert!(s3(fields("s3.amazonaws.com/a", "", "", "/b")).is_err());
        // An address picks S3 whatever was chosen, and the fields agree.
        assert_eq!(
            destination(Protocol::Sftp, fields("s3://k@minio.local/b", "", "", ""))
                .map(|d| parts(&d)),
            Ok(shown(
                Protocol::S3,
                "minio.local",
                None,
                Some("k"),
                Some("/b")
            ))
        );
        assert!(
            s3(Fields {
                region: "eu west",
                ..fields("minio.local", "", "", "")
            })
            .is_err()
        );
        assert!(
            s3(Fields {
                region: "us-east-1",
                ..fields("s3://h/b?region=eu-west-1", "", "", "")
            })
            .is_err()
        );
    }

    #[test]
    fn webdav_takes_urls() {
        let dav = |fields: Fields<'_>| match destination(Protocol::WebDav, fields) {
            Ok(Destination::WebDav(target)) => Ok(target),
            Ok(other) => panic!("{other:?}"),
            Err(error) => Err(error),
        };
        let target = dav(fields(
            "https://cloud.example.org/remote.php/dav/files/me",
            "",
            "me",
            "",
        ))
        .unwrap();
        assert!(target.https);
        assert_eq!(target.host, "cloud.example.org");
        assert_eq!(target.user.as_deref(), Some("me"));
        assert_eq!(
            target.path.as_ref().map(RemotePath::as_str),
            Some("/remote.php/dav/files/me")
        );
        let plain = dav(fields("http://127.0.0.1:8080", "", "", "/")).unwrap();
        assert!(!plain.https);
        assert_eq!((plain.port, plain.path.clone()), (Some(8080), None));
        assert_eq!(
            fields_of(&Destination::WebDav(plain)),
            ["http://127.0.0.1", "8080", "", "", ""]
        );
        let bare = dav(fields("nas.local", "", "", "/share")).unwrap();
        assert!(bare.https);
        assert_eq!(bare.path.as_ref().map(RemotePath::as_str), Some("/share"));
        // An address picks WebDAV whatever was chosen.
        assert_eq!(
            destination(Protocol::Sftp, fields("dav://me@nas.local/x", "", "", ""))
                .map(|d| parts(&d)),
            Ok(shown(
                Protocol::WebDav,
                "nas.local",
                None,
                Some("me"),
                Some("/x")
            ))
        );
    }

    fn fields_of(destination: &Destination) -> [String; 5] {
        super::fields(destination)
    }

    #[test]
    fn fields_fill_in_and_must_agree() {
        assert_eq!(
            sftp("root@host", "2222", "root", "/tmp"),
            Ok(shown(
                Protocol::Sftp,
                "host",
                Some(2222),
                Some("root"),
                Some("/tmp")
            ))
        );
        assert_eq!(
            sftp("host", "", "alice", ""),
            Ok(shown(Protocol::Sftp, "host", None, Some("alice"), None))
        );
        assert!(sftp("root@host", "", "alice", "").is_err());
        assert!(sftp("host:2222", "22", "", "").is_err());
        assert!(sftp("sftp://host/a", "", "", "/b").is_err());
    }

    #[test]
    fn rejects_bad_input() {
        for (server, port, user, path) in [
            ("", "", "", ""),
            ("/tmp", "", "", ""),
            ("@host", "", "", ""),
            ("a b", "", "", ""),
            ("host:0", "", "", ""),
            ("host", "x", "", ""),
            ("host", "", "a@b", ""),
            ("host", "", "", "relative"),
        ] {
            for protocol in [Protocol::Sftp, Protocol::Ftp, Protocol::S3] {
                if protocol == Protocol::S3 && path == "relative" {
                    // A bucket, for S3.
                    continue;
                }
                assert!(
                    destination(protocol, fields(server, port, user, path)).is_err(),
                    "{server:?} {port:?} {user:?} {path:?}"
                );
            }
        }
    }
}
