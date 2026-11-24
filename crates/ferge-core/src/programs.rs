//! Finding and starting programs of this computer (terminals, editors).

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// How long a program that fails right away (an unknown option, no
/// display) is waited for, so that the failure can be reported.
const EARLY_EXIT: Duration = Duration::from_secs(1);

/// Why a program did not start.
#[derive(Debug, thiserror::Error)]
pub enum StartError {
    #[error("could not start {program}")]
    Launch {
        program: String,
        #[source]
        source: std::io::Error,
    },
    #[error("{program} exited with {status}")]
    Exited {
        program: String,
        status: std::process::ExitStatus,
    },
}

/// Starts `program` with `args` in `dir`, on its own: without ferge's
/// input and output, in a process group of its own (Ctrl-C in the shell that
/// started ferge does not reach it), and reaped once it ends. Returns once
/// it runs, or with its failure if it ends within a second.
pub(crate) async fn start(program: &Path, args: &[OsString], dir: &Path) -> Result<(), StartError> {
    let name = program.to_string_lossy().into_owned();
    let mut command = tokio::process::Command::new(program);
    command
        .args(args)
        .current_dir(dir)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .process_group(0);
    let mut child = command.spawn().map_err(|source| StartError::Launch {
        program: name.clone(),
        source,
    })?;
    match tokio::time::timeout(EARLY_EXIT, child.wait()).await {
        Ok(Ok(status)) if !status.success() => Err(StartError::Exited {
            program: name,
            status,
        }),
        Ok(Ok(_)) => Ok(()),
        Ok(Err(source)) => Err(StartError::Launch {
            program: name,
            source,
        }),
        Err(_) => {
            // Still running, as most programs do until closed; reap it then.
            tokio::spawn(async move {
                let _ = child.wait().await;
            });
            Ok(())
        }
    }
}

/// `name` as an executable file: a path as it is, a bare name on `PATH`.
pub(crate) fn find_program(name: &str, path: Option<&OsStr>) -> Option<PathBuf> {
    if name.contains('/') {
        let program = PathBuf::from(name);
        return is_executable(&program).then_some(program);
    }
    std::env::split_paths(path?)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(name))
        .find(|program| is_executable(program))
}

fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::metadata(path)
        .is_ok_and(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
}

/// The home directory, where programs start that have no folder of their own.
pub(crate) fn home() -> PathBuf {
    dirs::home_dir().unwrap_or_else(|| PathBuf::from("/"))
}
