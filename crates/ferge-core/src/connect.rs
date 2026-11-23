//! Connecting to a [`Destination`], whatever protocol it speaks: one place
//! for the tabs, for transfers that resume after a restart, and for
//! transfers that go on after a lost connection.

use std::path::PathBuf;
use std::sync::Arc;

use secrecy::SecretString;

use crate::destination::Destination;
use crate::error::Result;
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
