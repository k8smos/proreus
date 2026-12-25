//! Copies data between two TCP connections.
//!
//! All connections of a thread share one large buffer. It is only borrowed
//! within a single poll, so an idle connection holds no buffer at all.
//!
//! A connection pauses after each buffer's worth of data. Tokio's own limit
//! counts reads and writes, not bytes, so with a buffer this large one download
//! would delay all other connections by several milliseconds.

use std::cell::RefCell;
use std::pin::Pin;
use std::task::{Context, Poll, ready};
use std::{future, io};

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;
use tokio::{task, try_join};

const BUFFER_SIZE: usize = 256 * 1024;

thread_local! {
    static BUFFER: RefCell<Box<[u8]>> = RefCell::new(vec![0; BUFFER_SIZE].into());
}

/// Copies in both directions until both sides are done, passing on half-closes.
pub async fn copy_both(a: &mut TcpStream, b: &mut TcpStream) -> io::Result<()> {
    let (a_reader, a_writer) = a.split();
    let (b_reader, b_writer) = b.split();
    try_join!(copy(a_reader, b_writer), copy(b_reader, a_writer))?;
    Ok(())
}

async fn copy(
    mut reader: impl AsyncRead + Unpin,
    mut writer: impl AsyncWrite + Unpin,
) -> io::Result<()> {
    let mut unsent = Unsent::default();
    let mut since_pause = 0;
    loop {
        let read = future::poll_fn(|cx| {
            ready!(unsent.poll_flush(cx, &mut writer))?;
            poll_transfer(cx, &mut reader, &mut writer, &mut unsent)
        })
        .await?;
        if read == 0 {
            return future::poll_fn(|cx| Pin::new(&mut writer).poll_shutdown(cx)).await;
        }
        since_pause += read;
        if since_pause >= BUFFER_SIZE {
            since_pause = 0;
            task::yield_now().await;
        }
    }
}

/// Reads once and writes as much as possible. Returns the number of bytes read.
fn poll_transfer(
    cx: &mut Context<'_>,
    reader: &mut (impl AsyncRead + Unpin),
    writer: &mut (impl AsyncWrite + Unpin),
    unsent: &mut Unsent,
) -> Poll<io::Result<usize>> {
    BUFFER.with_borrow_mut(|buffer| {
        let mut buffer = ReadBuf::new(buffer);
        ready!(Pin::new(reader).poll_read(cx, &mut buffer))?;
        let mut data = buffer.filled();
        let read = data.len();
        while !data.is_empty() {
            match Pin::new(&mut *writer).poll_write(cx, data) {
                Poll::Ready(written) => data = &data[written?..],
                Poll::Pending => {
                    unsent.data = data.to_vec();
                    break;
                }
            }
        }
        Poll::Ready(Ok(read))
    })
}

/// Data that was read but that the writer could not take yet.
#[derive(Default)]
struct Unsent {
    data: Vec<u8>,
    sent: usize,
}

impl Unsent {
    fn poll_flush(
        &mut self,
        cx: &mut Context<'_>,
        writer: &mut (impl AsyncWrite + Unpin),
    ) -> Poll<io::Result<()>> {
        while self.sent < self.data.len() {
            self.sent += ready!(Pin::new(&mut *writer).poll_write(cx, &self.data[self.sent..]))?;
        }
        *self = Self::default();
        Poll::Ready(Ok(()))
    }
}

#[cfg(test)]
mod tests {
    use std::net::Ipv4Addr;
    use std::time::Duration;

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio::time;

    use super::*;

    async fn pair() -> (TcpStream, TcpStream) {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let client = TcpStream::connect(listener.local_addr().unwrap());
        let (client, accepted) = tokio::join!(client, listener.accept());
        (client.unwrap(), accepted.unwrap().0)
    }

    #[tokio::test]
    async fn lets_other_connections_run() {
        let reader = tokio::io::repeat(7).take(64 << 20);
        tokio::select! {
            biased;
            _ = copy(reader, tokio::io::sink()) => panic!("the copy never paused"),
            () = task::yield_now() => {}
        }
    }

    #[tokio::test]
    async fn keeps_data_intact_for_a_slow_reader() {
        let (mut client, mut a) = pair().await;
        let (mut b, mut server) = pair().await;
        tokio::spawn(async move { copy_both(&mut a, &mut b).await });

        let data: Vec<u8> = (0..16_000_000u32).map(|i| (i % 251) as u8).collect();
        let expected = data.clone();
        tokio::spawn(async move {
            server.write_all(&data).await.unwrap();
        });
        let time_to_fill_every_socket_buffer = Duration::from_millis(100);
        time::sleep(time_to_fill_every_socket_buffer).await;
        let mut received = Vec::new();
        client.read_to_end(&mut received).await.unwrap();
        assert!(received == expected);
    }
}
