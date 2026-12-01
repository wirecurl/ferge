//! Opening a terminal at a folder, on this computer or on an SSH server.
//!
//! ferge has no terminal of its own. It starts the one the desktop uses: on
//! Linux the program in `$TERMINAL`, `xdg-terminal-exec`, or the first of the
//! common terminals that is installed; on macOS whatever opens `.command`
//! files (Terminal unless the user chose another). A folder on a server opens
//! through the system's `ssh` with the same host, port, user, key and
//! `ssh_config` as the pane, so host aliases, jump hosts and the agent work as
//! they do in a shell. Passwords are not passed on: `ssh` asks for them itself.

use std::ffi::{OsStr, OsString};
#[cfg(any(not(target_os = "macos"), test))]
use std::path::Path;
use std::path::PathBuf;

use crate::path::RemotePath;
use crate::programs::{self, StartError, find_program};
use crate::remote::shell;

/// Where the terminal starts.
#[derive(Clone, Debug)]
pub enum TerminalTarget {
    /// A folder on this computer.
    Local(PathBuf),
    /// A folder on an SSH server, reached with the system's `ssh`.
    Ssh(SshLogin),
    /// A program that needs a terminal (an editor such as vim) with its
    /// arguments, started in the home folder.
    Program(Vec<OsString>),
}

/// An SSH login as a pane made it, and the folder to start in.
#[derive(Clone, Debug)]
pub struct SshLogin {
    /// Host name, address or `ssh_config` alias.
    pub host: String,
    pub port: Option<u16>,
    pub user: Option<String>,
    /// A key the pane tried before the configured ones.
    pub identity_file: Option<PathBuf>,
    /// `-F` for ssh; `None` means `~/.ssh/config`.
    pub ssh_config: Option<PathBuf>,
    pub path: RemotePath,
}

/// Why no terminal opened.
#[derive(Debug, thiserror::Error)]
pub enum TerminalError {
    #[error("no terminal found; set $TERMINAL or install xdg-terminal-exec")]
    NoTerminal,
    #[error("ssh is not installed")]
    NoSsh,
    #[error(transparent)]
    Start(#[from] StartError),
}

/// Opens a terminal at `target`. Returns once the terminal runs, or failed.
pub async fn open(target: TerminalTarget) -> Result<(), TerminalError> {
    let launch = tokio::task::spawn_blocking(move || prepare(&target))
        .await
        .map_err(|error| {
            TerminalError::Start(StartError::Launch {
                program: "terminal".to_owned(),
                source: std::io::Error::other(error),
            })
        })??;
    tracing::info!(program = ?launch.program, args = ?launch.args, "opening a terminal");
    programs::start(&launch.program, &launch.args, &launch.dir).await?;
    Ok(())
}

/// A program to start, with its arguments and working directory.
#[derive(Debug)]
struct Launch {
    program: PathBuf,
    args: Vec<OsString>,
    dir: PathBuf,
}

/// The arguments for `ssh` that reach the pane's server and open a shell in
/// `login.path` there.
pub fn ssh_arguments(login: &SshLogin) -> Vec<OsString> {
    let mut args: Vec<OsString> = Vec::new();
    if let Some(config) = &login.ssh_config {
        args.push("-F".into());
        args.push(config.into());
    }
    if let Some(port) = login.port {
        args.push("-p".into());
        args.push(port.to_string().into());
    }
    if let Some(user) = &login.user {
        args.push("-l".into());
        args.push(user.into());
    }
    if let Some(key) = &login.identity_file {
        args.push("-i".into());
        args.push(key.into());
    }
    // A terminal for the shell, even though a command follows.
    args.push("-t".into());
    args.push("--".into());
    // ssh takes IPv6 addresses without the brackets of an address.
    let host = login
        .host
        .strip_prefix('[')
        .and_then(|host| host.strip_suffix(']'))
        .unwrap_or(&login.host);
    args.push(host.into());
    args.push(remote_command(&login.path).into());
    args
}

/// What the server's login shell runs: `sh`, which changes to `path` and
/// replaces itself with the user's shell as a login shell.
///
/// The login shell may be anything (bash, fish, csh), and each treats quotes
/// and backslashes in its own way. It sees one single-quoted word without
/// single quotes, `!` or `\\` inside: the path is in octal escapes, which
/// `printf %b` in `sh` turns back into the name.
fn remote_command(path: &RemotePath) -> String {
    let escaped = shell::octal_escape(path.as_str());
    format!(
        "sh -c 'd=$(printf \"%bx\" \"{escaped}\"); d=${{d%x}}; \
         cd \"$d\" || echo \"ferge: could not open $d\" >&2; \
         exec \"${{SHELL:-/bin/sh}}\" -l'"
    )
}

#[cfg(target_os = "macos")]
fn prepare(target: &TerminalTarget) -> Result<Launch, TerminalError> {
    use std::io::Write as _;
    use std::os::unix::fs::OpenOptionsExt as _;

    // A `.command` file opens in the terminal the user chose for them; it
    // removes itself first.
    let mut script = String::from("#!/bin/sh\nrm -f -- \"$0\"\n");
    match target {
        TerminalTarget::Local(dir) => {
            script.push_str("cd ");
            script.push_str(&shell::quote(&dir.to_string_lossy()));
            script.push_str(" || exit 1\nexec \"${SHELL:-/bin/zsh}\" -l\n");
        }
        TerminalTarget::Ssh(_) | TerminalTarget::Program(_) => {
            let command = command(target, std::env::var_os("PATH").as_deref())?;
            script.push_str("exec");
            for arg in command.unwrap_or_default() {
                script.push(' ');
                script.push_str(&shell::quote(&arg.to_string_lossy()));
            }
            script.push('\n');
        }
    }
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |time| time.subsec_nanos());
    let file = std::env::temp_dir().join(format!(
        "ferge-terminal-{}-{nanos}.command",
        std::process::id()
    ));
    let failed = |source| {
        TerminalError::Start(StartError::Launch {
            program: "Terminal".to_owned(),
            source,
        })
    };
    let mut handle = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o700)
        .open(&file)
        .map_err(failed)?;
    handle.write_all(script.as_bytes()).map_err(failed)?;
    Ok(Launch {
        program: PathBuf::from("/usr/bin/open"),
        args: vec![file.into()],
        dir: programs::home(),
    })
}

/// What runs in the terminal: nothing but the user's shell for a folder on
/// this computer, `ssh` for a server, or the program.
fn command(
    target: &TerminalTarget,
    path: Option<&OsStr>,
) -> Result<Option<Vec<OsString>>, TerminalError> {
    match target {
        TerminalTarget::Local(_) => Ok(None),
        TerminalTarget::Ssh(login) => {
            let ssh = find_program("ssh", path).ok_or(TerminalError::NoSsh)?;
            let mut command = vec![ssh.into_os_string()];
            command.extend(ssh_arguments(login));
            Ok(Some(command))
        }
        TerminalTarget::Program(command) => Ok(Some(command.clone())),
    }
}

#[cfg(not(target_os = "macos"))]
fn prepare(target: &TerminalTarget) -> Result<Launch, TerminalError> {
    let path = std::env::var_os("PATH");
    let terminal = find_terminal(
        std::env::var("TERMINAL").ok().as_deref(),
        std::env::var("XDG_CURRENT_DESKTOP").ok().as_deref(),
        path.as_deref(),
    )
    .ok_or(TerminalError::NoTerminal)?;
    let command = command(target, path.as_deref())?;
    let local = match target {
        TerminalTarget::Local(dir) => Some(dir.clone()),
        TerminalTarget::Ssh(_) | TerminalTarget::Program(_) => None,
    };
    let mut args = terminal.args;
    args.extend(arguments(
        Style::of(&terminal.program),
        local.as_deref(),
        command.as_deref(),
    ));
    let dir = local.unwrap_or_else(programs::home);
    Ok(Launch {
        program: terminal.program,
        args,
        dir,
    })
}

/// A terminal program found on this computer, with arguments it always gets
/// (from `$TERMINAL`).
#[cfg(any(not(target_os = "macos"), test))]
#[derive(Debug, PartialEq, Eq)]
struct Terminal {
    program: PathBuf,
    args: Vec<OsString>,
}

/// Terminals tried when neither `$TERMINAL` nor `xdg-terminal-exec` is
/// there, in this order after the desktop's own.
#[cfg(any(not(target_os = "macos"), test))]
const KNOWN_TERMINALS: &[&str] = &[
    "ghostty",
    "kitty",
    "foot",
    "alacritty",
    "wezterm",
    "konsole",
    "gnome-terminal",
    "xfce4-terminal",
    "xterm",
];

/// The terminal to use: `$TERMINAL` (a program, possibly with arguments),
/// then `xdg-terminal-exec`, then the desktop's terminal, then the first
/// known one installed.
#[cfg(any(not(target_os = "macos"), test))]
fn find_terminal(
    terminal: Option<&str>,
    desktop: Option<&str>,
    path: Option<&OsStr>,
) -> Option<Terminal> {
    if let Some(terminal) = terminal {
        let mut words = terminal.split_whitespace();
        if let Some(program) = words.next().and_then(|name| find_program(name, path)) {
            return Some(Terminal {
                program,
                args: words.map(OsString::from).collect(),
            });
        }
    }
    let desktop = desktop.unwrap_or_default().to_ascii_uppercase();
    let preferred = [
        ("KDE", "konsole"),
        ("GNOME", "gnome-terminal"),
        ("XFCE", "xfce4-terminal"),
    ]
    .into_iter()
    .filter(|(name, _)| desktop.split(':').any(|part| part == *name))
    .map(|(_, program)| program);
    std::iter::once("xdg-terminal-exec")
        .chain(preferred)
        .chain(KNOWN_TERMINALS.iter().copied())
        .find_map(|name| find_program(name, path))
        .map(|program| Terminal {
            program,
            args: Vec::new(),
        })
}

/// How a terminal takes a working directory and a command.
#[cfg(any(not(target_os = "macos"), test))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Style {
    /// `xdg-terminal-exec command…`; the directory is inherited.
    XdgTerminalExec,
    /// `--working-directory=dir -e command…`
    Ghostty,
    /// `--directory dir command…`
    Kitty,
    /// `--working-directory=dir command…` (also `footclient`)
    Foot,
    /// `--working-directory dir -e command…`
    Alacritty,
    /// `start --cwd dir -- command…`
    WezTerm,
    /// `--workdir dir -e command…`
    Konsole,
    /// `--working-directory=dir -- command…`
    Gnome,
    /// `--working-directory=dir -x command…`
    Xfce,
    /// `-e command…`, as xterm and most others; the directory is inherited.
    Generic,
}

#[cfg(any(not(target_os = "macos"), test))]
impl Style {
    fn of(program: &Path) -> Self {
        match program
            .file_name()
            .and_then(OsStr::to_str)
            .unwrap_or_default()
        {
            "xdg-terminal-exec" => Self::XdgTerminalExec,
            "ghostty" => Self::Ghostty,
            "kitty" => Self::Kitty,
            "foot" | "footclient" => Self::Foot,
            "alacritty" => Self::Alacritty,
            "wezterm" => Self::WezTerm,
            "konsole" => Self::Konsole,
            "gnome-terminal" => Self::Gnome,
            "xfce4-terminal" => Self::Xfce,
            _ => Self::Generic,
        }
    }
}

/// The arguments that make a terminal of `style` start in `dir` (where it
/// takes one) and run `command` (or the user's shell).
#[cfg(any(not(target_os = "macos"), test))]
fn arguments(style: Style, dir: Option<&Path>, command: Option<&[OsString]>) -> Vec<OsString> {
    let mut args: Vec<OsString> = Vec::new();
    let joined = |flag: &str, dir: &Path| {
        let mut arg = OsString::from(flag);
        arg.push(dir);
        arg
    };
    if style == Style::WezTerm {
        args.push("start".into());
    }
    if let Some(dir) = dir {
        match style {
            Style::Ghostty | Style::Foot | Style::Gnome | Style::Xfce => {
                args.push(joined("--working-directory=", dir));
            }
            Style::Kitty => args.extend(["--directory".into(), dir.into()]),
            Style::Alacritty => args.extend(["--working-directory".into(), dir.into()]),
            Style::WezTerm => args.extend(["--cwd".into(), dir.into()]),
            Style::Konsole => args.extend(["--workdir".into(), dir.into()]),
            Style::XdgTerminalExec | Style::Generic => {}
        }
    }
    if let Some(command) = command {
        match style {
            Style::Ghostty | Style::Alacritty | Style::Konsole | Style::Generic => {
                args.push("-e".into());
            }
            Style::WezTerm | Style::Gnome => args.push("--".into()),
            Style::Xfce => args.push("-x".into()),
            Style::XdgTerminalExec | Style::Kitty | Style::Foot => {}
        }
        args.extend(command.iter().cloned());
    }
    args
}

#[cfg(test)]
mod tests {
    use super::*;

    fn login(path: &str) -> SshLogin {
        SshLogin {
            host: "example.org".to_owned(),
            port: None,
            user: None,
            identity_file: None,
            ssh_config: None,
            path: RemotePath::parse(path).expect("path"),
        }
    }

    fn strings(args: &[OsString]) -> Vec<&str> {
        args.iter()
            .map(|arg| arg.to_str().expect("utf-8"))
            .collect()
    }

    #[test]
    fn ssh_gets_what_the_pane_used() {
        let login = SshLogin {
            host: "[::1]".to_owned(),
            port: Some(2222),
            user: Some("ferge".to_owned()),
            identity_file: Some(PathBuf::from("/keys/id")),
            ssh_config: Some(PathBuf::from("/cfg")),
            ..login("/srv")
        };
        let args = ssh_arguments(&login);
        assert_eq!(
            strings(&args[..args.len() - 1]),
            [
                "-F", "/cfg", "-p", "2222", "-l", "ferge", "-i", "/keys/id", "-t", "--", "::1"
            ]
        );
    }

    #[test]
    fn the_login_shell_sees_no_quotes_or_escapes_of_its_own() {
        let args = ssh_arguments(&login("/it's \\ \"odd\" $HOME !x\n"));
        let command = args.last().and_then(|arg| arg.to_str()).expect("command");
        let inner = command
            .strip_prefix("sh -c '")
            .and_then(|rest| rest.strip_suffix('\''))
            .expect("one single-quoted word");
        assert!(!inner.contains('\'') && !inner.contains('!') && !inner.contains("\\\\"));
        assert!(!inner.contains('\n'));
    }

    /// Runs the remote command with `login` as the login shell and a `SHELL`
    /// that prints where it started.
    fn started_in(login_shell: &str, folder: &Path) -> Vec<u8> {
        let target = RemotePath::parse(folder.to_str().expect("utf-8")).expect("path");
        let script = folder.parent().expect("parent").join("print-pwd");
        std::fs::write(&script, "#!/bin/sh\nprintf '%s' \"$(pwd -P)\"\n").expect("script");
        std::fs::set_permissions(&script, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .expect("mode");
        let output = std::process::Command::new(login_shell)
            .arg("-c")
            .arg(remote_command(&target))
            .env("SHELL", &script)
            .output()
            .expect("shell runs");
        assert!(output.status.success(), "{output:?}");
        output.stdout
    }

    const NASTY: &str = "it's \\ \"odd\" $HOME `id` %s %b !x ü\nend";

    #[test]
    fn the_shell_starts_in_any_folder() {
        let base = tempfile::tempdir().expect("tempdir");
        let folder = base.path().join(NASTY);
        std::fs::create_dir(&folder).expect("folder");
        let expected = folder.canonicalize().expect("canonical");
        for shell in ["sh", "bash", "dash", "zsh", "fish", "tcsh"] {
            if find_program(shell, std::env::var_os("PATH").as_deref()).is_none() {
                continue;
            }
            assert_eq!(
                started_in(shell, &folder),
                expected.as_os_str().as_encoded_bytes(),
                "{shell}"
            );
        }
    }

    #[test]
    fn terminals_get_their_own_options() {
        let dir = Path::new("/home/me/a b");
        let command: Vec<OsString> = vec!["ssh".into(), "host".into()];
        let cases: &[(Style, &[&str])] = &[
            (Style::XdgTerminalExec, &["ssh", "host"]),
            (Style::Ghostty, &["-e", "ssh", "host"]),
            (Style::Kitty, &["ssh", "host"]),
            (Style::Foot, &["ssh", "host"]),
            (Style::Alacritty, &["-e", "ssh", "host"]),
            (Style::WezTerm, &["start", "--", "ssh", "host"]),
            (Style::Konsole, &["-e", "ssh", "host"]),
            (Style::Gnome, &["--", "ssh", "host"]),
            (Style::Xfce, &["-x", "ssh", "host"]),
            (Style::Generic, &["-e", "ssh", "host"]),
        ];
        for (style, expected) in cases {
            assert_eq!(strings(&arguments(*style, None, Some(&command))), *expected);
        }
        assert_eq!(
            strings(&arguments(Style::Ghostty, Some(dir), None)),
            ["--working-directory=/home/me/a b"]
        );
        assert_eq!(
            strings(&arguments(Style::WezTerm, Some(dir), None)),
            ["start", "--cwd", "/home/me/a b"]
        );
        assert_eq!(
            strings(&arguments(Style::Kitty, Some(dir), None)),
            ["--directory", "/home/me/a b"]
        );
        assert_eq!(
            strings(&arguments(Style::Generic, Some(dir), None)),
            [] as [&str; 0]
        );
    }

    #[test]
    fn terminal_comes_from_the_environment_first() {
        let bin = tempfile::tempdir().expect("tempdir");
        for name in ["kitty", "konsole", "xdg-terminal-exec"] {
            let program = bin.path().join(name);
            std::fs::write(&program, "#!/bin/sh\n").expect("program");
            std::fs::set_permissions(
                &program,
                std::os::unix::fs::PermissionsExt::from_mode(0o755),
            )
            .expect("mode");
        }
        let path = bin.path().as_os_str();
        let found =
            find_terminal(Some("kitty --single-instance"), None, Some(path)).expect("terminal");
        assert_eq!(found.program, bin.path().join("kitty"));
        assert_eq!(strings(&found.args), ["--single-instance"]);
        let found = find_terminal(Some("missing"), Some("KDE"), Some(path)).expect("terminal");
        assert_eq!(found.program, bin.path().join("xdg-terminal-exec"));
        std::fs::remove_file(bin.path().join("xdg-terminal-exec")).expect("remove");
        let found = find_terminal(None, Some("ubuntu:KDE"), Some(path)).expect("terminal");
        assert_eq!(found.program, bin.path().join("konsole"));
        let found = find_terminal(None, None, Some(path)).expect("terminal");
        assert_eq!(found.program, bin.path().join("kitty"));
        assert_eq!(find_terminal(None, None, Some(OsStr::new(""))), None);
    }
}
