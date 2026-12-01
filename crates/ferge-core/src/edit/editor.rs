//! Starting the program that edits a file: the one set in the settings
//! (`[edit] editor`), or the desktop's editor for text.
//!
//! The desktop's editor for text, not the program for the file's type: a
//! file from a server could be anything, and opening it "with its program"
//! could run it (a `.desktop` file, a `.command` script on macOS). On Linux
//! that is the default application for `text/plain` from `mimeapps.list`,
//! started as its `.desktop` file says (in a terminal if it asks for one,
//! as vim and nano do); on macOS `open -t`, which asks Launch Services for
//! the same.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

use crate::programs::{self, StartError, find_program};
use crate::terminal::{self, TerminalError, TerminalTarget};

#[cfg(not(target_os = "macos"))]
mod xdg;

/// Why no editor opened.
#[derive(Debug, thiserror::Error)]
pub enum EditorError {
    #[error("no editor for text found; set one under [edit] editor in the settings")]
    NoEditor,
    #[error("the editor {0:?} from the settings is not installed")]
    NotInstalled(String),
    #[error(transparent)]
    Start(#[from] StartError),
    #[error(transparent)]
    Terminal(#[from] TerminalError),
}

/// Opens `file` in `configured` (a command, the file is added to it) or in
/// the desktop's editor for text.
pub async fn open(file: PathBuf, configured: Option<String>) -> Result<(), EditorError> {
    let path = std::env::var_os("PATH");
    // Looking for programs reads the disk: not on the runtime's threads.
    let (chosen, lookup) = (file.clone(), path.clone());
    let launch = tokio::task::spawn_blocking(move || {
        choose(configured.as_deref(), &chosen, lookup.as_deref())
    })
    .await
    .map_err(|error| StartError::Launch {
        program: "editor".to_owned(),
        source: std::io::Error::other(error),
    })??;
    tracing::info!(command = ?launch.command, terminal = launch.terminal, "opening an editor");
    if launch.terminal {
        terminal::open(TerminalTarget::Program(launch.command)).await?;
        return Ok(());
    }
    let (program, args) = launch.command.split_first().ok_or(EditorError::NoEditor)?;
    let program = find_program(&program.to_string_lossy(), path.as_deref())
        .unwrap_or_else(|| PathBuf::from(program));
    let dir = file.parent().map_or_else(programs::home, Path::to_path_buf);
    programs::start(&program, args, &dir).await?;
    Ok(())
}

/// The editor from the settings, else the desktop's.
fn choose(
    configured: Option<&str>,
    file: &Path,
    path: Option<&OsStr>,
) -> Result<Launch, EditorError> {
    match configured.map(str::trim).filter(|text| !text.is_empty()) {
        Some(command) => from_settings(command, file, path),
        None => desktop_editor(file),
    }
}

/// A command line to start, and whether it needs a terminal.
#[derive(Debug, PartialEq, Eq)]
struct Launch {
    command: Vec<OsString>,
    terminal: bool,
}

/// The editor from the settings: words of a command line, the file added.
/// On macOS a name that is no program is an application (`"BBEdit"`,
/// `"Visual Studio Code"`), opened with `open -a`.
fn from_settings(command: &str, file: &Path, path: Option<&OsStr>) -> Result<Launch, EditorError> {
    let words: Vec<&str> = command.split_whitespace().collect();
    let found = words
        .first()
        .and_then(|program| find_program(program, path));
    let mut command: Vec<OsString> = match found {
        Some(program) => std::iter::once(program.into_os_string())
            .chain(words[1..].iter().map(OsString::from))
            .collect(),
        None if cfg!(target_os = "macos") => {
            vec!["/usr/bin/open".into(), "-a".into(), command.into()]
        }
        None => return Err(EditorError::NotInstalled(command.to_owned())),
    };
    command.push(file.into());
    Ok(Launch {
        command,
        terminal: false,
    })
}

#[cfg(target_os = "macos")]
#[expect(
    clippy::unnecessary_wraps,
    reason = "the same signature as elsewhere, where there may be no editor"
)]
fn desktop_editor(file: &Path) -> Result<Launch, EditorError> {
    Ok(Launch {
        command: vec!["/usr/bin/open".into(), "-t".into(), file.into()],
        terminal: false,
    })
}

#[cfg(not(target_os = "macos"))]
fn desktop_editor(file: &Path) -> Result<Launch, EditorError> {
    let dirs = xdg::XdgDirs::from_env();
    let path = std::env::var_os("PATH");
    let entry =
        xdg::default_entry(&dirs, "text/plain", path.as_deref()).ok_or(EditorError::NoEditor)?;
    let command = xdg::exec_command(&entry.exec, file).ok_or(EditorError::NoEditor)?;
    Ok(Launch {
        command,
        terminal: entry.terminal,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(command: &[OsString]) -> Vec<&str> {
        command
            .iter()
            .map(|arg| arg.to_str().expect("utf-8"))
            .collect()
    }

    fn executable(path: &Path) {
        std::fs::write(path, "#!/bin/sh\n").expect("program");
        std::fs::set_permissions(path, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .expect("mode");
    }

    #[test]
    fn the_editor_from_the_settings_gets_the_file() {
        let bin = tempfile::tempdir().expect("tempdir");
        executable(&bin.path().join("zed"));
        let launch = from_settings(
            "zed --wait",
            Path::new("/tmp/x.conf"),
            Some(bin.path().as_os_str()),
        )
        .expect("launch");
        assert_eq!(strings(&launch.command[1..]), ["--wait", "/tmp/x.conf"]);
        assert_eq!(launch.command[0], bin.path().join("zed").into_os_string());
        if !cfg!(target_os = "macos") {
            assert!(matches!(
                from_settings("nothing", Path::new("/x"), Some(bin.path().as_os_str())),
                Err(EditorError::NotInstalled(_))
            ));
        }
    }
}
