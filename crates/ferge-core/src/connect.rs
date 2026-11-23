//! Connecting to a [`Destination`], whatever protocol it speaks: one place
//! for the tabs, for transfers that resume after a restart, and for
//! transfers that go on after a lost connection.

use std::path::PathBuf;
use std::sync::Arc;

use secrecy::SecretString;

use crate::destination::Destination;
use crate::error::{Error, Result};
use crate::interaction::{Account, Interaction};
use crate::remote::Remote;
use crate::remote::ftp::{FtpOptions, FtpRemote};
use crate::remote::local::LocalRemote;
use crate::remote::s3::{S3Options, S3Remote};
use crate::remote::sftp::{SftpRemote, SshConfigSource};
use crate::remote::webdav::{WebDavOptions, WebDavRemote};

/// What a connection needs besides its destination.
#[derive(Clone, Debug, Default)]
pub struct ConnectOptions {
    /// The `ssh_config` to read instead of `~/.ssh/config`.
    pub ssh_config: Option<PathBuf>,
    /// A private key to try before the configured ones.
    pub identity_file: Option<PathBuf>,
    /// A password (for S3 the secret key) to use without asking (Quick
    /// Connect).
    pub password: Option<SecretString>,
}

/// An established connection.
#[derive(Clone, Debug)]
pub struct Connection {
    pub remote: Arc<dyn Remote>,
    /// The account logged in, where passwords are saved for it.
    pub account: Option<Account>,
    /// The SSH session behind `remote`, which can open a second one as root.
    pub sftp: Option<SftpRemote>,
}

/// Connects to `destination`. Questions (host keys, passwords) go to
/// `interaction`.
pub async fn connect(
    destination: &Destination,
    options: &ConnectOptions,
    interaction: Arc<dyn Interaction>,
) -> Result<Connection> {
    match destination {
        Destination::Local { .. } => Ok(Connection {
            remote: Arc::new(LocalRemote::new()),
            account: None,
            sftp: None,
        }),
        Destination::Sftp(target) => {
            let mut sftp_options = target.options();
            if let Some(file) = &options.ssh_config {
                sftp_options.ssh_config = SshConfigSource::File(file.clone());
            }
            sftp_options
                .identity_files
                .extend(options.identity_file.clone());
            sftp_options.password.clone_from(&options.password);
            let sftp = SftpRemote::connect(sftp_options, interaction).await?;
            Ok(Connection {
                remote: Arc::new(sftp.clone()),
                account: Some(sftp.account().clone()),
                sftp: Some(sftp),
            })
        }
        Destination::Ftp(target) => {
            let mut ftp_options = FtpOptions::new(target);
            ftp_options.password.clone_from(&options.password);
            let ftp = FtpRemote::connect(ftp_options, interaction).await?;
            Ok(Connection {
                account: Some(ftp.account()),
                remote: Arc::new(ftp),
                sftp: None,
            })
        }
        Destination::S3(target) => {
            let mut s3_options = S3Options::new(target);
            s3_options.secret_key.clone_from(&options.password);
            let s3 = S3Remote::connect(s3_options, interaction).await?;
            Ok(Connection {
                account: s3.account(),
                remote: Arc::new(s3),
                sftp: None,
            })
        }
        Destination::WebDav(target) => {
            let mut dav_options = WebDavOptions::new(target);
            dav_options.password.clone_from(&options.password);
            let dav = WebDavRemote::connect(dav_options, interaction).await?;
            Ok(Connection {
                account: dav.account(),
                remote: Arc::new(dav),
                sftp: None,
            })
        }
    }
}

/// Where a connection attempt stopped, as far as its error tells: what the
/// user has to look at differs for each.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stage {
    /// The server's name was not found (DNS).
    Lookup,
    /// The server is there, but nothing answers on the port.
    Refused,
    /// The server cannot be reached from this network.
    Unreachable,
    /// The server did not answer in time.
    NoAnswer,
    /// The encrypted connection (TLS) could not be set up.
    Tls,
    /// The server did not take the login.
    Login,
    /// Logged in, but the start folder may not be opened.
    Access,
    /// Logged in, but the start folder is not there.
    Missing,
}

/// The stage `error` of a connection attempt stopped at; `None` where it
/// does not tell (the error then speaks for itself).
pub fn stage(error: &Error) -> Option<Stage> {
    match error {
        Error::Connect { source, .. } => Some(transport_stage(source)),
        Error::Timeout(_) => Some(Stage::NoAnswer),
        Error::Certificate(_) => Some(Stage::Tls),
        Error::AuthenticationFailed { .. } => Some(Stage::Login),
        Error::PermissionDenied { .. } => Some(Stage::Access),
        Error::NotFound { .. } => Some(Stage::Missing),
        Error::Protocol { source, .. } if causes(source.as_ref()).any(is_tls) => Some(Stage::Tls),
        _ => None,
    }
}

/// A sentence for a connection attempt that failed with `error`: where it
/// stopped and what to check.
pub fn explain(error: &Error) -> String {
    let deepest = |source: &(dyn std::error::Error + 'static)| {
        causes(source)
            .last()
            .map(ToString::to_string)
            .unwrap_or_default()
    };
    match (stage(error), error) {
        (Some(stage), Error::Connect { target, source }) => {
            let target = target
                .strip_prefix("https://")
                .or_else(|| target.strip_prefix("http://"))
                .unwrap_or(target);
            match stage {
                Stage::Lookup => format!(
                    "The server name in {target} was not found. Check the name, and that this \
                     computer is online."
                ),
                Stage::Refused => format!(
                    "{target} refused the connection: nothing answers on that port. Check the \
                     port, and that the server is running."
                ),
                Stage::Unreachable => format!(
                    "{target} cannot be reached from this network. Check the address, the \
                     network or VPN."
                ),
                Stage::NoAnswer => format!(
                    "{target} did not answer. The server may be down, or a firewall in the way."
                ),
                Stage::Tls => format!(
                    "The encrypted connection to {target} could not be set up: {}.",
                    deepest(source)
                ),
                _ => format!("Could not connect to {target}: {}.", deepest(source)),
            }
        }
        (Some(Stage::NoAnswer), _) => {
            "The server did not answer in time. It may be down, or a firewall in the way.".into()
        }
        (Some(Stage::Login), Error::AuthenticationFailed { user, host }) => format!(
            "{host} did not accept the login of {user}. Check the user name and the password."
        ),
        (Some(Stage::Access), Error::PermissionDenied { path }) => {
            format!("Logged in, but {path} may not be opened.")
        }
        (Some(Stage::Missing), Error::NotFound { path }) => {
            format!("Logged in, but {path} does not exist on the server.")
        }
        (Some(Stage::Tls), Error::Protocol { context, source }) => format!(
            "The encrypted connection could not be set up ({context}): {}.",
            deepest(source.as_ref())
        ),
        _ => {
            let mut text = error.to_string();
            if let Some(first) = text.get_mut(..1) {
                first.make_ascii_uppercase();
            }
            text
        }
    }
}

/// The stage a failure to reach the server stopped at.
fn transport_stage(source: &std::io::Error) -> Stage {
    let causes: Vec<_> = causes(source).collect();
    if causes.iter().any(|cause| is_lookup(*cause)) {
        return Stage::Lookup;
    }
    if causes.iter().any(|cause| is_tls(*cause)) {
        return Stage::Tls;
    }
    let kinds = causes.iter().filter_map(|cause| {
        cause
            .downcast_ref::<std::io::Error>()
            .map(std::io::Error::kind)
    });
    for kind in kinds {
        match kind {
            std::io::ErrorKind::ConnectionRefused => return Stage::Refused,
            std::io::ErrorKind::HostUnreachable | std::io::ErrorKind::NetworkUnreachable => {
                return Stage::Unreachable;
            }
            std::io::ErrorKind::TimedOut => return Stage::NoAnswer,
            _ => {}
        }
    }
    let text = causes
        .iter()
        .map(|cause| cause.to_string().to_lowercase())
        .collect::<Vec<_>>()
        .join(": ");
    if text.contains("timed out") {
        Stage::NoAnswer
    } else if text.contains("refused") {
        Stage::Refused
    } else if text.contains("unreachable") {
        Stage::Unreachable
    } else {
        Stage::NoAnswer
    }
}

/// `error` and the errors that caused it, outermost first, also those an
/// [`std::io::Error`] wraps.
fn causes<'a>(
    error: &'a (dyn std::error::Error + 'static),
) -> impl Iterator<Item = &'a (dyn std::error::Error + 'static)> {
    let mut next = Some(error);
    std::iter::from_fn(move || {
        let current = next?;
        next = match current.downcast_ref::<std::io::Error>() {
            // `source` of an io::Error skips the error it wraps.
            Some(io) => io
                .get_ref()
                .map(|inner| inner as &(dyn std::error::Error + 'static))
                .or_else(|| current.source()),
            None => current.source(),
        };
        Some(current)
    })
    .take(16)
}

/// Whether `cause` is a failed name lookup, as the system words it.
fn is_lookup(cause: &(dyn std::error::Error + 'static)) -> bool {
    let text = cause.to_string().to_lowercase();
    [
        "failed to lookup address",
        "dns error",
        "name or service not known",
        "nodename nor servname",
    ]
    .iter()
    .any(|sign| text.contains(sign))
}

/// Whether `cause` comes from TLS.
fn is_tls(cause: &(dyn std::error::Error + 'static)) -> bool {
    cause.downcast_ref::<rustls::Error>().is_some()
        || cause
            .to_string()
            .to_lowercase()
            .contains("invalid peer certificate")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::destination::Destination;
    use crate::interaction::NonInteractive;

    fn connect_error(source: std::io::Error) -> Error {
        Error::Connect {
            target: "example.org:22".into(),
            source,
        }
    }

    #[test]
    fn transport_failures_are_told_apart() {
        use std::io::{Error as Io, ErrorKind};
        let wrapped = |inner: Io| Io::other(Box::new(inner) as crate::error::BoxError);
        for (source, expected) in [
            (Io::from(ErrorKind::ConnectionRefused), Stage::Refused),
            (
                wrapped(Io::from(ErrorKind::ConnectionRefused)),
                Stage::Refused,
            ),
            (Io::from(ErrorKind::HostUnreachable), Stage::Unreachable),
            (Io::new(ErrorKind::TimedOut, "no answer"), Stage::NoAnswer),
            (
                Io::other("failed to lookup address information: Name or service not known"),
                Stage::Lookup,
            ),
            (
                wrapped(Io::other(rustls::Error::General("bad".into()))),
                Stage::Tls,
            ),
        ] {
            assert_eq!(stage(&connect_error(source)), Some(expected));
        }
        let auth = Error::AuthenticationFailed {
            user: "me".into(),
            host: "h".into(),
        };
        assert_eq!(stage(&auth), Some(Stage::Login));
        assert!(explain(&auth).contains("did not accept the login of me"));
        assert_eq!(
            explain(&Error::Unsupported("x")),
            "Not supported: x",
            "the rest speaks for itself"
        );
    }

    /// Connects to `address` without asking anything.
    async fn try_connect(address: &str) -> Error {
        let config = tempfile::NamedTempFile::new().unwrap();
        let options = ConnectOptions {
            ssh_config: Some(config.path().to_owned()),
            ..ConnectOptions::default()
        };
        let destination = Destination::parse(address).unwrap();
        connect(&destination, &options, Arc::new(NonInteractive))
            .await
            .err()
            .unwrap()
    }

    #[tokio::test]
    async fn every_protocol_tells_a_missing_name_and_a_closed_port() {
        // Port 1 is closed on this computer; `.invalid` never resolves.
        for (closed, missing) in [
            ("sftp://127.0.0.1:1", "sftp://nowhere.invalid"),
            ("ftp://127.0.0.1:1", "ftp://nowhere.invalid"),
            ("s3://127.0.0.1:1", "s3://nowhere.invalid"),
            ("davs://127.0.0.1:1", "davs://nowhere.invalid"),
        ] {
            let error = try_connect(closed).await;
            assert_eq!(stage(&error), Some(Stage::Refused), "{closed}: {error:?}");
            assert!(
                explain(&error).contains("127.0.0.1:1 refused"),
                "{}",
                explain(&error)
            );
            let error = try_connect(missing).await;
            assert_eq!(stage(&error), Some(Stage::Lookup), "{missing}: {error:?}");
            assert!(
                explain(&error).contains("nowhere.invalid"),
                "{}",
                explain(&error)
            );
        }
    }
}
