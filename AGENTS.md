# Nucleus

Source control: the client `nuc` and server v0 `crates/nucleus-server`, plus `nucleus-mirror` (exports one folder of a log to git) and `nucleus-bridge` (imports git into a log).


## Build and verify

```
cargo test
```

`nuc`'s `tests/projfs.rs` needs Windows ProjFS (`Enable-WindowsOptionalFeature -Online -FeatureName Client-ProjFS` in an admin PowerShell) and fails with that instruction where it is off; it never skips. Everything else in `nuc` runs against an in-process server, and `tests/views_plain.rs` runs the view logic and daemon on a plain-folder test double. `cargo test -p nucleus-server` starts real server processes.
`nucleus-server`'s `tests/search.rs` checks search against a real `rg` on PATH (`cargo install ripgrep`; the one Claude Code's shell provides is a function, not a program) and fails without it.
Each ProjFS test starts a detached `nuc daemon` for its own temporary `NUC_HOME` and kills it at the end; a test that panics before that can leave one running.

## Standing decisions

- No full copy or worktree per session, ever. Sessions get views whose files arrive when read, from one object cache per machine; sessions that need no files on disk use the API commands. Jujutsu is gone from `nuc`.
- `nuc`'s JSON is its own contract, built from its own structs.
- The view backend (`crates/nuc/src/view/backend.rs`) is the only platform-specific seam: ProjFS on Windows today, FUSE later. The plain backend is a test double and must never be selectable from the CLI, because it writes every file in full.
- Server v0 binds to loopback only because it has no accounts. Its log schema has one migration, schema 1 to 2, which refolds `tree.folded` with the NTFS fold, only under `serve.lock` (`verify`, `restore` and replay read a schema 1 log as it is); any other log from before a schema change will not open, and a server older than schema 2 refuses a migrated log.
