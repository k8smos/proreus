//! Clients that each measure one kind of traffic.

use std::time::{Duration, Instant};

use anyhow::{Result, ensure};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::task::JoinSet;
use tokio::time;

use crate::backend::BULK;

/// Sends one 1 KiB request after another on a single connection.
pub async fn latency(addr: &str, requests: usize) -> Result<()> {
    const WARM_UP: usize = 2000;
    let mut stream = connect(addr).await?;
    let mut samples = Vec::with_capacity(requests);
    for request in 0..WARM_UP + requests {
        let elapsed = echo(&mut stream, &mut [b'E'; 1024]).await?;
        if request >= WARM_UP {
            samples.push(elapsed);
        }
    }
    println!("latency {}", percentiles(samples));
    Ok(())
}

/// Downloads `mebibytes` on each connection at once.
pub async fn bulk(addr: &str, connections: usize, mebibytes: usize) -> Result<()> {
    let start = Instant::now();
    run_concurrently(connections, addr, move |addr| async move {
        download(&addr, u64::try_from(mebibytes)? << 20).await?;
        Ok(Vec::new())
    })
    .await?;
    let rate = (connections * mebibytes) as f64 / start.elapsed().as_secs_f64();
    println!("bulk {rate:.0} MiB/s");
    Ok(())
}

/// Sends a 1 KiB request every 2 ms while `downloads` other connections transfer at full speed.
pub async fn busy(addr: &str, downloads: usize, length: Duration) -> Result<()> {
    let mut tasks = JoinSet::new();
    for _ in 0..downloads {
        let addr = addr.to_string();
        tasks.spawn(async move { download(&addr, u64::MAX >> 1).await });
    }
    time::sleep(Duration::from_millis(500)).await;

    let start = Instant::now();
    let mut stream = connect(addr).await?;
    let mut samples = Vec::new();
    while start.elapsed() < length {
        samples.push(echo(&mut stream, &mut [b'E'; 1024]).await?);
        time::sleep(Duration::from_millis(2)).await;
    }
    ensure!(tasks.try_join_next().is_none(), "a download ended early");
    println!("busy {}", percentiles(samples));
    Ok(())
}

/// Downloads `bytes` and throws them away.
async fn download(addr: &str, bytes: u64) -> Result<()> {
    let mut stream = connect(addr).await?;
    stream.write_u8(BULK).await?;
    stream.write_u64(bytes).await?;
    let mut buffer = vec![0; 256 * 1024];
    let mut received = 0;
    loop {
        let size = stream.read(&mut buffer).await?;
        if size == 0 {
            break;
        }
        received += u64::try_from(size)?;
    }
    ensure!(received == bytes, "received {received} of {bytes} bytes");
    Ok(())
}

/// Opens and closes connections as fast as possible, with one request on each.
pub async fn churn(addr: &str, workers: usize, connections: usize) -> Result<()> {
    let start = Instant::now();
    let samples = run_concurrently(workers, addr, move |addr| async move {
        let mut samples = Vec::with_capacity(connections);
        for _ in 0..connections {
            let start = Instant::now();
            let mut stream = connect(&addr).await?;
            echo(&mut stream, &mut [b'E'; 64]).await?;
            samples.push(start.elapsed());
        }
        Ok(samples)
    })
    .await?;
    let rate = samples.len() as f64 / start.elapsed().as_secs_f64();
    println!("churn {rate:.0} conn/s {}", percentiles(samples));
    Ok(())
}

/// Holds connections that carry no traffic after their first request.
pub async fn idle(addr: &str, connections: usize, hold: Duration) -> Result<()> {
    let mut streams = Vec::with_capacity(connections);
    for _ in 0..connections {
        let mut stream = connect(addr).await?;
        echo(&mut stream, &mut [b'E'; 64]).await?;
        streams.push(stream);
    }
    time::sleep(hold).await;
    println!("idle {} connections", streams.len());
    Ok(())
}

/// Sends a 2 KiB request every 100 ms on each connection, like a small node.
pub async fn steady(addr: &str, connections: usize, length: Duration) -> Result<()> {
    let samples = run_concurrently(connections, addr, move |addr| async move {
        let start = Instant::now();
        let mut stream = connect(&addr).await?;
        let mut samples = Vec::new();
        while start.elapsed() < length {
            samples.push(echo(&mut stream, &mut [b'E'; 2048]).await?);
            time::sleep(Duration::from_millis(100)).await;
        }
        Ok(samples)
    })
    .await?;
    println!("steady {}", percentiles(samples));
    Ok(())
}

async fn run_concurrently<F>(
    count: usize,
    addr: &str,
    work: impl Fn(String) -> F,
) -> Result<Vec<Duration>>
where
    F: Future<Output = Result<Vec<Duration>>> + Send + 'static,
{
    let mut tasks = JoinSet::new();
    for _ in 0..count {
        tasks.spawn(work(addr.to_string()));
    }
    let samples: Result<Vec<_>> = tasks.join_all().await.into_iter().collect();
    Ok(samples?.concat())
}

async fn connect(addr: &str) -> Result<TcpStream> {
    let stream = TcpStream::connect(addr).await?;
    stream.set_nodelay(true)?;
    Ok(stream)
}

/// Returns how long the data took to come back.
async fn echo(stream: &mut TcpStream, data: &mut [u8]) -> Result<Duration> {
    let start = Instant::now();
    stream.write_all(data).await?;
    stream.read_exact(data).await?;
    Ok(start.elapsed())
}

fn percentiles(mut samples: Vec<Duration>) -> String {
    samples.sort_unstable();
    let percentile = |percent: usize| {
        let index = samples.len().saturating_sub(1) * percent / 100;
        samples
            .get(index)
            .copied()
            .unwrap_or_default()
            .as_secs_f64()
            * 1e6
    };
    format!("p50={:.0}us p99={:.0}us", percentile(50), percentile(99))
}
