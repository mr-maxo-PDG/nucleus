# Nucleus: Centralized source control

**A centralized source-control server that stores history as one numbered log of atomic changes, paired with `nuc`, a client whose checkouts are on-demand virtual folders called views. Built for many people and coding agents working in one repository at the same time. Written in Rust; views currently require Windows ProjFS.**

> This repository is exported from a private monorepo. Each release is published as one commit, so the history here is not the development history.

## What it does

- **One append-only numbered log.** The server records every change in a single sequential log in SQLite, with file contents stored zstd-compressed by SHA-256 hash. Each change lands whole or not at all and receives the next number (a *line* in the log).
- **On-demand views instead of full clones.** `nuc view <empty-folder>` mounts a virtual checkout backed by a per-machine daemon. Files are fetched from the server only when read and served from one shared object cache per machine, avoiding full repository copies or worktrees per session. Sessions that do not need files on disk can inspect the log and land changes through direct API commands.
- **Direct landing and explicit conflict resolution.** A view tracks a base log number and only the paths touched locally. `nuc submit` uploads and lands the view's changes directly onto the log; `nuc land` uploads named files and lands a change without a view. If another change modified any of those paths since the view's base, landing is refused until you advance the view with `nuc sync` and mark each conflicted path ready with `nuc resolve`.
- **Server-side search and MCP support.** `nuc grep` searches tracked files using the server's trigram index. Inside a view, it searches the view's base state together with local edits without forcing unread files to be fetched to disk. `nuc mcp` exposes the same search as an MCP tool over stdio for coding agents.
- **One-way Git interop.** `nucleus-bridge` imports a Git branch into a Nucleus log one way. `nucleus-mirror` exports one folder of the log out to a Git branch one way, and includes a release mode that publishes a snapshot as a single commit after running an allow-list, internal-block removal, secret scan, and private-text scan.
- **Verifiable backups.** `nucleus-server` backs up the log to a local folder or `gs://` bucket, restores backups into a new folder with automatic verification, and verifies a log by checking its metadata and rereading every referenced file.

![Sessions send changes with nuc to the primary Nucleus server, which backs up to a versioned bucket every minute and exports log lines through a one-way, fast-forward-only mirror as commits on GitHub](docs/media/nucleus-flow.svg)

In a typical deployment, sessions submit changes through `nuc` to the primary Nucleus server, which writes periodic backups to a versioned bucket and exports log lines through a one-way, fast-forward-only mirror to GitHub.

## Current status

Nucleus is v0:

- **Loopback only, no accounts.** `nucleus-server` has no user accounts or authentication yet, so `serve` refuses to bind to anything other than a loopback address.
- **Windows-only views.** On-demand views require Windows with Projected File System (ProjFS) enabled. A FUSE backend for other operating systems is not written yet. The view backend (`crates/nuc/src/view/backend.rs`) is the only platform-specific seam; a plain-folder backend exists solely as an automated test double and cannot be selected from the CLI.

## Commands

All `nuc` commands accept `--json` for machine-readable output and `--server <host:port>` (falling back to `NUC_SERVER` or `config.json` in `nuc`'s home directory). Commands that write to the log (`submit`, `land`) take `--author` or `NUC_AUTHOR`. View commands start the per-machine `nuc daemon` automatically on demand.

### Working with views

| Command | What it does |
| :--- | :--- |
| `nuc view <dir> [--at <n>]` | Create an on-demand view in an empty folder at the latest line (or `--at <n>`) |
| `nuc views` | List views registered on this machine |
| `nuc unview <dir> [--force]` | Stop and unregister a view while leaving its files on disk |
| `nuc status [--hydrated]` | Show local changes, conflicts, and behind paths against the view's base (or inspect fetched files with `--hydrated`) |
| `nuc submit -m <message>` | Land the view's changes built on its current base, then sync forward |
| `nuc sync [--to <n>]` | Move the view's base forward, keeping local versions on conflict |
| `nuc resolve <path>...` | Mark conflicted paths resolved so the next `submit` lands what is currently on disk |
| `nuc discard` | Put every locally changed path back to the view's base |

### Direct server commands (no view required)

| Command | What it does |
| :--- | :--- |
| `nuc ls [prefix] [--at <n>]` | List tracked paths at a log number |
| `nuc cat <path> [--at <n>]` | Print a file's contents at a log number |
| `nuc cat-file --batch \| --batch-check` | Stream object headers and contents for paths on stdin without fetching into a view |
| `nuc land --built-on <n> -m <message>` | Upload named files (`--put <path>=<file>`, `--remove <path>`, `--exec <path>`) and land them as one change |

### Search and agent tools

| Command | What it does |
| :--- | :--- |
| `nuc grep <pattern> [path] [--at <n>]` | Search tracked files (in a view, searches its base plus local edits) |
| `nuc mcp [--at <n>]` | Serve the `nuc grep` search tool over MCP on stdio |

## Architecture at a glance

- **`crates/nucleus-server`:** The log store (SQLite metadata and content-addressed zstd blobs), trigram search index, and HTTP API (`serve`), plus `verify`, `backup`, and `restore`. Also includes `nucleus-replay` (replays a Git history into a fresh log and checks parity) and `nucleus-proof` (runs multi-writer, same-file contention, and mid-write kill checks against real server processes).
- **`crates/nuc`:** The client CLI, shared machine-wide object cache, MCP search server, and view daemon. `src/view/backend.rs` is the only platform-specific seam: ProjFS on Windows today, FUSE later. `src/view/plain.rs` is a plain-folder test double used only in tests.
- **`crates/nucleus-bridge`:** One-way Git-to-Nucleus importer (`once` and polling `run` modes) that copies a Git branch into a log or subfolder prefix.
- **`crates/nucleus-mirror`:** One-way Nucleus-to-Git exporter (`once` and `run` modes) for a folder of the log, plus `check` and `release` commands for publishing single-commit public releases.

## Quick start

### Prerequisites

- A Rust toolchain (edition 2021).
- For views and ProjFS tests, Windows with Projected File System enabled in an administrator PowerShell:

```powershell
Enable-WindowsOptionalFeature -Online -FeatureName Client-ProjFS
```

- For `nucleus-server`'s search parity tests (`tests/search.rs`), a real `rg` executable on `PATH` (for example via `cargo install ripgrep`).

### Build and test

```sh
cargo build --release
cargo test
```

What `cargo test` checks:

- `nuc`'s `tests/projfs.rs` exercises Windows ProjFS views and fails with the enablement command above if ProjFS is off; it never skips. Each ProjFS test starts a detached `nuc daemon` under a temporary `NUC_HOME` and stops it when done (a panicked test can leave one running).
- All other `nuc` tests run against an in-process server, and `tests/views_plain.rs` exercises the view logic and daemon through the plain-folder test double.
- `cargo test -p nucleus-server` launches real server processes; `tests/search.rs` compares search output against `rg` on `PATH` and fails if `rg` is missing.

### Try it locally

```sh
# Start the server (binds to 127.0.0.1:8750 by default)
nucleus-server serve --data ./nucleus-data

# In another terminal, open a view in an empty folder (Windows with ProjFS)
mkdir my-view
nuc --server 127.0.0.1:8750 view ./my-view

# Inspect status and land a change from inside the view
cd my-view
nuc status
nuc submit --author "Your Name <you@example.com>" -m "Initial change"
```

## License

Apache-2.0, see `LICENSE`. Third-party credits are in `NOTICE` and `licenses/`.
