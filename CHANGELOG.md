# Changelog

All notable changes to ferge are listed here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and versions follow
[Semantic Versioning](https://semver.org/).

## [Unreleased]

## [0.2.0] - 2026-12-01

### Added

- FTP with TLS: `ftp://` with `AUTH TLS`, `ftps://` with implicit TLS. Listings stream with
  `MLSD` or `LIST`, uploads and downloads resume (an upload the server will not resume starts
  again), several transfers share a small pool of connections, and times and permissions are
  kept where the server allows it. Tested against vsftpd and ProFTPD. ferge offers FTP servers
  TLS 1.2, so that every data connection can resume the control connection's session as the
  servers demand, and TLS 1.3 only to servers that know nothing older.
- Certificates the system does not trust are shown with their names, validity and fingerprint
  before ferge connects, and can be trusted once or for good; a remembered certificate that
  changes is refused. A server without encryption is used only after asking.
- S3 and compatible storage (AWS, Cloudflare R2, Backblaze B2, MinIO): `s3://access-key@endpoint/
  bucket/folder`, and `s3+http://` for local servers after asking. `/` lists the buckets, folders
  list a page at a time, and the region is found out unless given (`?region=`). Large files go up
  in parts, several at a time. Uploads never replace an object unasked (`If-None-Match`), appear
  only once complete, and keep the source's modification time as `x-amz-meta-mtime`, as rclone
  does. Renaming a file copies it on the server; renaming a folder moves its files one by one as
  a transfer with progress. A new folder at the top makes a bucket, and deleting an empty one
  there deletes the bucket. The secret key is asked for and saved like a password, and only once
  the server accepted it. Large uploads go on where they stopped after a pause, a lost
  connection or a restart, as over SFTP and FTP; a cancelled one is removed from the server, so
  no unseen parts are left to pay for, also when that has to wait until the server can be
  reached again.
- WebDAV: `davs://user@host/folder`, and `dav://` over plain HTTP after asking; a server URL
  (`https://…`) works in the forms too, so Nextcloud is
  `davs://you@cloud.example.org/remote.php/dav/files/you`. Listings stream as they arrive,
  uploads stream instead of being held in memory, renaming never replaces unless asked to (and
  never a folder), and the login is Digest or Basic, as the server asks. Tested against Apache.
- Copying many files into a folder on a server checks which names are taken with one listing of
  the folder instead of a question per file; on S3 an upload takes three requests instead of
  four (two of them at once), a download two instead of three. Objects whose
  names begin or end with spaces are listed but left alone, rather than mistaken for others.
- Sync folders (command palette or the path bar's menu, with two panes): the active pane's
  folder is the source, the other one the target, and either way round. Update copies new and
  changed files; Mirror also deletes in the target what the source does not have. A comparison
  shows first what would happen and changes nothing; the sync then does exactly that, as a
  transfer with progress, pause and cancel, on any two sides. Ignore patterns as in `.gitignore`
  leave files alone on both sides and are kept for next time. Mirroring deletes only once every
  copy went well, never a file changed since the comparison, and asks again before deleting most
  of the target.
- Servers show their protocol in the lists, tabs and the path bar: a terminal for SFTP, a server
  for FTP, a database for S3, a cloud for WebDAV.
- A connection that fails says where it stopped and what to check: a name that was not found, a
  port nothing answers on, a network that cannot reach the server, a server that does not
  answer, TLS, the login, or a start folder that is missing or closed.
- Quick Connect and the favorite editor offer SFTP, FTP, FTPS, S3 and WebDAV, with an endpoint,
  access key, secret key, bucket and region for S3; an address typed with a scheme picks the
  protocol as it is typed, so that the fields fit, and an `https://` URL works for S3 and
  WebDAV.
- Open in Terminal (toolbar, context menus, command palette, Ctrl/Cmd+Shift+T) opens the
  system's terminal in the folder shown. On an SFTP server it runs the system's `ssh` with the
  pane's host or alias, port, user, key and `ssh_config`, so jump hosts and the agent work as in
  a shell. On Linux the terminal is `$TERMINAL`, `xdg-terminal-exec`, the desktop's or the first
  common one installed; on macOS whatever opens `.command` files.
- Edit (context menu, command palette, Ctrl/Cmd+Shift+E) opens a file in the editor for text,
  or the one set under `[edit] editor`. A file of a server is copied into a private folder and
  uploaded on every save, keeping its owner, group and permissions; if it was changed on the
  server meanwhile, ferge asks first. The transfer panel lists the files being edited, and
  closing the window first uploads what is still pending.
- Open with… lets the user pick the program for a file in the system's chooser: the desktop
  portal's on Linux, the dialog for choosing an application on macOS. Files of servers go back
  on every save, as with Edit.
- A pane on a server shows a button to disconnect in its header.

### Fixed

- Started without a display, as in an SSH session, ferge says so and exits instead of running
  without a window.
- A certificate the system does not trust no longer shows up as an error in the log; ferge
  notes it and asks.
- Enter answers the question about copying directly between two servers with "Copy directly",
  the button it highlights.
- ferge asks whether two servers may copy directly before it makes any folder on the target;
  until now the folders of the transfer were there already while the question was open.
- Small `.key` files, such as TLS keys on a server, are shown and previewed as keys instead of
  Keynote presentations.
- Sending a file again before its first copy was done no longer starts two transfers writing
  the same file; the second waits for the first and then asks about the conflict.
- Hosts from `ssh_config` whose alias contains a slash, such as `team/web`, connect instead of
  doing nothing when opened.

### Security

- curve25519-dalek, which russh uses for SSH keys and key exchange, is updated to 5.1.0 for
  RUSTSEC-2026-0620.

## [0.1.0] - 2026-11-22

The first release.

### Added

- Dual-pane file browser: this computer on the left, an SFTP server on the right, in tabs.
  Narrow windows show one side with a switch.
- SFTP via russh: SSH agent, key files with passphrase prompt, password and
  keyboard-interactive authentication; `~/.ssh/config` with host aliases, `ProxyCommand`,
  `Include` and `Match all`.
- Strict host key checking against `known_hosts` with OpenSSH semantics; unknown keys are
  confirmed, changed keys are refused.
- Streaming, cached listings; folders with 100,000 entries scroll, sort and filter without
  dropped frames. Natural sorting and type-to-filter.
- Transfers between any two panes: uploads, downloads and server-to-server copies of files and
  folders, with a queue, four files in parallel, pause and resume within a file, and a conflict
  dialog. Pipelined SFTP reads and writes on separate data channels.
- Direct transfers between two servers, after asking: the source pushes or the target pulls
  over their own SSH connection, with a key that only works for the job's files and expires;
  small files travel in `tar` batches. The copy goes on when ferge quits, ferge follows it
  again after a restart, and it falls back to this computer when the servers cannot reach each
  other. Each server is left as it was found, down to file times, and checked for it. Copies
  within one server use `copy-data` or `cp` and never leave it.
- Transfers go on after a lost connection once the servers are back, and transfers through this
  computer are saved: closing ferge pauses them, and they resume where they stopped after a
  restart.
- Transfer traces and a log file for debugging, summarized by `ferge-trace`; `ferge-direct`
  shows or removes what direct transfers left on a server.
- Drag and drop from and to the desktop's file manager.
- File operations: new folder and file, rename, duplicate, delete, copy address; an inspector
  with editable permissions.
- Favorites in folders, recent connections and Quick Connect, stored in SQLite.
- Saved passwords in the Secret Service or the macOS Keychain, or in a file encrypted with
  Argon2id and XChaCha20-Poly1305 when no credential service is available.
- Working as root on SSH servers through sudo, without a root login and without setup on the
  server.
- Previews of text, images, spreadsheets, Word, PowerPoint and OpenDocument files and PDF
  pages, with text selection.
- Command palette, keyboard navigation for everything, and a settings window backed by a
  hand-editable, watched `settings.toml`.
- Follows the desktop's fonts and light or dark preference.
- An app icon: the f of ferge crossing a wave, for the Linux icon theme (with a symbolic
  variant) and X11 windows.
- Packages: a tarball, `.deb` and `.rpm` for x86_64 and aarch64 Linux (glibc 2.35 and newer),
  `ferge.app` for macOS on Apple silicon and Intel, AUR recipes and a Homebrew cask.

### Security

Hardening from a review of the code before the first release:

- Host names that known_hosts would read as patterns (`*`, `?`, `,` and the like) are refused,
  so a confirmed host key can never be trusted for other hosts.
- Spreadsheets, office documents, PDF pages and pictures are decoded in a separate worker
  process with a memory and time limit; the readers themselves are bounded too, and SVG
  drawings cannot read files.
- Partial files of transfers are created exclusively and never written through a symlink;
  a symlink in place of a folder is never followed, and existing folders are merged only
  after asking.
- Listings, transfer plans and copies are bounded against servers that send without end;
  connecting times out on a silent server.
- Working as root asks sudo about the very sftp-server it runs, so no password can reach
  sftp-server; sessions as root close once they are left.
- The encrypted password file is locked against concurrent writers, the settings file is
  followed through a symlink only in a private folder, and names with hidden characters are
  shown so that they cannot disguise themselves.

[Unreleased]: https://github.com/wirecurl/ferge/compare/v0.2.0...HEAD
[0.2.0]: https://github.com/wirecurl/ferge/releases/tag/v0.2.0
[0.1.0]: https://github.com/wirecurl/ferge/releases/tag/v0.1.0
