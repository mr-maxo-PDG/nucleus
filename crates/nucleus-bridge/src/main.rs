use anyhow::Result;
use clap::{Args, Parser, Subcommand};
use nucleus_bridge::{Bridge, Options, Report, Stop};
use nucleus_server::client::Client;
use status::{Outcome, Tracker};
use std::path::PathBuf;

mod status;
use std::process::ExitCode;
use std::time::Duration;

/// Exit code when the bridge needs a person before it can go on.
const STOPPED: u8 = 2;

/// The commit it was built from, set by infra/nucleus-bridge-deploy.sh.
const VERSION: &str = match option_env!("NUCLEUS_REV") {
    Some(rev) => rev,
    None => "unknown",
};

#[derive(Parser)]
#[command(about = "Copies a git branch into the Nucleus log, one way", version = VERSION)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Args)]
struct Common {
    /// The bridge's own bare repository; it also holds the state unless --state says otherwise.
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
    #[arg(long)]
    state: Option<PathBuf>,
    /// The log folder git's tree lands in, such as Dev/Tools/Example/; the whole log if omitted.
    #[arg(long)]
    prefix: Option<String>,
    /// Seed an empty log from the branch's first commit, landing every first-parent commit.
    #[arg(long)]
    history: bool,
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
}

fn open(common: &Common) -> Result<Bridge> {
    let options = Options {
        git_dir: common.git_dir.clone(),
        remote: common.remote.clone(),
        branch: common.branch.clone(),
        state: common.state.clone(),
        prefix: common.prefix.clone(),
        history: common.history,
    };
    Bridge::open(&options, Client::new(&common.server))
}

fn print(report: &Report) {
    for (commit, number) in &report.aliased {
        println!("{commit} is empty: it lands nothing and stands for line {number}");
    }
    if *report != Report::default() {
        println!("{}", serde_json::to_string(report).unwrap_or_default());
    }
}

fn stopped(e: &anyhow::Error) -> bool {
    e.downcast_ref::<Stop>().is_some()
}

fn main() -> ExitCode {
    match Cli::parse().command {
        Command::Once(common) => match open(&common).and_then(|mut b| b.once()) {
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
            let mut bridge = match open(&common) {
                Ok(bridge) => bridge,
                Err(e) => {
                    eprintln!("{e:#}");
                    status.record(&Outcome::of(&e));
                    return ExitCode::FAILURE;
                }
            };
            loop {
                match bridge.once() {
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
