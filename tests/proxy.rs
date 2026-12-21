//! End-to-end tests against fake backends on loopback.

use std::{
    io::ErrorKind,
    net::{Ipv4Addr, SocketAddr},
    sync::Arc,
    time::{Duration, Instant},
};

use proreus::{
    config::Connection,
    health::{Tls, check},
    pool::{Failure, Policy, Pool},
    proxy,
};
use rcgen::{CertificateParams, CertifiedIssuer, KeyPair};
use rustls::{ServerConfig, crypto::aws_lc_rs, pki_types::PrivateKeyDer};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    time::timeout,
};
use tokio_rustls::TlsAcceptor;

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

async fn start_proxy(backends: &[SocketAddr]) -> (SocketAddr, Arc<Pool>) {
    let pool = Arc::new(Pool::new(Policy {
        failure_threshold: 1,
        success_threshold: 1,
        grace: Duration::from_secs(30),
    }));
    pool.update(backends, Instant::now());
    let (listener, addr) = listen().await;
    tokio::spawn(proxy::serve(listener, pool.clone(), Connection::default()));
    (addr, pool)
}

#[tokio::test]
async fn forwards_data_and_half_close() {
    let backend = echo_backend(7).await;
    let (proxy, pool) = start_proxy(&[backend]).await;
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
    timeout(LIMIT, async {
        while pool.connections(backend) > 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the connection should be released");
}

#[tokio::test]
async fn tries_the_next_backend() {
    let (dead, alive) = (unused_addr().await, echo_backend(2).await);
    let (proxy, _pool) = start_proxy(&[dead, alive]).await;
    for _ in 0..10 {
        let mut client = TcpStream::connect(proxy).await.unwrap();
        assert_eq!(client.read_u8().await.unwrap(), 2);
    }
}

#[tokio::test]
async fn cuts_connections_of_a_dead_backend() {
    let (first, second) = (echo_backend(1).await, echo_backend(2).await);
    let (proxy, pool) = start_proxy(&[first]).await;
    let mut client = TcpStream::connect(proxy).await.unwrap();
    assert_eq!(client.read_u8().await.unwrap(), 1);

    pool.update(&[first, second], Instant::now());
    pool.record(first, Err(Failure::NoResponse), Instant::now());
    pool.sweep(Instant::now());
    let closed = timeout(LIMIT, client.read_u8()).await.unwrap();
    assert_eq!(closed.unwrap_err().kind(), ErrorKind::UnexpectedEof);

    let mut client = TcpStream::connect(proxy).await.unwrap();
    assert_eq!(client.read_u8().await.unwrap(), 2);
}

/// An HTTPS server that answers every request with `status`, and its CA in PEM.
async fn api_server(status: &'static str, name: &str) -> (SocketAddr, String) {
    let mut ca = CertificateParams::default();
    ca.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
    let ca = CertifiedIssuer::self_signed(ca, KeyPair::generate().unwrap()).unwrap();
    let key = KeyPair::generate().unwrap();
    let certificate = CertificateParams::new([name.to_string()])
        .unwrap()
        .signed_by(&key, &ca)
        .unwrap();
    let config = ServerConfig::builder_with_provider(Arc::new(aws_lc_rs::default_provider()))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![certificate.der().clone()],
            PrivateKeyDer::try_from(key.serialize_der()).unwrap(),
        )
        .unwrap();
    let acceptor = TlsAcceptor::from(Arc::new(config));
    let (listener, addr) = listen().await;
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let acceptor = acceptor.clone();
            tokio::spawn(async move {
                let Ok(mut stream) = acceptor.accept(stream).await else {
                    return;
                };
                let mut request = [0; 1024];
                let n = stream.read(&mut request).await.unwrap();
                assert!(request[..n].starts_with(b"GET /readyz HTTP/1.1\r\n"));
                let response = format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\n\r\n");
                stream.write_all(response.as_bytes()).await.unwrap();
                let _ = stream.shutdown().await;
            });
        }
    });
    (addr, ca.pem())
}

#[tokio::test]
async fn health_check_reads_the_status() {
    let dir = tempfile::tempdir().unwrap();
    for (status, expected) in [
        ("200 OK", Ok(())),
        ("401 Unauthorized", Ok(())),
        ("403 Forbidden", Ok(())),
        ("500 Internal Server Error", Err(Failure::NotReady)),
    ] {
        let (addr, ca) = api_server(status, "kubernetes").await;
        let ca_file = dir.path().join("ca.crt");
        std::fs::write(&ca_file, ca).unwrap();
        let mut tls = Tls::new(ca_file);
        assert_eq!(
            check(addr, &tls.connector(), LIMIT).await,
            expected,
            "{status}"
        );
    }
}

#[tokio::test]
async fn health_check_verifies_the_server_once_the_ca_exists() {
    let dir = tempfile::tempdir().unwrap();
    let ca_file = dir.path().join("ca.crt");
    let (addr, ca) = api_server("200 OK", "kubernetes").await;
    let (_, other_ca) = api_server("200 OK", "kubernetes").await;
    let mut tls = Tls::new(ca_file.clone());
    assert_eq!(check(addr, &tls.connector(), LIMIT).await, Ok(()));

    std::fs::write(&ca_file, other_ca).unwrap();
    assert_eq!(
        check(addr, &tls.connector(), LIMIT).await,
        Err(Failure::NoResponse)
    );

    std::fs::write(&ca_file, ca).unwrap();
    assert_eq!(check(addr, &tls.connector(), LIMIT).await, Ok(()));
}

#[tokio::test]
async fn health_check_reports_no_response() {
    let mut tls = Tls::new("/nonexistent".into());
    let refused = unused_addr().await;
    // Accepts connections in the kernel, but never answers.
    let (_silent, silent) = listen().await;
    for addr in [refused, silent] {
        assert_eq!(
            check(addr, &tls.connector(), LIMIT).await,
            Err(Failure::NoResponse)
        );
    }
}
