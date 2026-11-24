//! UI-independent core of ferge.
//!
//! Everything that touches the network or the file system lives here and runs
//! on tokio. The crate knows nothing about windows or widgets: it exposes
//! asynchronous operations, streams of results and the [`Interaction`] trait for
//! questions that need a human.
//!
//! [`Interaction`]: interaction::Interaction

pub mod connect;
pub mod desktop;
pub mod destination;
pub mod document;
pub mod edit;
pub mod entry;
pub mod error;
mod glob;
pub mod interaction;
pub mod library;
pub mod listing;
pub mod ops;
pub mod path;
pub mod programs;
pub mod quick_look;
pub mod remote;
pub mod secrets;
pub mod settings;
pub mod sync;
pub mod terminal;
pub mod tls;
pub mod transfer;

pub use destination::{
    Destination, FtpTarget, FtpTls, Protocol, S3Target, SftpTarget, WebDavTarget,
};
pub use entry::{Entry, EntryKind, Metadata};
pub use error::{CertificateError, ElevationError, Error, HostKeyError, Result};
pub use path::{EntryName, RemotePath};
pub use remote::Remote;
