# Nucleus

Source control with one central history. Every change is one numbered line in a single log on the server. Checkouts are views: folders whose files download when something reads them.

Made for many coding agents and people working in one repository at once.

> Exported from a private monorepo. Each release is one commit, so this history is not the development history.

![Sessions send changes with nuc to Nucleus, which backs up every minute and mirrors one way to GitHub](docs/media/nucleus-flow.svg)

## How it works

- **One log.** A change lands whole or not at all, as the next numbered line. There are no branches and no merges.
- **Views, not clones.** `nuc view <empty folder>` gives you a working copy of the log at one line. Files arrive when read, from one cache per machine.
- **A view is not a branch.** It has no commits of its own. `nuc submit` turns its edits into one new line on the log. If someone changed the same files first, the submit is refused until you `nuc sync` and `nuc resolve`.
- **Git at the edges.** `nucleus-bridge` copies a git branch in; `nucleus-mirror` copies a folder out, and publishes releases like this one.

## Status

v0. Two things are not built yet:

- **Accounts.** The server only listens on loopback (127.0.0.1). Reach it from other machines through your own tunnel.
- **Views outside Windows.** Views use Windows ProjFS. Linux and macOS need a FUSE backend that does not exist yet.

## Commands

| Command | Does |
| :--- | :--- |
| `nuc view <dir>` | Make a view |
| `nuc status` | Show what the view changed |
| `nuc submit -m <msg>` | Land the view's changes |
| `nuc sync` | Move the view to the newest line |
| `nuc resolve <path>` | Mark a conflict settled |
| `nuc discard` | Throw away the view's changes |
| `nuc land --built-on <n> --put <path>=<file>` | Land files without a view |
| `nuc ls`, `nuc cat` | Read the log at any line |
| `nuc grep <pattern>` | Search, like `git grep` |
| `nuc mcp` | The same search as an MCP tool for agents |

## Quick start

Needs Rust. Views also need ProjFS (admin PowerShell: `Enable-WindowsOptionalFeature -Online -FeatureName Client-ProjFS`).

```sh
cargo build --release
nucleus-server serve --data ./data          # listens on 127.0.0.1:8750
mkdir work && nuc --server 127.0.0.1:8750 view ./work   # in another terminal
```

`cargo test` runs everything. The search tests need `rg` on `PATH` (`cargo install ripgrep`).

## License

Apache-2.0. Third-party credits are in `NOTICE`.
