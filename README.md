# Nucleus: centralized source control

**A source control server that keeps one numbered log of every change, and a client, `nuc`, whose checkouts are views: folders whose files arrive from the server when something reads them. Built for many agents and people working in one repository at once. Rust; Windows views today.**

> This repository is exported from a private monorepo. Each release is published as one commit, so the history here is not the development history.

## What it does

- **One log, one number per change.** The server holds a single numbered list of every change. A change lands whole or not at all, and each one gets the next number.
- **Views instead of clones.** `nuc view <empty folder>` makes a checkout whose files are fetched when read, from one object cache per machine. No full copy, no worktree per session.
- **Changes land first.** `nuc submit` lands everything a view changed; `nuc land` uploads named files and lands them without a view. A conflict blocks the submit until `nuc resolve`.
- **Search on the server.** `nuc grep` searches as `git grep` does, over the view's base plus its own edits. `nuc mcp` serves the same search as an MCP tool for coding agents.
- **Git at the edges.** `nucleus-bridge` copies a git branch into the log; `nucleus-mirror` copies one folder of the log out to a git branch, and can publish a folder as one release commit after an allow-list, secret scan and private-text scan.
- **Backups you can check.** The server backs up the log, restores a backup into a new folder and verifies it, and rereads every file the log references.

![Sessions send changes with nuc to Nucleus, the primary, which backs up to a versioned bucket every minute and sends lines through a one-way, fast-forward-only mirror to GitHub as commits](docs/media/nucleus-flow.svg)

It is v0. The server binds to loopback only, because it has no accounts yet. Views need Windows ProjFS; a FUSE backend for other systems is not written yet.

## Commands

| `nuc` command | What it does |
| :--- | :--- |
| `view` | Create a view: a folder whose files arrive when read |
| `status` | Show the view's changes against its base |
| `submit` | Land the view's changes, built on its base |
| `land` | Upload files and land them as one change, without a view |
| `sync` | Move the view's base forward |
| `discard` | Put every changed path back to the view's base |
| `resolve` | End conflicts: what is at each path now is what the next submit lands |
| `ls`, `cat`, `cat-file` | Read the log at a number without fetching into a view |
| `grep` | Search tracked files as `git grep` does |
| `mcp` | Serve the Grep tool over MCP on stdio |

## Architecture at a glance

- **`crates/nucleus-server`:** the log and its HTTP API (`serve`), plus `verify`, `backup` and `restore`. `nucleus-replay` replays a git history into a fresh log and `nucleus-proof` checks the result. Search uses a trigram index.
- **`crates/nuc`:** the client and the view daemon. The view backend (`src/view/backend.rs`) is the only platform-specific seam: ProjFS on Windows. A plain-folder backend exists only as a test double.
- **`crates/nucleus-bridge`:** one-way git to Nucleus.
- **`crates/nucleus-mirror`:** one-way Nucleus to git, and the release mode this repository is published with.

## Quick start

Needs Rust and, for views, Windows with ProjFS enabled:

```powershell
Enable-WindowsOptionalFeature -Online -FeatureName Client-ProjFS   # admin PowerShell
```

```sh
cargo build --release
cargo test
```

`nuc`'s `tests/projfs.rs` fails, with that instruction, where ProjFS is off. `nucleus-server`'s `tests/search.rs` needs a real `rg` on `PATH` (`cargo install ripgrep`).

## Licence

Apache-2.0, see `LICENSE`. Third-party credits are in `NOTICE` and `licenses/`.
