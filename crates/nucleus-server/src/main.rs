use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use nucleus_server::{backup, http, store::Store};
use std::io::Write;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

/// The commit it was built from, set by infra/nucleus-server-deploy.sh.
const VERSION: &str = match option_env!("NUCLEUS_REV") {
    Some(rev) => rev,
    None => "unknown",
};

#[derive(Parser)]
#[command(about = "Nucleus server v0: one numbered list of every change", version = VERSION)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Serve the log over HTTP on a loopback address.
    Serve {
        #[arg(long)]
        data: PathBuf,
        #[arg(long, default_value = "127.0.0.1:8750")]
        bind: SocketAddr,
        /// Take lands and reverts only with a request id starting with this, and no release
        /// marks: a log that one importer owns, such as nucleus-bridge's.
        #[arg(long)]
        writer: Option<String>,
    },
    /// Check the log and reread every file it references.
    Verify {
        #[arg(long)]
        data: PathBuf,
    },
    /// Back up the log if anything landed since the last backup: files first, then a snapshot.
    Backup {
        #[arg(long)]
        data: PathBuf,
        /// `gs://bucket/prefix`, or a local folder.
        #[arg(long)]
        to: String,
        /// Where this machine remembers what the bucket already holds.
        #[arg(long)]
        state: PathBuf,
    },
    /// Restore a backup into a new folder and verify it.
    Restore {
        /// `gs://bucket/prefix`, or a local folder.
        #[arg(long)]
        from: String,
        #[arg(long)]
        into: PathBuf,
        /// A snapshot name under `logs/`; the newest if omitted.
        #[arg(long)]
        object: Option<String>,
    },
}

fn main() -> Result<()> {
    match Cli::parse().command {
        Command::Serve { data, bind, writer } => serve(data, bind, writer),
        Command::Backup { data, to, state } => {
            let bucket = backup::open_bucket(&to)?;
            let outcome = backup::backup(&data, bucket.as_ref(), &to, &state)?;
            println!("{}", serde_json::to_string(&outcome)?);
            Ok(())
        }
        Command::Restore { from, into, object } => {
            let bucket = backup::open_bucket(&from)?;
            let restored = backup::restore(bucket.as_ref(), &into, object.as_deref())?;
            println!("{}", serde_json::to_string_pretty(&restored)?);
            if !restored.verify.problems.is_empty() {
                bail!("the restored log failed verification");
            }
            Ok(())
        }
        Command::Verify { data } => {
            let report = Store::open_existing(&data)?.verify(true)?;
            println!("{}", serde_json::to_string_pretty(&report)?);
            if !report.problems.is_empty() {
                bail!("the log failed verification");
            }
            Ok(())
        }
    }
}

fn serve(data: PathBuf, bind: SocketAddr, writer: Option<String>) -> Result<()> {
    if !bind.ip().is_loopback() {
        bail!("v0 has no accounts, so it only binds to loopback; reach it through the tunnel");
    }
    let (store, _lock) = Store::open_serving(&data).with_context(|| format!("opening {}", data.display()))?;
    store.clear_tmp()?;
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build()?;
    runtime.block_on(async move {
        let listener = tokio::net::TcpListener::bind(bind).await?;
        println!("listening on {}", listener.local_addr()?);
        std::io::stdout().flush()?;
        axum::serve(listener, http::router_for(Arc::new(store), writer)).await?;
        Ok(())
    })
}
