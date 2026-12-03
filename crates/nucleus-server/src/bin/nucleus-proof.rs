use anyhow::{anyhow, Result};
use clap::Parser;
use nucleus_server::proof;
use std::path::PathBuf;

/// Runs the spec's three proofs against real server processes, in a new folder.
#[derive(Parser)]
struct Args {
    /// Must not hold earlier proof folders. Nothing is ever deleted.
    #[arg(long)]
    dir: PathBuf,
    /// Defaults to the nucleus-server beside this binary.
    #[arg(long)]
    server: Option<PathBuf>,
    #[arg(long, default_value_t = 50)]
    agents: usize,
    #[arg(long, default_value_t = 5)]
    changes_each: usize,
    #[arg(long, default_value_t = 20)]
    same_file_rounds: usize,
    #[arg(long, default_value_t = 20)]
    kills: usize,
    #[arg(long, default_value_t = 8)]
    kill_writers: usize,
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
    std::fs::create_dir_all(&args.dir)?;

    let many = proof::many_agents(&server, &args.dir, args.agents, args.changes_each)?;
    println!("many agents: {}", serde_json::to_string(&many)?);
    let same = proof::same_file(&server, &args.dir, args.same_file_rounds, args.agents)?;
    println!("same file: {}", serde_json::to_string(&same)?);
    let kill = proof::kill_mid_write(&server, &args.dir, args.kills, args.kill_writers)?;
    println!("kill mid-write: {}", serde_json::to_string(&kill)?);
    println!("all three held");
    Ok(())
}
