use anyhow::{bail, Result};
use clap::{Parser, Subcommand};
use nuc::api::{self, Land};
use nuc::cache::Cache;
use nuc::cat_file;
use nuc::config;
use nuc::grep;
use nucleus_server::search::{Mode, Params};
use nuc::daemon::{self, CreateView, DaemonClient, SubmitRequest};
use nuc::view::{find_marker, view_path, ChangeKind, DiscardReport, SubmitAnswer, SyncReport, ViewInfo};
use nucleus_server::client::Client;
use serde::Serialize;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

#[derive(Parser)]
#[command(name = "nuc", version, about = "Nucleus source control")]
struct Cli {
    /// Print JSON instead of text
    #[arg(long, global = true)]
    json: bool,
    /// Server address, host:port (else NUC_SERVER, else <home>/config.json)
    #[arg(long, global = true)]
    server: Option<String>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// List files at a number, optionally only paths starting with a prefix
    Ls {
        #[arg(long)]
        at: Option<i64>,
        prefix: Option<String>,
    },
    /// Print a file's contents
    Cat {
        path: String,
        #[arg(long)]
        at: Option<i64>,
    },
    /// Print the files named on stdin as git cat-file --batch does, from the tree at a line;
    /// never through a view's folder, so nothing in it is fetched
    #[command(group(clap::ArgGroup::new("mode").required(true).args(["batch", "batch_check"])))]
    CatFile {
        /// Each object's header, then its bytes
        #[arg(long)]
        batch: bool,
        /// Each object's header alone
        #[arg(long)]
        batch_check: bool,
        /// Flush only at the end, not after each object
        #[arg(long)]
        buffer: bool,
    },
    /// Upload files and land them as one change, without a view
    Land {
        #[arg(long)]
        built_on: i64,
        #[arg(short, long)]
        message: String,
        #[arg(long)]
        author: Option<String>,
        /// <path>=<localfile>
        #[arg(long)]
        put: Vec<String>,
        #[arg(long)]
        remove: Vec<String>,
        /// Mark a --put path executable
        #[arg(long)]
        exec: Vec<String>,
    },
    /// Create a view: a folder whose files arrive when read
    View {
        dir: PathBuf,
        #[arg(long)]
        at: Option<i64>,
    },
    /// List this machine's views
    Views,
    /// Stop and unregister a view; its files stay on disk
    Unview {
        dir: PathBuf,
        #[arg(long)]
        force: bool,
    },
    /// Show the view's changes against its base
    Status {
        /// Instead: what the view fetched and which processes asked (.nuc/hydrations.jsonl)
        #[arg(long)]
        hydrated: bool,
    },
    /// Land the view's changes, built on its base
    Submit {
        #[arg(short, long)]
        message: String,
        #[arg(long)]
        author: Option<String>,
    },
    /// Move the view's base forward
    Sync {
        #[arg(long)]
        to: Option<i64>,
    },
    /// Put every changed path back to the view's base, which stays where it is
    Discard,
    /// End conflicts: what is at each path in the view now is what the next submit lands
    Resolve {
        /// Paths in the view, from the current folder
        #[arg(required = true)]
        paths: Vec<String>,
    },
    /// Search tracked files as git grep does: in a view, its base plus its own edits
    Grep {
        pattern: String,
        /// Only this file or folder (in a view, from the current folder; else from the root)
        path: Option<String>,
        /// Search this line instead; in a view, its edits are left out
        #[arg(long)]
        at: Option<i64>,
        #[arg(short = 'i', long = "ignore-case")]
        ignore_case: bool,
        #[arg(short = 'F', long = "fixed-strings")]
        fixed_strings: bool,
        #[arg(short = 'w', long = "word-regexp")]
        word_regexp: bool,
        #[arg(short = 'U', long)]
        multiline: bool,
        #[arg(short = 'g', long)]
        glob: Vec<String>,
        #[arg(short = 't', long = "type")]
        types: Vec<String>,
        #[arg(short = 'l', long = "files-with-matches", conflicts_with = "count")]
        files_with_matches: bool,
        #[arg(short = 'c', long)]
        count: bool,
        /// Line numbers are always printed; accepted as git grep and rg take it
        #[arg(short = 'n', long = "line-number")]
        line_number: bool,
        #[arg(short = 'A', long = "after-context")]
        after_context: Option<usize>,
        #[arg(short = 'B', long = "before-context")]
        before_context: Option<usize>,
        #[arg(short = 'C', long)]
        context: Option<usize>,
    },
    /// Serve Claude Code's Grep over MCP on stdio, answered as nuc grep answers
    Mcp {
        /// Search this line instead; in a view, its edits are left out
        #[arg(long)]
        at: Option<i64>,
    },
    /// Run this machine's view daemon (started on demand by the view commands)
    Daemon,
}

fn main() -> ExitCode {
    match run() {
        Ok(code) => code,
        Err(e) => {
            eprintln!("nuc: {e:#}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<ExitCode> {
    let cli = Cli::parse();
    let home = config::home()?;
    let json = cli.json;
    let api_client = || -> Result<(std::sync::Arc<Cache>, Client)> {
        let server = config::server(cli.server.as_deref(), &home)?;
        Ok((Cache::open(&home)?, Client::new(&server)))
    };
    match cli.command {
        Command::Ls { at, prefix } => {
            let (cache, client) = api_client()?;
            let entries = api::ls(&cache, &client, at, prefix.as_deref())?;
            if json {
                print_json(&entries)?;
            } else {
                entries.iter().for_each(|e| println!("{}", e.path));
            }
        }
        Command::Cat { path, at } => {
            let (cache, client) = api_client()?;
            let bytes = api::cat(&cache, &client, &path, at)?;
            std::io::stdout().write_all(&bytes)?;
        }
        Command::CatFile { batch: _, batch_check, buffer } => {
            let server = || config::server(cli.server.as_deref(), &home);
            let source = cat_file::Source::here(&home, server, &std::env::current_dir()?)?;
            let batch = if batch_check { cat_file::Batch::Check } else { cat_file::Batch::Contents };
            let input = std::io::BufReader::new(std::io::stdin());
            let mut out = std::io::BufWriter::with_capacity(1 << 20, std::io::stdout().lock());
            cat_file::cat_file(std::sync::Arc::new(source), cat_file::Options { batch, buffer }, input, &mut out)?;
        }
        Command::Land { built_on, message, author, put, remove, exec } => {
            let author = config::author(author.as_deref())?;
            let view = match find_marker(&std::env::current_dir()?) {
                Ok((_, id)) => {
                    let views = DaemonClient::ensure(&home)?.list()?;
                    let view = views.into_iter().find(|v| v.id == id);
                    Some(view.ok_or_else(|| anyhow::anyhow!("view {id} is not registered"))?.server)
                }
                Err(_) => None,
            };
            let client = Client::new(&config::land_server(cli.server.as_deref(), view.as_deref(), &home)?);
            let put = put.iter().map(|p| api::parse_put(p)).collect::<Result<_>>()?;
            let land = Land { built_on, why: message, author, put, remove, exec };
            match api::land(&client, land)? {
                Ok(landed) => {
                    if json {
                        print_json(&landed)?;
                    } else {
                        println!("landed {}", landed.number);
                        landed.union_merged.iter().for_each(|p| println!("union-merged {p}"));
                    }
                }
                Err(refusal) => {
                    if json {
                        print_json(&refusal)?;
                    } else {
                        eprintln!("{}", api::describe(&refusal));
                    }
                    return Ok(ExitCode::FAILURE);
                }
            }
        }
        Command::View { dir, at } => {
            let server = config::server(cli.server.as_deref(), &home)?;
            let root = std::path::absolute(&dir)?;
            let info = DaemonClient::ensure(&home)?.create(&CreateView { root, at, server })?;
            if json {
                print_json(&info)?;
            } else {
                println!("view {} at {}, base {}", info.id, info.root.display(), info.base);
            }
        }
        Command::Views => {
            let views = DaemonClient::ensure(&home)?.list()?;
            if json {
                print_json(&views)?;
            } else {
                views.iter().for_each(|v| println!("{}", describe_view(v)));
            }
        }
        Command::Unview { dir, force } => {
            let daemon = DaemonClient::ensure(&home)?;
            let id = view_at(&daemon, &dir)?;
            let info = daemon.unview(&id, force)?;
            if json {
                print_json(&info)?;
            } else {
                println!("unviewed {}; its files are left as they are", info.root.display());
            }
        }
        Command::Status { hydrated: true } => {
            let (root, id) = find_marker(&std::env::current_dir()?)?;
            // Asked before the file is read: a zero then means every record taken before it is in the read.
            let live = DaemonClient::ensure(&home).and_then(|d| d.list()).map_err(|e| format!("{e:#}")).and_then(|views| {
                views.into_iter().find(|v| v.id == id).and_then(|v| v.hydration).ok_or_else(|| "the daemon keeps no log for this view".to_string())
            });
            nuc::failpoint::hold("hold-between-live-and-read", "");
            let records = nuc::hydration::read(&root)?;
            let summary = nuc::hydration::summarize(&records);
            if json {
                let (live, live_error) = match live {
                    Ok(l) => (Some(l), None),
                    Err(e) => (None, Some(e)),
                };
                print_json(&serde_json::json!({ "summary": summary, "records": records, "live": live, "live_error": live_error }))?;
            } else {
                nuc::hydration::print(&mut std::io::stdout().lock(), &summary)?;
                match live {
                    Ok(l) => println!("log {}: {} record(s) not on disk yet", l.instance, l.unrecorded),
                    Err(e) => println!("log state unknown: {e}"),
                }
            }
        }
        Command::Status { hydrated: false } => {
            let id = daemon::view_here(&std::env::current_dir()?)?;
            let status = DaemonClient::ensure(&home)?.status(&id)?;
            if json {
                print_json(&status)?;
            } else {
                println!("base {}", status.base);
                for c in &status.changes {
                    let letter = match c.change {
                        ChangeKind::Added => 'A',
                        ChangeKind::Modified => 'M',
                        ChangeKind::Removed => 'D',
                    };
                    println!("{letter} {}", c.path);
                }
                for path in &status.behind {
                    println!("behind {path}: still an older version; close it and run nuc sync");
                }
                for path in &status.missing {
                    println!("missing {path}: not fetched yet; run nuc sync");
                }
                for f in &status.failed {
                    println!("unchecked {}: {}", f.path, f.error);
                }
                for path in &status.conflicts {
                    println!("conflict {path}: once it holds what should land, run nuc resolve {path}");
                }
            }
        }
        Command::Submit { message, author } => {
            let author = config::author(author.as_deref())?;
            let (root, id) = find_marker(&std::env::current_dir()?)?;
            let daemon = DaemonClient::ensure(&home)?;
            let expect = match root.join(nuc::hook::PRE_SUBMIT).is_file() {
                true => nuc::hook::pre_submit(&daemon.status(&id)?)?,
                false => None,
            };
            let answer = daemon.submit(&id, &SubmitRequest { why: message, author, expect })?;
            if json {
                print_json(&answer)?;
            }
            match answer {
                SubmitAnswer::Landed { landed, sync } => {
                    if !json {
                        println!("landed {}", landed.number);
                        landed.union_merged.iter().for_each(|p| println!("union-merged {p}"));
                        print_sync(&sync);
                    }
                }
                SubmitAnswer::Refused { refusal } => {
                    if !json {
                        eprintln!("{}", api::describe(&refusal));
                    }
                    return Ok(ExitCode::FAILURE);
                }
            }
        }
        Command::Sync { to } => {
            let id = daemon::view_here(&std::env::current_dir()?)?;
            let daemon = DaemonClient::ensure(&home)?;
            let report = daemon.sync(&id, to)?;
            if json {
                print_json(&report)?;
            } else {
                print_sync(&report);
            }
        }
        Command::Discard => {
            let id = daemon::view_here(&std::env::current_dir()?)?;
            let report = DaemonClient::ensure(&home)?.discard(&id)?;
            if json {
                print_json(&report)?;
            } else {
                print_discard(&report);
            }
        }
        Command::Resolve { paths } => {
            let cwd = std::env::current_dir()?;
            let (root, id) = find_marker(&cwd)?;
            let paths = paths.iter().map(|p| view_path(&root, &cwd, p)).collect::<Result<Vec<_>>>()?;
            let resolved = DaemonClient::ensure(&home)?.resolve(&id, &paths)?;
            if json {
                print_json(&resolved)?;
            } else {
                resolved.iter().for_each(|p| println!("resolved {p}"));
            }
        }
        Command::Grep {
            pattern,
            path,
            at,
            ignore_case,
            fixed_strings,
            word_regexp,
            multiline,
            glob,
            types,
            files_with_matches,
            count,
            line_number: _,
            after_context,
            before_context,
            context,
        } => {
            let mode = match (files_with_matches, count) {
                (true, _) => Mode::Files,
                (_, true) => Mode::Count,
                _ => Mode::Content,
            };
            let params = Params {
                pattern,
                case_insensitive: ignore_case,
                fixed_strings,
                word: word_regexp,
                multiline,
                globs: glob,
                types,
                path,
                mode,
                before: before_context.or(context).unwrap_or(0),
                after: after_context.or(context).unwrap_or(0),
                limit: None,
            };
            let context = params.before > 0 || params.after > 0;
            let server = || config::server(cli.server.as_deref(), &home);
            let found = grep::grep(&home, server, &std::env::current_dir()?, params, at)?;
            for f in &found.failed {
                eprintln!("unchecked {}: {}", f.path, f.error);
            }
            // As git grep and rg: 1 when nothing matched.
            let matched = if json {
                print_json(&found)?;
                !found.files.is_empty()
            } else {
                grep::print(&mut std::io::stdout().lock(), &found, mode, context)?
            };
            if !matched {
                return Ok(ExitCode::FAILURE);
            }
        }
        Command::Mcp { at } => {
            let server = config::server(cli.server.as_deref(), &home).ok();
            let setup = nuc::grep_tool::Setup { home, server, cwd: std::env::current_dir()?, at };
            nuc::mcp::serve(&setup, std::io::stdin().lock(), std::io::stdout().lock())?;
        }
        Command::Daemon => {
            let handle = daemon::serve(&home, daemon::platform_backend()?)?;
            handle.wait()?;
        }
    }
    Ok(ExitCode::SUCCESS)
}

/// The registered view whose root is `dir`.
fn view_at(daemon: &DaemonClient, dir: &Path) -> Result<String> {
    let root = std::path::absolute(dir)?;
    let same = |a: &Path, b: &Path| {
        let (a, b) = (a.to_string_lossy(), b.to_string_lossy());
        if cfg!(windows) {
            nucleus_server::ntfs::fold(&a) == nucleus_server::ntfs::fold(&b)
        } else {
            a == b
        }
    };
    match daemon.list()?.into_iter().find(|v| same(&v.root, &root)) {
        Some(view) => Ok(view.id),
        None => bail!("no view is registered at {}", root.display()),
    }
}

fn describe_view(v: &ViewInfo) -> String {
    let state = match (&v.running, &v.error) {
        (true, _) => "running".to_string(),
        (false, Some(e)) => format!("stopped: {e}"),
        (false, None) => "stopped".to_string(),
    };
    format!("{} {} base {} {} ({state})", v.id, v.root.display(), v.base, v.server)
}

fn print_sync(report: &SyncReport) {
    println!(
        "synced {} -> {}: {} updated, {} removed",
        report.from,
        report.to,
        report.updated.len(),
        report.removed.len()
    );
    report.union_merged.iter().for_each(|p| println!("union-merged {p}"));
    report.conflicts.iter().for_each(|p| println!("conflict {p}: kept the local version"));
    report.failed.iter().for_each(|f| println!("failed {}: {}", f.path, f.error));
}

fn print_discard(report: &DiscardReport) {
    println!("discarded against {}: {} removed, {} restored", report.base, report.removed.len(), report.restored.len());
    report.failed.iter().for_each(|f| println!("failed {}: {}", f.path, f.error));
}

fn print_json<T: Serialize>(value: &T) -> Result<()> {
    println!("{}", serde_json::to_string(value)?);
    Ok(())
}
