use anyhow::{anyhow, bail, ensure, Result};
use clap::{Parser, ValueEnum};
use nucleus_server::replay::{exact_replay, sendbacks, write_json, ExactOptions, Git, Results};
use serde_json::json;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

const BUILT_FROM: &str = match option_env!("NUCLEUS_REPLAY_REV") {
    Some(rev) => rev,
    None => "unknown",
};

#[derive(Clone, Copy, PartialEq, Eq, ValueEnum)]
enum Only {
    Exact,
    Sendbacks,
}

/// Replays a git history through its own new server next to git. Reads git only.
#[derive(Parser)]
#[command(version = BUILT_FROM)]
struct Args {
    #[arg(long)]
    git_dir: PathBuf,
    /// Resolved once at the start; everything after uses that sha.
    #[arg(long = "ref")]
    git_ref: String,
    /// Must not exist. Holds results.json and the server's data.
    #[arg(long)]
    out: PathBuf,
    /// Defaults to the nucleus-server beside this binary.
    #[arg(long)]
    server: Option<PathBuf>,
    #[arg(long, value_enum)]
    only: Option<Only>,
    #[arg(long, default_value_t = 25)]
    checkpoint_every: usize,
    /// Files read back at the tip, plus the largest.
    #[arg(long, default_value_t = 500)]
    sample: usize,
    /// Defaults to the clock; recorded in the results.
    #[arg(long)]
    seed: Option<u64>,
    /// Replay only the oldest N first-parent commits.
    #[arg(long)]
    limit: Option<usize>,
    #[arg(long, default_value_t = 30)]
    max_gib: u64,
    /// Control: land one line git does not have after this 1-based commit.
    #[arg(long)]
    plant_at: Option<usize>,
    /// Control: damage one stored file before the read-back.
    #[arg(long)]
    plant_corrupt: bool,
}

fn main() -> Result<()> {
    let args = Args::parse();
    let server = match args.server {
        Some(path) => path,
        None => {
            let me = std::env::current_exe()?;
            let dir = me.parent().ok_or_else(|| anyhow!("no parent"))?;
            dir.join(format!("nucleus-server{}", std::env::consts::EXE_SUFFIX))
        }
    };
    ensure!(server.is_file(), "no server at {}", server.display());
    ensure!(!args.out.exists(), "{} already exists; a replay only runs in a new folder", args.out.display());
    std::fs::create_dir_all(&args.out)?;
    let results_path = args.out.join("results.json");

    let git = Git::new(&args.git_dir);
    let pinned = git.pin(&args.git_ref)?;
    println!("pinned {} at {pinned}", args.git_ref);
    let mut results = Results {
        built_from: BUILT_FROM,
        git_dir: args.git_dir.display().to_string(),
        git_ref: args.git_ref.clone(),
        pinned: pinned.clone(),
        ..Results::default()
    };
    write_json(&results_path, &results)?;

    // Git alone and quick, so it comes first and survives anything that goes wrong later.
    if args.only != Some(Only::Exact) {
        match sendbacks(&git, &pinned) {
            Ok(report) => results.sendbacks = Some(report),
            Err(e) => results.sendbacks_error = Some(format!("{e:#}")),
        }
        write_json(&results_path, &results)?;
        println!("send-backs done");
    }

    if args.only != Some(Only::Sendbacks) {
        let seed = args.seed.unwrap_or_else(|| {
            SystemTime::now().duration_since(UNIX_EPOCH).map_or(1, |d| d.as_nanos() as u64)
        });
        let options = ExactOptions {
            server,
            data: args.out.join("server"),
            checkpoint_every: args.checkpoint_every,
            sample: args.sample,
            seed,
            limit: args.limit,
            max_bytes: args.max_gib * 1024 * 1024 * 1024,
            plant_at: args.plant_at,
            plant_corrupt: args.plant_corrupt,
        };
        let progress_path = args.out.join("exact-progress.json");
        let mut save = |report: &nucleus_server::replay::ExactReport| write_json(&progress_path, report);
        results.exact = Some(exact_replay(&git, &pinned, &options, &mut save));
        write_json(&results_path, &results)?;
    }

    if let Some(error) = &results.sendbacks_error {
        bail!("send-backs failed: {error}");
    }
    if let Some(exact) = &results.exact {
        if let Some(error) = &exact.aborted {
            bail!("exact replay stopped: {error}");
        }
        let problems = exact.verify.as_ref().map_or(0, |v| v.problems.len());
        println!(
            "{}",
            json!({
                "commits_landed": exact.commits_landed,
                "refusals": exact.refusals.len(),
                "mismatches": exact.mismatches_total,
                "read_back_mismatches": exact.read_back.mismatches.len(),
                "verify_problems": problems,
            })
        );
        if exact.mismatches_total + exact.refusals.len() + exact.read_back.mismatches.len() + problems > 0 {
            bail!("the replay has findings; see {}", results_path.display());
        }
    }
    Ok(())
}
