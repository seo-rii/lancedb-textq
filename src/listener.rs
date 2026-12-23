//! Accept connections, but give up on clients that stop reading their response.
use std::{
    io,
    pin::Pin,
    task::{Context, Poll, ready},
    time::Duration,
};

use axum::serve::Listener;
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    time::{Sleep, sleep},
};

/// Otherwise such a client keeps its response in memory for as long as it likes.
pub struct Impatient<L> {
    pub listener: L,
    pub limit: Duration,
}

impl<L: Listener> Listener for Impatient<L> {
    type Io = Connection<L::Io>;
    type Addr = L::Addr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        let (io, address) = self.listener.accept().await;
        let limit = self.limit;
        let stalled = None;
        (Connection { io, limit, stalled }, address)
    }

    fn local_addr(&self) -> io::Result<Self::Addr> {
        self.listener.local_addr()
    }
}

pub struct Connection<T> {
    io: T,
    limit: Duration,
    /// Runs while the client accepts no data.
    stalled: Option<Pin<Box<Sleep>>>,
}

impl<T: Unpin> Connection<T> {
    fn watch<R>(
        &mut self,
        context: &mut Context<'_>,
        write: impl FnOnce(Pin<&mut T>, &mut Context<'_>) -> Poll<io::Result<R>>,
    ) -> Poll<io::Result<R>> {
        let written = write(Pin::new(&mut self.io), context);
        if written.is_ready() {
            self.stalled = None;
            return written;
        }
        let limit = self.limit;
        let stalled = self.stalled.get_or_insert_with(|| Box::pin(sleep(limit)));
        ready!(stalled.as_mut().poll(context));
        Poll::Ready(Err(io::ErrorKind::TimedOut.into()))
    }
}

impl<T: AsyncRead + Unpin> AsyncRead for Connection<T> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.io).poll_read(context, buffer)
    }
}

impl<T: AsyncWrite + Unpin> AsyncWrite for Connection<T> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        data: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.watch(context, |io, context| io.poll_write(context, data))
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        data: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        self.watch(context, |io, context| io.poll_write_vectored(context, data))
    }

    fn is_write_vectored(&self) -> bool {
        self.io.is_write_vectored()
    }

    fn poll_flush(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.watch(context, |io, context| io.poll_flush(context))
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.watch(context, |io, context| io.poll_shutdown(context))
    }
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use axum::{Router, routing::get};
    use tokio::net::{TcpListener, TcpStream};

    use super::*;

    async fn read(stream: &TcpStream, limit: usize) -> io::Result<usize> {
        let mut size = 0;
        let mut buffer = vec![0; 1 << 16];
        while size < limit {
            stream.readable().await?;
            match stream.try_read(&mut buffer) {
                Ok(0) => break,
                Ok(n) => size += n,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => (),
                Err(e) => return Err(e),
            }
        }
        Ok(size)
    }

    #[tokio::test]
    async fn clients_that_stop_reading_lose_their_connection() {
        const SIZE: usize = 64 << 20;
        let listener = Impatient {
            listener: TcpListener::bind("127.0.0.1:0").await.unwrap(),
            limit: Duration::from_millis(600),
        };
        let address = listener.local_addr().unwrap();
        let router = Router::new().route("/", get(|| async { vec![0_u8; SIZE] }));
        let server = tokio::spawn(axum::serve(listener, router).into_future());
        let request = async || {
            let stream = TcpStream::connect(address).await.unwrap();
            stream.writable().await.unwrap();
            let head = b"GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n";
            assert_eq!(stream.try_write(head).unwrap(), head.len());
            stream
        };

        // Pauses are fine as long as the client goes on in time.
        let patient = request().await;
        let mut size = 0;
        for _ in 0..4 {
            size += read(&patient, 8 << 20).await.unwrap();
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        size += read(&patient, SIZE * 2).await.unwrap();
        assert!(size > SIZE);

        let stuck = request().await;
        tokio::time::sleep(Duration::from_millis(1800)).await;
        let started = Instant::now();
        assert!(
            read(&stuck, SIZE * 2)
                .await
                .map_or(true, |size| size < SIZE)
        );
        assert!(started.elapsed() < Duration::from_secs(5));
        server.abort();
    }
}
