//! Simulated API servers, and clients that measure a proxy in front of them.
//!
//! See `run.sh` for how the commands fit together.

mod backend;
mod client;

use std::env;
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result, bail};

#[tokio::main]
async fn main() -> Result<()> {
    let args: Vec<String> = env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    match args[..] {
        ["backend", directory, ref addrs @ ..] => backend::run(Path::new(directory), addrs).await,
        ["latency", addr, requests] => client::latency(addr, number(requests)?).await,
        ["bulk", addr, connections, mebibytes] => {
            client::bulk(addr, number(connections)?, number(mebibytes)?).await
        }
        ["busy", addr, downloads, seconds] => {
            client::busy(addr, number(downloads)?, duration(seconds)?).await
        }
        ["churn", addr, workers, connections] => {
            client::churn(addr, number(workers)?, number(connections)?).await
        }
        ["idle", addr, connections, seconds] => {
            client::idle(addr, number(connections)?, duration(seconds)?).await
        }
        ["steady", addr, connections, seconds] => {
            client::steady(addr, number(connections)?, duration(seconds)?).await
        }
        _ => bail!("unknown command: {args:?}"),
    }
}

fn number(arg: &str) -> Result<usize> {
    arg.parse().with_context(|| format!("not a number: {arg}"))
}

fn duration(seconds: &str) -> Result<Duration> {
    Ok(Duration::from_secs(number(seconds)?.try_into()?))
}
