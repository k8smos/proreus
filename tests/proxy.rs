//! End-to-end tests against fake backends on loopback.

#![allow(clippy::unwrap_used)]

use std::io::ErrorKind;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant};

use proreus::forwarding::backends::{Backends, Failure, Policy};
use proreus::forwarding::proxy::{self, ConnectionTimeouts};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::time;

const LIMIT: Duration = Duration::from_millis(500);

async fn listen() -> (TcpListener, SocketAddr) {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    (listener, addr)
}

/// Sends its id, then echoes everything.
async fn echo_backend(id: u8) -> SocketAddr {
    let (listener, addr) = listen().await;
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                stream.write_all(&[id]).await.unwrap();
                let (mut reader, mut writer) = stream.split();
                let _ = tokio::io::copy(&mut reader, &mut writer).await;
                let _ = writer.shutdown().await;
            });
        }
    });
    addr
}

async fn unused_addr() -> SocketAddr {
    listen().await.1
}

async fn start_proxy(addrs: &[SocketAddr]) -> (SocketAddr, Arc<Backends>) {
    let backends = Arc::new(Backends::new(Policy {
        failure_threshold: 1,
        success_threshold: 1,
        not_ready_grace: Duration::from_secs(30),
        removed_grace: Duration::from_secs(30),
    }));
    backends.update(addrs, Instant::now());
    let (listener, addr) = listen().await;
    tokio::spawn(proxy::serve(
        listener,
        backends.clone(),
        ConnectionTimeouts::default(),
    ));
    (addr, backends)
}

#[tokio::test]
async fn forwards_data_and_half_close() {
    let backend = echo_backend(7).await;
    let (proxy, backends) = start_proxy(&[backend]).await;
    let mut client = TcpStream::connect(proxy).await.unwrap();

    let data: Vec<u8> = (0..1_000_000u32).map(|i| i as u8).collect();
    let (mut reader, mut writer) = client.split();
    let send = async {
        writer.write_all(&data).await.unwrap();
        writer.shutdown().await.unwrap();
    };
    let mut received = Vec::new();
    let receive = async { reader.read_to_end(&mut received).await.unwrap() };
    tokio::join!(send, receive);

    assert_eq!(received[0], 7);
    assert!(received[1..] == data);
    time::timeout(LIMIT, async {
        while backends.connections(backend) > 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the connection should be released");
}

#[tokio::test]
async fn tries_the_next_backend() {
    let (dead, alive) = (unused_addr().await, echo_backend(2).await);
    let (proxy, _backends) = start_proxy(&[dead, alive]).await;
    for _ in 0..10 {
        let mut client = TcpStream::connect(proxy).await.unwrap();
        assert_eq!(client.read_u8().await.unwrap(), 2);
    }
}

#[tokio::test]
async fn cuts_connections_of_a_dead_backend() {
    let (first, second) = (echo_backend(1).await, echo_backend(2).await);
    let (proxy, backends) = start_proxy(&[first]).await;
    let mut client = TcpStream::connect(proxy).await.unwrap();
    assert_eq!(client.read_u8().await.unwrap(), 1);

    backends.update(&[first, second], Instant::now());
    backends.record(first, Err(Failure::NoResponse), Instant::now());
    backends.sweep(Instant::now());
    let closed = time::timeout(LIMIT, client.read_u8()).await.unwrap();
    assert_eq!(closed.unwrap_err().kind(), ErrorKind::UnexpectedEof);

    let mut client = TcpStream::connect(proxy).await.unwrap();
    assert_eq!(client.read_u8().await.unwrap(), 2);
}
