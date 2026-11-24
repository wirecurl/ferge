# ferge – working notes

PLAN.md is the binding source for technology, architecture and performance budgets.

## Layout

- `crates/ferge-core` – UI-independent core: remote backends (`local`, `sftp`, `ftp`, `s3` through OpenDAL, `webdav`), `tls`
  (certificate checks and the questions about them), listings, `transfer` (queue,
  pause/resume, conflicts), `library` (SQLite: favorites, folders, history), `secrets`
  (keyring / encrypted file), `settings` (TOML file, edited in place, watched), `terminal`
  (opens the system's terminal at a folder, over the system's `ssh` for servers), `edit`
  (files of servers in a local editor: a watched copy, uploaded on every save), `desktop`
  (desktop fonts via the XDG portal), `document` (previews: spreadsheets, office text, PDF
  pages, pictures; bounded against hostile files, and read by the app only through
  `document::worker`, a separate `ferge --preview-worker` process with a memory limit from the
  app's `cap` allocator and a timeout). Never depends on GPUI.
- `crates/ferge-app` – GPUI desktop application (binary `ferge`).
- `crates/ferge-bench` – benchmark harness for the PLAN.md budgets.
- `packaging/` – everything for packages and releases: desktop file, metainfo, icons, macOS
  bundle, AUR recipes, Homebrew cask, `build.sh` for binaries that are handed out. How to make a
  release: `packaging/README.md`; `.github/workflows/release.yml` builds the packages from a tag.

## Commands

```sh
cargo build                      # debug build of the app (deps at opt-level 3)
cargo run                        # start the app
cargo build --release            # release build
./packaging/build.sh             # build for distribution: target/dist/ferge, no paths of this machine
cargo test --workspace           # all tests
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all --check
cargo deny check                 # licenses, advisories, sources (cargo install --locked cargo-deny@0.22.0)
```

The compiler is pinned in `rust-toolchain.toml`; CI (`.github/workflows/ci.yml`) runs all of
the above plus the integration tests against the test servers. Actions in workflows are pinned to commit SHAs.

## Test server

```sh
./testserver/up.sh               # OpenSSH on 127.0.0.1:2222 and :2223, vsftpd, ProFTPD, MinIO and Apache (see below), waits until ready
./testserver/down.sh             # stop and remove (fixtures are regenerated on next start)
cargo test --workspace -- --include-ignored   # includes SFTP, FTP, S3, WebDAV and direct-transfer tests
```

Two FTP servers serve the same fixtures. vsftpd lists with `LIST`: explicit TLS (or none) on
127.0.0.1:2121, implicit TLS on :2990, no TLS at all on :2122. ProFTPD lists with `MLSD`, sets
times with `MFMT`, refuses to resume uploads (its default) and says it made a folder that was
there already: explicit TLS on :2124. Passive ports 30000–30039, the lower half vsftpd's. Both
use one self-signed certificate, new for every container (kept when it restarts) and saved to
`.testserver/ftp-cert.pem`. `FERGE_TEST_FTP_PORT`, `FERGE_TEST_FTPS_PORT`,
`FERGE_TEST_FTP_PLAIN_PORT`, `FERGE_TEST_FTP_MLSD_PORT` and `FERGE_TEST_FTP_PASV_MIN`/`_MAX`
move them. The FTP tests that do not depend on the server run against both
(`…::vsftpd`, `…::proftpd`).

MinIO serves S3 (access key `ferge`, secret key `ferge-secret`): over HTTPS on 127.0.0.1:2900 in
region `eu-central-1`, with bucket `ferge` holding `many/` (the same names and modification times
as `x-amz-meta-mtime`, sizes capped at 4 KiB) and `tree/` (without its symlinks), and an empty
bucket `ferge-empty` for writing; over plain HTTP on :2901 in the default region with only
`ferge-empty`. Its self-signed certificate is saved to `.testserver/s3-cert.pem`.
`FERGE_TEST_S3_PORT` and `FERGE_TEST_S3_PLAIN_PORT` move them. MinIO no longer publishes images;
the Dockerfile takes the binary from Chainguard's, pinned by digest. `testserver/load_s3.py`
loads the fixtures (about 20 s).

Apache with `mod_dav` serves WebDAV (user `ferge`, password `ferge`) with the fixtures at the
root (`/many`, `/tree`, the latter without symlinks, which Apache leaves out): over HTTPS with a
Basic login on 127.0.0.1:2443, over plain HTTP with a Digest login (MD5) on :2480. Its
self-signed certificate is saved to `.testserver/dav-cert.pem`. `FERGE_TEST_DAV_PORT` and
`FERGE_TEST_DAV_PLAIN_PORT` move them. It has an image of its own on Debian (`dav.Dockerfile`):
Alpine's Apache keeps its lock database in gdbm, which answers parallel writes with 500.

The second server (`ferge-test2`, port 2223, no fixtures) exists for direct transfers between
servers; inside the compose network the two reach each other as `sshd:22` and `sshd2:22`.
`FERGE_TEST_PORT`, `FERGE_TEST_PORT2` and `FERGE_TESTSERVER_NAME` start a second pair next to
the first (e.g. from a worktree); the tests read the same variables.

Credentials: user `ferge`, password `ferge`; keys in `.testserver/` (`id_ed25519` without
passphrase, `id_ed25519_encrypted` with passphrase `ferge`). For working as root: `ferge` may use sudo
with its password, `ferge-nopasswd` without one, `ferge-sftponly` without one for `sftp-server`
only (with it for anything else), `ferge-nosudo` not at all (same keys and
password); `/root/private/secret.txt` is readable only by root. Fixtures in the login directory:
`many/` (100,000 files, deterministic names, sparse sizes, spread mtimes) and `tree/` (nested
dirs, unicode, hidden files, symlinks incl. a dangling one). Tests that need the server are
`#[ignore]`d so plain `cargo test` works offline.

## Benchmarks

```sh
./testserver/up.sh
cargo build --release
cargo run --release -p ferge-bench   # prints measurements and a budget table; exit 1 = budget missed
                                     # also reports transfer throughput (256 MiB up/down, vs. OpenSSH sftp)
                                     # and FTP, S3 and WebDAV listings and throughput (vs. curl),
                                     # S3 and WebDAV also 1,000 small files
```

The harness starts the release binary in hidden `--bench startup|interaction` modes. The app
prints `ferge-bench:` markers to stderr; `ZED_MEASUREMENTS=1` makes GPUI print the CPU time of
every frame, which the harness attributes to the preceding input. Frame budget: 8.33 ms (120 Hz).

`cargo run --release -p ferge-bench -- --between-only` only compares the routes between the two
test servers (through this computer, direct push and pull, within one server); `--ftp-only` only
measures FTP, `--s3-only` only S3, `--dav-only` only WebDAV.

Running the app against the test server: `cargo run -- -F .testserver/ssh_config sftp://ferge-test/home/ferge/many`,
or over FTP `cargo run -- ftp://ferge@127.0.0.1:2121/home/ferge/many` (password `ferge`), or S3
`cargo run -- s3://ferge@127.0.0.1:2900/ferge/many` (secret key `ferge-secret`), or WebDAV
`cargo run -- davs://ferge@127.0.0.1:2443/many` (password `ferge`).
Certificates accepted with "Trust and connect" and servers allowed without encryption are
recorded in `known_certificates` in the data directory.

## Debugging transfers

Every transfer records a trace (JSON lines) in `~/.local/state/ferge/transfers`; the app logs to
`~/.local/state/ferge/ferge.log` (level `FERGE_LOG`, default
`info,ferge_core=debug,russh=warn,rustls_platform_verifier=off`).
`cargo run -p ferge-bench --bin ferge-trace [-- FILE… | --last N] [--files] [--server] [--commands]`
summarizes traces (route and why, probes, phases, throughput, per-file times, errors, server
commands and logs). Overrides for experiments:

- `FERGE_ROUTE=auto|relay|direct` (direct: no fallback, fail loudly)
- `FERGE_DIRECT_ADDRESS=host:port=host:port,…` how one server reaches the other, e.g.
  `127.0.0.1:2222=sshd:22,127.0.0.1:2223=sshd2:22` for the test servers
- `FERGE_DIRECT_PREFER=pull`, `FERGE_DIRECT_WORKERS=n`, `FERGE_DIRECT_KEEP=1` (keep job folders
  `~/.cache/ferge/jobs/<id>` on the servers), `FERGE_DIRECT_VERBOSE=1` (ssh debug output there),
  `FERGE_DIRECT_BATCH=0` (every file alone, no `tar` batches)
- `FERGE_TRACE_DIR=dir`, `FERGE_TRACE=0`

Direct-transfer scripts live in `crates/ferge-core/src/transfer/direct/script.rs`; their unit
tests run them with the local `sh`. A direct transfer leaves every server as it found it and
says so in its trace (`direct.footprint`); `cargo run -p ferge-bench --bin ferge-direct --
inspect|purge [-F ssh_config] [user@]host` shows or removes whatever ferge left on a server
(logs in with ssh's keys and agent, no passwords). Running direct jobs are recorded in
`~/.local/state/ferge/jobs/<id>.json`; the app follows them again at startup.

To try favorites and saved passwords without touching your own data, point the data directory
elsewhere and force the encrypted-file store:
`XDG_DATA_HOME=/tmp/ferge-data FERGE_SECRET_STORE=file cargo run`. Settings work the same way
with `XDG_CONFIG_HOME=/tmp/ferge-config` (`ferge/settings.toml` below it; the app watches it).
Benchmark runs (`--bench`) keep everything in memory and never read or write settings. `cargo test -p ferge-core --test keyring -- --ignored` exercises the
real Secret Service / Keychain.

## Rules

- All dependency versions are pinned exactly in the root `Cargo.toml`. GPUI comes from
  `gpui-pre =0.3.12` (required by `gpui-component 0.10.0`), not `gpui` from crates.io.
- No I/O on the UI thread. Network and filesystem work runs on tokio inside ferge-core.
- For GPUI API questions read the sources in `~/.cargo/registry/src/*/gpui-pre-0.3.12` and
  `~/.cargo/registry/src/*/gpui-component-0.10.0` instead of guessing.
- Commit messages and authorship never mention AI tools.
- Commit subjects follow Conventional Commits: `type(scope): lowercase imperative summary`.
  Types: `feat`, `fix`, `perf`, `refactor`, `test`, `docs`, `build`, `ci`, `chore`. Scopes:
  `core`, `sftp`, `transfer`, `library`, `secrets`, `settings`, `preview`, `app`, `bench`,
  `testserver`; a change spanning several takes the one most of it is in, and repository-wide
  changes go without a scope. The body explains what changed and why, in full sentences.
- The name is always written in lowercase: "ferge", also at the start of a sentence and in
  window titles. The app ID is `com.wirecurl.ferge`. Licensed GPL-3.0-or-later.
- Look and feel come only from `crates/ferge-app/src/style.rs`, the design system:
  - Sizes are `style::em(x)`, multiples of body text. The theme's rem is body / 0.875, so
    gpui-component's `text_sm` controls (menus, fields, buttons) match ferge's body text.
  - Text sizes: `text_body`, `text_small`, `text_title`. Controls come in two sizes
    (`ControlSize::Regular` in the toolbar, `Compact` in headers and panels).
  - Icon-only buttons are `style::IconButton`, choices are `style::segmented`, related controls
    sit in a `style::track`, fields in bars go through `style::field`, lists of items in a
    `style::group`. Text buttons are gpui-component `Button`s in their default or `.small()`
    size.
  - `cargo test` runs `style::design_rules`, which rejects `text_sm`/`text_xs`, `rems(`,
    `.xsmall()`, icon buttons from gpui-component, `ButtonGroup` and ad-hoc radii in views.
    Check visual changes in both themes and at a larger font size before committing.
