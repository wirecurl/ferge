//! The desktop's default applications on Linux: `mimeapps.list` and
//! `.desktop` files, as the XDG specifications describe them.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

use crate::programs::{self, find_program};

/// The folders the XDG specifications look in, most important first.
#[derive(Debug)]
pub(super) struct XdgDirs {
    /// `$XDG_CONFIG_HOME`, then `$XDG_CONFIG_DIRS`.
    config: Vec<PathBuf>,
    /// `$XDG_DATA_HOME`, then `$XDG_DATA_DIRS`.
    data: Vec<PathBuf>,
    /// `$XDG_CURRENT_DESKTOP`, lowercase, for `<desktop>-mimeapps.list`.
    desktops: Vec<String>,
}

impl XdgDirs {
    pub(super) fn from_env() -> Self {
        let home = programs::home();
        let one = |name: &str, fallback: PathBuf| {
            std::env::var_os(name)
                .map(PathBuf::from)
                .filter(|dir| dir.is_absolute())
                .unwrap_or(fallback)
        };
        let many = |name: &str, fallback: &str| {
            let value = std::env::var_os(name).filter(|value| !value.is_empty());
            std::env::split_paths(&value.unwrap_or_else(|| fallback.into()))
                .filter(|dir| dir.is_absolute())
                .collect::<Vec<_>>()
        };
        let mut config = vec![one("XDG_CONFIG_HOME", home.join(".config"))];
        config.extend(many("XDG_CONFIG_DIRS", "/etc/xdg"));
        let mut data = vec![one("XDG_DATA_HOME", home.join(".local/share"))];
        data.extend(many("XDG_DATA_DIRS", "/usr/local/share:/usr/share"));
        let desktops = std::env::var("XDG_CURRENT_DESKTOP")
            .unwrap_or_default()
            .split(':')
            .filter(|name| !name.is_empty())
            .map(str::to_ascii_lowercase)
            .collect();
        Self {
            config,
            data,
            desktops,
        }
    }

    /// `mimeapps.list` files in the order the specification gives.
    fn mimeapps_lists(&self) -> Vec<PathBuf> {
        let applications: Vec<PathBuf> = self
            .data
            .iter()
            .map(|dir| dir.join("applications"))
            .collect();
        self.config
            .iter()
            .chain(&applications)
            .flat_map(|dir| {
                self.desktops
                    .iter()
                    .map(|desktop| dir.join(format!("{desktop}-mimeapps.list")))
                    .chain(std::iter::once(dir.join("mimeapps.list")))
            })
            .collect()
    }

    /// The `.desktop` file with this ID.
    fn desktop_file(&self, id: &str) -> Option<PathBuf> {
        if id.contains('/') || !id.ends_with(".desktop") {
            return None;
        }
        // An ID such as `kde-org.kde.kate.desktop` may live in `kde/`.
        let nested = id.replacen('-', "/", 1);
        self.data
            .iter()
            .map(|dir| dir.join("applications"))
            .flat_map(|dir| [dir.join(id), dir.join(&nested)])
            .find(|file| file.is_file())
    }
}

/// What ferge reads of a `.desktop` file.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct DesktopEntry {
    pub(super) exec: String,
    pub(super) terminal: bool,
}

/// The default application for `mime`: from `[Default Applications]`, else
/// `[Added Associations]`, else any that says it handles it
/// (`mimeinfo.cache`). Entries that are hidden or not installed are passed
/// over.
pub(super) fn default_entry(
    dirs: &XdgDirs,
    mime: &str,
    path: Option<&OsStr>,
) -> Option<DesktopEntry> {
    let lists: Vec<String> = dirs
        .mimeapps_lists()
        .iter()
        .filter_map(|file| read_small(file))
        .collect();
    let caches: Vec<String> = dirs
        .data
        .iter()
        .filter_map(|dir| read_small(&dir.join("applications/mimeinfo.cache")))
        .collect();
    let candidates = lists
        .iter()
        .flat_map(|text| associations(text, "Default Applications", mime))
        .chain(
            lists
                .iter()
                .flat_map(|text| associations(text, "Added Associations", mime)),
        )
        .chain(
            caches
                .iter()
                .flat_map(|text| associations(text, "MIME Cache", mime)),
        );
    for id in candidates {
        let Some(file) = dirs.desktop_file(&id) else {
            continue;
        };
        if let Some(entry) = read_small(&file).and_then(|text| parse_entry(&text, path)) {
            return Some(entry);
        }
    }
    None
}

/// A text file of at most 1 MiB.
fn read_small(path: &Path) -> Option<String> {
    use std::io::Read as _;
    let mut text = String::new();
    std::fs::File::open(path)
        .ok()?
        .take(1024 * 1024)
        .read_to_string(&mut text)
        .ok()?;
    Some(text)
}

/// The desktop file IDs listed for `mime` in `[section]`.
fn associations(text: &str, section: &str, mime: &str) -> Vec<String> {
    let mut inside = false;
    for line in text.lines().map(str::trim) {
        if line.starts_with('[') {
            inside = line == format!("[{section}]");
            continue;
        }
        if !inside {
            continue;
        }
        if let Some((key, value)) = line.split_once('=')
            && key.trim() == mime
        {
            return value
                .split(';')
                .map(str::trim)
                .filter(|id| !id.is_empty())
                .map(str::to_owned)
                .collect();
        }
    }
    Vec::new()
}

/// The `[Desktop Entry]` of an application that can be started here.
fn parse_entry(text: &str, path: Option<&OsStr>) -> Option<DesktopEntry> {
    let mut inside = false;
    let (mut exec, mut terminal, mut hidden, mut try_exec, mut application) =
        (None, false, false, None, false);
    for line in text.lines().map(str::trim) {
        if line.starts_with('[') {
            inside = line == "[Desktop Entry]";
            continue;
        }
        if !inside {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let value = value.trim();
        match key.trim() {
            "Exec" => exec = Some(value.to_owned()),
            "Terminal" => terminal = value == "true",
            "Hidden" => hidden = value == "true",
            "TryExec" => try_exec = Some(value.to_owned()),
            "Type" => application = value == "Application",
            _ => {}
        }
    }
    if hidden || !application {
        return None;
    }
    if let Some(try_exec) = try_exec
        && find_program(&try_exec, path).is_none()
    {
        return None;
    }
    let exec = exec?;
    let program = exec_arguments(&exec)?.into_iter().next()?;
    find_program(&program, path)?;
    Some(DesktopEntry { exec, terminal })
}

/// The words of an `Exec` value, as the Desktop Entry Specification quotes
/// them: the general escapes (`\s`, `\\`, …) first, then double quotes, in
/// which `\"`, `` \` ``, `\$` and `\\` stand for the character.
fn exec_arguments(exec: &str) -> Option<Vec<String>> {
    let mut unescaped = String::with_capacity(exec.len());
    let mut chars = exec.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next()? {
                's' => unescaped.push(' '),
                'n' => unescaped.push('\n'),
                't' => unescaped.push('\t'),
                'r' => unescaped.push('\r'),
                '\\' => unescaped.push('\\'),
                other => {
                    unescaped.push('\\');
                    unescaped.push(other);
                }
            }
        } else {
            unescaped.push(c);
        }
    }
    let mut words = Vec::new();
    let mut word: Option<String> = None;
    let mut chars = unescaped.chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => {
                let word = word.get_or_insert_with(String::new);
                loop {
                    match chars.next()? {
                        '"' => break,
                        '\\' => word.push(chars.next()?),
                        other => word.push(other),
                    }
                }
            }
            c if c.is_whitespace() => {
                if let Some(word) = word.take() {
                    words.push(word);
                }
            }
            c => word.get_or_insert_with(String::new).push(c),
        }
    }
    words.extend(word);
    Some(words)
}

/// The command an `Exec` value gives for `file`: `%f`, `%F`, `%u` and `%U`
/// become the file, `%%` a percent sign, the other field codes nothing.
/// Without a field code for files, the file comes last.
pub(super) fn exec_command(exec: &str, file: &Path) -> Option<Vec<OsString>> {
    let mut command = Vec::new();
    let mut placed = false;
    for word in exec_arguments(exec)? {
        if matches!(word.as_str(), "%f" | "%F" | "%u" | "%U") {
            if !placed {
                command.push(file.as_os_str().to_owned());
                placed = true;
            }
            continue;
        }
        if matches!(word.as_str(), "%i" | "%c" | "%k") {
            continue;
        }
        let mut expanded = OsString::new();
        let mut chars = word.chars();
        let mut text = String::new();
        while let Some(c) = chars.next() {
            if c != '%' {
                text.push(c);
                continue;
            }
            match chars.next() {
                Some('%') => text.push('%'),
                Some('f' | 'F' | 'u' | 'U') if !placed => {
                    expanded.push(&text);
                    text.clear();
                    expanded.push(file);
                    placed = true;
                }
                // The other field codes (and a stray `%`) stand for nothing.
                _ => {}
            }
        }
        expanded.push(&text);
        command.push(expanded);
    }
    if command.is_empty() {
        return None;
    }
    if !placed {
        command.push(file.as_os_str().to_owned());
    }
    Some(command)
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

    #[test]
    fn exec_values_are_unquoted_as_the_specification_says() {
        assert_eq!(
            exec_arguments(r#"vim -c "set ft=\"x\"" --flag\sx "a b""#).expect("words"),
            ["vim", "-c", r#"set ft="x""#, "--flag", "x", "a b"]
        );
        assert_eq!(exec_arguments(r#"broken "quote"#), None);
    }

    #[test]
    fn field_codes_become_the_file() {
        let file = Path::new("/tmp/a b/notes.txt");
        assert_eq!(
            strings(&exec_command("gnome-text-editor %U", file).expect("command")),
            ["gnome-text-editor", "/tmp/a b/notes.txt"]
        );
        assert_eq!(
            strings(&exec_command("kate -b %i %c --file=%f 100%%", file).expect("command")),
            ["kate", "-b", "--file=/tmp/a b/notes.txt", "100%"]
        );
        assert_eq!(
            strings(&exec_command("leafpad", file).expect("command")),
            ["leafpad", "/tmp/a b/notes.txt"]
        );
        assert_eq!(
            strings(&exec_command("code %F %U", file).expect("command")),
            ["code", "/tmp/a b/notes.txt"]
        );
    }

    fn executable(path: &Path) {
        std::fs::write(path, "#!/bin/sh\n").expect("program");
        std::fs::set_permissions(path, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .expect("mode");
    }

    #[test]
    fn the_default_text_editor_comes_from_mimeapps() {
        let root = tempfile::tempdir().expect("tempdir");
        let bin = root.path().join("bin");
        let config = root.path().join("config");
        let data = root.path().join("data");
        let applications = data.join("applications");
        for dir in [&bin, &config, &applications] {
            std::fs::create_dir_all(dir).expect("dir");
        }
        executable(&bin.join("mousepad"));
        executable(&bin.join("nvim"));
        std::fs::write(
            applications.join("missing.desktop"),
            "[Desktop Entry]\nType=Application\nExec=not-installed %F\n",
        )
        .expect("entry");
        std::fs::write(
            applications.join("nvim.desktop"),
            "[Desktop Entry]\nType=Application\nExec=nvim %F\nTerminal=true\n",
        )
        .expect("entry");
        std::fs::write(
            applications.join("mousepad.desktop"),
            "[Desktop Action new]\nExec=other\n[Desktop Entry]\nType=Application\nExec=mousepad %U\n",
        )
        .expect("entry");
        let dirs = XdgDirs {
            config: vec![config.clone()],
            data: vec![data.clone()],
            desktops: vec!["xfce".to_owned()],
        };
        let path = bin.as_os_str();
        // Nothing chosen: whatever says it handles text.
        std::fs::write(
            applications.join("mimeinfo.cache"),
            "[MIME Cache]\ntext/plain=missing.desktop;mousepad.desktop;\n",
        )
        .expect("cache");
        assert_eq!(
            default_entry(&dirs, "text/plain", Some(path)),
            Some(DesktopEntry {
                exec: "mousepad %U".to_owned(),
                terminal: false
            })
        );
        // A choice in the desktop's own list wins over the general one;
        // what is not installed is passed over.
        std::fs::write(
            config.join("mimeapps.list"),
            "[Default Applications]\ntext/plain=mousepad.desktop\n",
        )
        .expect("list");
        std::fs::write(
            config.join("xfce-mimeapps.list"),
            "[Added Associations]\ntext/plain=mousepad.desktop\n\
             [Default Applications]\ntext/plain=missing.desktop;nvim.desktop\n",
        )
        .expect("list");
        assert_eq!(
            default_entry(&dirs, "text/plain", Some(path)),
            Some(DesktopEntry {
                exec: "nvim %F".to_owned(),
                terminal: true
            })
        );
        assert_eq!(default_entry(&dirs, "text/x-other", Some(path)), None);
    }
}
