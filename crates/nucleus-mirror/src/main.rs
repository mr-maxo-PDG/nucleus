use anyhow::Result;
use clap::{Args, Parser, Subcommand};
use nucleus_mirror::release::{self, Check, Refused, Request, Target};
use nucleus_mirror::{Mirror, Options, Report, Stop};
use nucleus_server::client::Client;
use status::{Outcome, Tracker};
use std::path::PathBuf;

mod status;
use std::process::ExitCode;
use std::time::Duration;

/// Exit code when the mirror needs a person before it can go on.
const STOPPED: u8 = 2;

const VERSION: &str = match option_env!("NUCLEUS_REV") {
    Some(rev) => rev,
    None => "unknown",
};

#[derive(Parser)]
#[command(about = "Copies one folder of the Nucleus log out to a git branch, one way", version = VERSION)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Args)]
struct Common {
    /// The mirror's own bare repository; it also holds the state.
    #[arg(long)]
    git_dir: PathBuf,
    /// A remote configured in --git-dir, or a URL.
    #[arg(long)]
    remote: String,
    #[arg(long, default_value = "main")]
    branch: String,
    /// host:port of the Nucleus server.
    #[arg(long)]
    server: String,
    /// The folder of the log to export, such as Dev/Tools/Example/; the branch holds what is under it.
    #[arg(long)]
    prefix: String,
}

/// What a release takes from the log.
#[derive(Args)]
struct Snapshot {
    /// host:port of the Nucleus server.
    #[arg(long)]
    server: String,
    /// The folder of the log to release; its public-mirror.toml says what goes out.
    #[arg(long)]
    prefix: String,
    /// The log line to release; the newest if omitted.
    #[arg(long)]
    at: Option<i64>,
}

#[derive(Subcommand)]
enum Command {
    /// One pass. Exits 2 when stopped for a person, 1 on any other failure.
    Once(Common),
    /// A pass every --every seconds. Exits 2 when stopped for a person; retries anything else.
    Run {
        #[command(flatten)]
        common: Common,
        #[arg(long)]
        every: u64,
    },
    /// Runs every release check and lists the files that would go out; pushes nothing. With
    /// --git-dir and --remote it also checks the branch. Exits 1 when a check refuses.
    Check {
        #[command(flatten)]
        snapshot: Snapshot,
        #[arg(long = "version", id = "release_version")]
        version: Option<String>,
        #[arg(long, requires = "remote")]
        git_dir: Option<PathBuf>,
        #[arg(long, requires = "git_dir")]
        remote: Option<String>,
        #[arg(long, default_value = "main")]
        branch: String,
    },
    /// Exports the folder at one line as one commit titled `<stem> v<version>` and pushes it.
    /// Exits 2 when stopped for a person, such as a first push without --approve-first-push.
    Release {
        #[command(flatten)]
        snapshot: Snapshot,
        #[arg(long = "version", id = "release_version")]
        version: String,
        #[arg(long)]
        git_dir: PathBuf,
        #[arg(long)]
        remote: String,
        #[arg(long, default_value = "main")]
        branch: String,
        /// The owner's OK to create the branch on the remote.
        #[arg(long)]
        approve_first_push: bool,
    },
}

fn open(common: &Common) -> Result<Mirror> {
    let options = Options {
        git_dir: common.git_dir.clone(),
        remote: common.remote.clone(),
        branch: common.branch.clone(),
        prefix: common.prefix.clone(),
    };
    Mirror::open(&options, Client::new(&common.server))
}

fn print(report: &Report) {
    if *report != Report::default() {
        println!("{}", serde_json::to_string(report).unwrap_or_default());
    }
}

fn stopped(e: &anyhow::Error) -> bool {
    e.downcast_ref::<Stop>().is_some()
}

fn request(snapshot: &Snapshot, version: Option<String>, target: Option<Target>) -> Request {
    Request { prefix: snapshot.prefix.clone(), at: snapshot.at, version, target }
}

fn show(check: &Check) {
    println!("line {} of {}: {} file(s) would go out", check.at, check.prefix, check.files.len());
    for file in &check.files {
        println!("  {}{}", file.path, if file.executable { " (executable)" } else { "" });
    }
    println!("author: {}", check.author);
    match &check.title {
        Some(title) => println!("title: {title}"),
        None => println!("title: not checked (no --version)"),
    }
    match &check.remote_head {
        Some(Some(head)) => println!("branch: at {head}; the release would follow it"),
        Some(None) => println!("branch: does not exist yet; its first push needs --approve-first-push"),
        None => println!("branch: not checked (no --git-dir and --remote)"),
    }
    if check.problems.is_empty() {
        println!("every check passed");
    } else {
        println!("{}", Refused(check.problems.clone()));
    }
}

fn exit_on(e: &anyhow::Error) -> ExitCode {
    eprintln!("{e:#}");
    ExitCode::from(if stopped(e) { STOPPED } else { 1 })
}

fn main() -> ExitCode {
    match Cli::parse().command {
        Command::Check { snapshot, version, git_dir, remote, branch } => {
            let target = git_dir.zip(remote).map(|(git_dir, remote)| Target { git_dir, remote, branch });
            match release::check(&request(&snapshot, version, target), &Client::new(&snapshot.server)) {
                Ok(check) => {
                    show(&check);
                    if check.problems.is_empty() {
                        ExitCode::SUCCESS
                    } else {
                        ExitCode::FAILURE
                    }
                }
                Err(e) => exit_on(&e),
            }
        }
        Command::Release { snapshot, version, git_dir, remote, branch, approve_first_push } => {
            let target = Target { git_dir, remote, branch };
            match release::release(&request(&snapshot, Some(version), Some(target)), approve_first_push, &Client::new(&snapshot.server)) {
                Ok(released) => {
                    println!("{}", serde_json::to_string(&released).unwrap_or_default());
                    ExitCode::SUCCESS
                }
                Err(e) => exit_on(&e),
            }
        }
        Command::Once(common) => match open(&common).and_then(|mut m| m.once()) {
            Ok(report) => {
                print(&report);
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("{e:#}");
                ExitCode::from(if stopped(&e) { STOPPED } else { 1 })
            }
        },
        Command::Run { common, every } => {
            let mut status = Tracker::new(&common.git_dir);
            let mut mirror = match open(&common) {
                Ok(mirror) => mirror,
                Err(e) => {
                    eprintln!("{e:#}");
                    status.record(&Outcome::of(&e));
                    return ExitCode::FAILURE;
                }
            };
            loop {
                match mirror.once() {
                    Ok(report) => {
                        print(&report);
                        status.record(&Outcome::Ok);
                    }
                    Err(e) if stopped(&e) => {
                        eprintln!("{e:#}");
                        status.record(&Outcome::of(&e));
                        return ExitCode::from(STOPPED);
                    }
                    Err(e) => {
                        eprintln!("pass failed, retrying: {e:#}");
                        status.record(&Outcome::of(&e));
                    }
                }
                std::thread::sleep(Duration::from_secs(every));
            }
        }
    }
}
