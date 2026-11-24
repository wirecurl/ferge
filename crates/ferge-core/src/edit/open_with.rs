//! Opening a file with a program the user picks in the system's own chooser.
//!
//! Unlike opening a file "with its program", nothing runs that the user did
//! not choose, so the chooser may offer whatever the system knows for the
//! file's type. On Linux the chooser is the desktop portal's (`OpenURI` with
//! `ask`), which lists the programs for the type and can remember the
//! choice; the portal hands the program the file, also into a sandbox
//! (Flatpak), with write access. On macOS it is the `choose application`
//! dialog of `AppleScript`, and the file opens with `open -a`.

use std::path::{Path, PathBuf};

/// Why the file did not open.
#[derive(Debug, thiserror::Error)]
pub enum OpenWithError {
    #[error("this desktop offers no choice of programs (no xdg-desktop-portal): {0}")]
    NoChooser(String),
    #[error("could not open {path}: {source}")]
    File {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("the program could not open the file: {0}")]
    Failed(String),
}

/// Lets the user choose a program for `file` and opens it there. Returns
/// once the question is on screen (Linux) or answered (macOS); choosing
/// nothing is no error.
pub async fn open_with(file: PathBuf) -> Result<(), OpenWithError> {
    tracing::info!(file = %file.display(), "opening a file with a program to choose");
    choose(&file).await
}

#[cfg(not(target_os = "macos"))]
async fn choose(file: &Path) -> Result<(), OpenWithError> {
    use std::collections::HashMap;
    use zbus::zvariant::{OwnedFd, Value};

    let opened = tokio::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(file)
        .await
        .map_err(|source| OpenWithError::File {
            path: file.to_path_buf(),
            source,
        })?
        .into_std()
        .await;
    let descriptor = OwnedFd::from(std::os::fd::OwnedFd::from(opened));
    let mut options: HashMap<&str, Value<'_>> = HashMap::new();
    options.insert("ask", Value::from(true));
    options.insert("writable", Value::from(true));
    let chooser = |error: zbus::Error| OpenWithError::NoChooser(error.to_string());
    let connection = zbus::Connection::session().await.map_err(chooser)?;
    let proxy = zbus::Proxy::new(
        &connection,
        "org.freedesktop.portal.Desktop",
        "/org/freedesktop/portal/desktop",
        "org.freedesktop.portal.OpenURI",
    )
    .await
    .map_err(chooser)?;
    // The answer is a request whose outcome (a program chosen, or none)
    // ferge has nothing to do with.
    let _request: zbus::zvariant::OwnedObjectPath = proxy
        .call("OpenFile", &("", descriptor, options))
        .await
        .map_err(|error| match error {
            zbus::Error::MethodError(..) => OpenWithError::Failed(error.to_string()),
            other => chooser(other),
        })?;
    Ok(())
}

#[cfg(target_os = "macos")]
async fn choose(file: &Path) -> Result<(), OpenWithError> {
    let failed = |error: std::io::Error| OpenWithError::Failed(error.to_string());
    let chosen = tokio::process::Command::new("/usr/bin/osascript")
        .arg("-e")
        .arg("POSIX path of (path to (choose application with prompt \"Open with\"))")
        .output()
        .await
        .map_err(failed)?;
    if !chosen.status.success() {
        // Cancelled (error -128), or no choice possible.
        let message = String::from_utf8_lossy(&chosen.stderr);
        return if message.contains("-128") {
            Ok(())
        } else {
            Err(OpenWithError::NoChooser(message.trim().to_owned()))
        };
    }
    let application = String::from_utf8_lossy(&chosen.stdout).trim().to_owned();
    let opened = tokio::process::Command::new("/usr/bin/open")
        .arg("-a")
        .arg(&application)
        .arg(file)
        .output()
        .await
        .map_err(failed)?;
    if opened.status.success() {
        Ok(())
    } else {
        Err(OpenWithError::Failed(
            String::from_utf8_lossy(&opened.stderr).trim().to_owned(),
        ))
    }
}
